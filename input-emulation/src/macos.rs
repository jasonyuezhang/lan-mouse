use super::{Emulation, EmulationHandle, WarpPosition, error::EmulationError};
use async_trait::async_trait;
use bitflags::bitflags;
use core_foundation::{base::TCFType, string::CFString};
use core_foundation_sys::preferences::{
    CFPreferencesGetAppBooleanValue, kCFPreferencesAnyApplication,
};
use core_graphics::base::CGFloat;
use core_graphics::display::{
    CGDirectDisplayID, CGDisplay, CGDisplayBounds, CGGetDisplaysWithRect, CGPoint, CGRect, CGSize,
};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGKeyCode, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use foreign_types::ForeignType;
use input_event::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent, PointerEvent,
    TrackpadEvent, scancode,
    screen::{Edge, EdgeSegments, Rect},
    trackpad::{CG_DOCK_GESTURE, CG_SCROLL_WHEEL, TrackpadValue},
};
use keycode::{KeyMap, KeyMapping};
use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::{sync::Notify, task::JoinHandle};

use super::error::MacOSEmulationCreationError;

mod dock_swipe;

// Must match Mac Mouse Fix's kMFLanMouseEventTag. A tag identifies the
// virtual device; it does not authorize a connection or enable the engine.
const LAN_MOUSE_EVENT_TAG: i64 = 0x4c414e4d4f555345;

fn post_remote_event(event: &CGEvent) {
    event.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, LAN_MOUSE_EVENT_TAG);
    event.post(CGEventTapLocation::HID);
}

const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);

pub(crate) struct MacOSEmulation {
    /// global event source for all events
    event_source: CGEventSource,
    /// task handle for key repeats
    repeat_task: Option<JoinHandle<()>>,
    /// current state of the mouse buttons (tracked by evdev button code)
    pressed_buttons: HashSet<u32>,
    file_drag_owner: Option<EmulationHandle>,
    /// button previously pressed (evdev button code)
    previous_button: Option<u32>,
    /// timestamp of previous click (button down)
    previous_button_click: Option<Instant>,
    /// click state, i.e. number of clicks in quick succession
    button_click_state: i64,
    /// current modifier state
    modifier_state: Rc<Cell<XMods>>,
    /// notify to cancel key repeats
    notify_repeat_task: Arc<Notify>,
    /// the user's key repeat settings on this machine
    repeat_delay: Duration,
    repeat_interval: Duration,
    /// replays Dock swipes and ends any the peer leaves open
    dock_swipe: dock_swipe::DockSwipeReplay,
    /// cached key for `natural_scroll_enabled`
    natural_scroll_key: CFString,
}

/// Maps an evdev button code to the CGEventType used for drag events.
fn drag_event_type(button: u32) -> CGEventType {
    match button {
        BTN_LEFT => CGEventType::LeftMouseDragged,
        BTN_RIGHT => CGEventType::RightMouseDragged,
        // middle, back, forward, and any other button all use OtherMouseDragged
        _ => CGEventType::OtherMouseDragged,
    }
}

fn adopt_file_drag(pressed: &mut HashSet<u32>, button: u32, state: u32) -> bool {
    if button != BTN_LEFT || state != input_event::BUTTON_ADOPT_FILE_DRAG {
        return false;
    }
    pressed.insert(BTN_LEFT);
    true
}

/// Whether "Natural Scrolling" (`com.apple.swipescrolldirection`) is on. Real HID devices get
/// this applied before their CGEvent exists; synthetic events bypass it, so we replicate it here
/// to match what a real mouse would do on this Mac. See lan-mouse#481.
fn natural_scroll_enabled(key: &CFString) -> bool {
    let mut key_exists_and_valid = 0;
    let value = unsafe {
        CFPreferencesGetAppBooleanValue(
            key.as_concrete_TypeRef(),
            kCFPreferencesAnyApplication,
            &mut key_exists_and_valid,
        )
    };
    // default to enabled (macOS's factory default) if unset/invalid
    key_exists_and_valid == 0 || value != 0
}

/// The CGEvent a peer captured, built from this Mac's event source.
fn cg_event_from(source: &CGEventSource, trackpad: &TrackpadEvent) -> Option<CGEvent> {
    /// `kCGEventType`-like private field used to set types CGEventType
    /// cannot represent (gesture 29, dock gesture 30).
    const EVENT_TYPE_FIELD: u32 = 55;
    let event = if trackpad.cg_type() == CG_SCROLL_WHEEL {
        CGEvent::new_scroll_event(source.clone(), ScrollEventUnit::PIXEL, 2, 0, 0, 0)
    } else {
        CGEvent::new(source.clone())
            .inspect(|e| e.set_integer_value_field(EVENT_TYPE_FIELD, trackpad.cg_type().into()))
    }
    .ok()?;
    for (field, value) in trackpad.fields() {
        match value {
            TrackpadValue::Integer(v) => event.set_integer_value_field(field.into(), v),
            TrackpadValue::Double(v) => event.set_double_value_field(field.into(), v),
        }
    }
    Some(event)
}

unsafe impl Send for MacOSEmulation {}

impl MacOSEmulation {
    pub(crate) fn new() -> Result<Self, MacOSEmulationCreationError> {
        request_macos_emulation_permissions()?;

        let event_source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
            .map_err(|_| MacOSEmulationCreationError::EventSourceCreation)?;
        permit_local_input_while_emulating(&event_source);
        let (repeat_delay, repeat_interval) = input_event::macos::system_key_repeat();
        log::debug!("key repeat: delay {repeat_delay:?}, interval {repeat_interval:?}");
        Ok(Self {
            event_source,
            pressed_buttons: HashSet::new(),
            file_drag_owner: None,
            previous_button: None,
            previous_button_click: None,
            button_click_state: 0,
            repeat_task: None,
            notify_repeat_task: Arc::new(Notify::new()),
            modifier_state: Rc::new(Cell::new(XMods::empty())),
            repeat_delay,
            repeat_interval,
            dock_swipe: Default::default(),
            natural_scroll_key: CFString::new("com.apple.swipescrolldirection"),
        })
    }

    /// Pointer events carry the peer's modifiers, like key events do. Inheriting
    /// the event source's session flags instead can report a modifier the
    /// sender no longer holds, which the mouse engine turns into zoom or
    /// horizontal scrolling.
    fn post_pointer_event(&self, event: &CGEvent) {
        event.set_flags(to_cgevent_flags(self.modifier_state.get()));
        post_remote_event(event);
    }

    /// Recreate a gesture / phased scroll captured on the other Mac. Location,
    /// timestamp and source fields come from this Mac; only the payload fields
    /// were forwarded (see `input_event::trackpad::is_forwarded_field`).
    fn post_trackpad_event(&mut self, trackpad: &TrackpadEvent) {
        if trackpad.cg_type() == CG_DOCK_GESTURE {
            self.dock_swipe.post(&self.event_source, trackpad);
            return;
        }
        let event = if trackpad.is_wheel() {
            // like a wheel attached to this Mac, follow its scroll direction
            let natural = natural_scroll_enabled(&self.natural_scroll_key);
            cg_event_from(
                &self.event_source,
                &trackpad.with_natural_scrolling(natural),
            )
        } else {
            cg_event_from(&self.event_source, trackpad)
        };
        match event {
            Some(event) => self.post_pointer_event(&event),
            None => log::warn!("could not create {trackpad}"),
        }
    }

    fn get_mouse_location(&self) -> Option<CGPoint> {
        let event: CGEvent = CGEvent::new(self.event_source.clone()).ok()?;
        Some(event.location())
    }

    async fn spawn_repeat_task(&mut self, key: u16) {
        // there can only be one repeating key and it's
        // always the last to be pressed
        self.cancel_repeat_task().await;
        // initial key event
        key_event(self.event_source.clone(), key, 1, self.modifier_state.get());
        // repeat task
        let event_source = self.event_source.clone();
        let notify = self.notify_repeat_task.clone();
        let modifiers = self.modifier_state.clone();
        let (delay, interval) = (self.repeat_delay, self.repeat_interval);
        let repeat_task = tokio::task::spawn_local(async move {
            let stop = tokio::select! {
                biased;
                _ = notify.notified() => true,
                _ = tokio::time::sleep(delay) => false,
            };
            if !stop {
                loop {
                    key_event(event_source.clone(), key, 1, modifiers.get());
                    tokio::select! {
                        biased;
                        _ = notify.notified() => break,
                        _ = tokio::time::sleep(interval) => {},
                    }
                }
            }
            // Always release the key with the correct CGKeyCode, regardless of
            // whether the repeat loop ran. This matches @feschber's review
            // request: "still release the key repeat task but with the correct
            // code."
            //
            // Do NOT call update_modifiers here: `key` is a Mac CGKeyCode but
            // update_modifiers expects a Linux evdev scancode, and the two
            // codespaces collide (e.g. Mac LeftShift=56 == Linux KeyLeftAlt=56,
            // Mac Down=125 == Linux KeyLeftMeta=125), corrupting modifier
            // state for chords like Shift+Option+X or Cmd+Down. Modifier state
            // is owned by the main consume() loop, which already calls
            // update_modifiers with the correct Linux scancode on the real key
            // release event from the client.
            key_event(event_source.clone(), key, 0, modifiers.get());
        });
        self.repeat_task = Some(repeat_task);
    }

    async fn cancel_repeat_task(&mut self) {
        stop_repeat_task(&mut self.repeat_task, &self.notify_repeat_task).await;
    }
}

async fn stop_repeat_task(task: &mut Option<JoinHandle<()>>, notify: &Notify) {
    if let Some(task) = task.take() {
        // Keep a permit if a queued release beats the task's first poll.
        notify.notify_one();
        let _ = task.await;
    }
}

fn request_macos_emulation_permissions() -> Result<(), MacOSEmulationCreationError> {
    // Request both permissions up front so the user sees both TCC prompts
    // on the first launch. See the matching comment in input-capture/src/
    // macos.rs::request_macos_capture_permissions for the rationale.
    let accessibility = request_accessibility_permission();
    let input_control = request_input_control_permission();

    if !accessibility {
        return Err(MacOSEmulationCreationError::AccessibilityPermission);
    }
    if !input_control {
        return Err(MacOSEmulationCreationError::InputControlPermission);
    }
    Ok(())
}

fn request_accessibility_permission() -> bool {
    // Silent check. The GUI owns the one-time user-visible prompt at
    // startup (see lan_mouse_gtk::macos_privacy).
    unsafe { AXIsProcessTrusted() }
}

fn request_input_control_permission() -> bool {
    unsafe { CGPreflightPostEventAccess() }
}

/// After a synthetic event is posted, macOS suppresses the *local* mouse and
/// keyboard for 0.25 s by default (measured: interval 0.25 s, filter mask 0).
/// While a peer drives this machine every packet re-arms that lockout, so
/// grabbing the local mouse or typing here loses the first quarter second.
/// Let local input through, in both suppression states (post-event interval
/// and synthetic drag) — a KVM user must always be able to take over.
fn permit_local_input_while_emulating(source: &CGEventSource) {
    // CGRemoteOperation.h
    const PERMIT_ALL_EVENTS: u32 = 0x7; // kCGEventFilterMaskPermitAllEvents
    const SUPPRESSION_INTERVAL: u32 = 0; // kCGEventSuppressionStateSuppressionInterval
    const REMOTE_MOUSE_DRAG: u32 = 1; // kCGEventSuppressionStateRemoteMouseDrag
    for state in [SUPPRESSION_INTERVAL, REMOTE_MOUSE_DRAG] {
        unsafe {
            CGEventSourceSetLocalEventsFilterDuringSuppressionState(
                source.as_ptr(),
                PERMIT_ALL_EVENTS,
                state,
            );
        }
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGEventSourceSetLocalEventsFilterDuringSuppressionState(
        source: core_graphics::sys::CGEventSourceRef,
        filter: u32,
        state: u32,
    );
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

/// Mac virtual key codes for the four arrow keys.
const MAC_KEY_LEFT: u16 = 0x7B;
const MAC_KEY_RIGHT: u16 = 0x7C;
const MAC_KEY_DOWN: u16 = 0x7D;
const MAC_KEY_UP: u16 = 0x7E;

fn is_arrow_key(key: u16) -> bool {
    matches!(
        key,
        MAC_KEY_LEFT | MAC_KEY_RIGHT | MAC_KEY_DOWN | MAC_KEY_UP
    )
}

fn key_event(event_source: CGEventSource, key: u16, state: u8, modifiers: XMods) {
    let event = match CGEvent::new_keyboard_event(event_source, key, state != 0) {
        Ok(e) => e,
        Err(_) => {
            log::warn!("unable to create key event");
            return;
        }
    };
    let mut flags = to_cgevent_flags(modifiers);
    // Hardware-generated arrow keys on macOS carry NumericPad + SecondaryFn.
    // CGEventTap-based hotkey matchers (e.g. tiling window managers) check
    // these flags to recognize navigation keys; without them synthesized
    // arrow chords fall through to the focused app.
    if is_arrow_key(key) {
        flags |= CGEventFlags::CGEventFlagNumericPad | CGEventFlags::CGEventFlagSecondaryFn;
    }
    event.set_integer_value_field(
        EventField::KEYBOARD_EVENT_AUTOREPEAT,
        i64::from(state == input_event::KEY_REPEATED),
    );
    event.set_flags(flags);
    post_remote_event(&event);
    log::trace!("key event: {key} {state}");
}

/// Posts a `FlagsChanged` event for a modifier key.
///
/// The event MUST carry the modifier's real virtual keycode. A bare
/// `CGEvent::new()` defaults to keycode 0 (`kVK_ANSI_A`), so every modifier
/// change arrived in apps as a phantom "A" key event — holding Ctrl registered
/// as Ctrl+A and shortcut recorders captured "A" (issue #450).
///
/// Carrying the real keycode also matters for consumers that track *physical*
/// modifier transitions through AppKit's `flagsChanged(with:)` rather than the
/// flags on the key-down event — notably Apple Virtualization.framework guest
/// views (`VZVirtualMachineView`), which derive guest modifier state from these
/// `FlagsChanged` events. The event is built as a key-down so it gets a valid
/// keycode; the type is then overridden to `FlagsChanged` and the *current*
/// modifier flags (already updated by the caller) describe the new state.
fn modifier_key_event(event_source: CGEventSource, key: u16, depressed: XMods) {
    let Ok(event) = CGEvent::new_keyboard_event(event_source, key, true) else {
        log::warn!("could not create modifier key event");
        return;
    };
    event.set_type(CGEventType::FlagsChanged);
    event.set_flags(modifier_flags_changed_flags(depressed));
    post_remote_event(&event);
    log::trace!("modifier key event: {key} {depressed:?}");
}

/// Builds the flag set for a modifier `FlagsChanged` event.
///
/// Combines the device-INDEPENDENT modifier word (what ordinary AppKit apps
/// read) with the device-DEPENDENT low-word bits (IOKit `NX_DEVICE*KEYMASK` from
/// `IOKit/hidsystem/IOLLEvent.h`) that a real hardware keyboard sets.
///
/// This matters for Apple Virtualization.framework guest views
/// (`VZVirtualMachineView`, used by UTM's Apple backend, Parallels' macOS
/// guests, VirtualBuddy, etc.): they derive the guest's modifier state from the
/// `flagsChanged(with:)` responder method and read the device-dependent low
/// word, not the per-key flags. macOS does NOT synthesize the low-word bits for
/// posted (synthetic) events, so until we set them ourselves Cmd/Ctrl/Shift/Opt
/// chords reached the guest unmodified (Shift+2 → "2", Cmd+C did nothing).
///
/// Ordinary apps mask incoming events to the device-independent word
/// (`deviceIndependentFlagsMask`) and ignore these bits, so emitting them is
/// hardware-faithful and safe for every app — no VM/bundle-id detection is
/// required. See issue #450 and https://developer.apple.com/forums/thread/766014
fn modifier_flags_changed_flags(depressed: XMods) -> CGEventFlags {
    // Device-dependent modifier bits (IOLLEvent.h). lan-mouse collapses left
    // and right Shift/Control/Command into a single mask, so we emit the
    // left-hand device bit. The Option bits come from `to_cgevent_flags`,
    // which knows the side of the Option key that was pressed.
    const NX_DEVICE_L_CTRL: u64 = 0x0000_0001;
    const NX_DEVICE_L_SHIFT: u64 = 0x0000_0002;
    const NX_DEVICE_L_CMD: u64 = 0x0000_0008;

    let mut device_bits: u64 = 0;
    if depressed.contains(XMods::ShiftMask) {
        device_bits |= NX_DEVICE_L_SHIFT;
    }
    if depressed.contains(XMods::ControlMask) {
        device_bits |= NX_DEVICE_L_CTRL;
    }
    if depressed.contains(XMods::Mod4Mask) {
        device_bits |= NX_DEVICE_L_CMD;
    }

    // CGEventFlagNonCoalesced is bit 8 (0x100), the marker a real hardware
    // FlagsChanged carries on both press and release; VZ expects it present.
    let flags = to_cgevent_flags(depressed) | CGEventFlags::CGEventFlagNonCoalesced;
    CGEventFlags::from_bits_retain(flags.bits() | device_bits)
}

/// The modifier key to name in a `FlagsChanged` that brings applications in
/// line with a modifier snapshot, or `None` when the snapshot agrees with what
/// the key events already reported.
///
/// Key events post their own `FlagsChanged`, so this only fires when a
/// snapshot disagrees with them: a Mac peer reports Caps Lock turning off as a
/// key release (which does not toggle the lock) followed by a snapshot, and a
/// lost key event or the release of one of two same-kind modifiers is only
/// visible in the snapshot.
fn modifier_resync_key(before: XMods, after: XMods) -> Option<CGKeyCode> {
    const KEYS: [(CGEventFlags, CGKeyCode); 5] = [
        (CGEventFlags::CGEventFlagAlphaShift, 0x39),
        (CGEventFlags::CGEventFlagShift, 0x38),
        (CGEventFlags::CGEventFlagControl, 0x3B),
        (CGEventFlags::CGEventFlagAlternate, 0x3A),
        (CGEventFlags::CGEventFlagCommand, 0x37),
    ];
    let (before, after) = (to_cgevent_flags(before), to_cgevent_flags(after));
    let changed = before.symmetric_difference(after);
    let (flag, key) = KEYS.into_iter().find(|(flag, _)| changed.contains(*flag))?;
    let right_option =
        flag == CGEventFlags::CGEventFlagAlternate && (before | after).bits() & 0x60 == 0x40;
    Some(if right_option { 0x3D } else { key })
}

fn get_display_at_point(x: CGFloat, y: CGFloat) -> Option<CGDirectDisplayID> {
    let mut displays: [CGDirectDisplayID; 16] = [0; 16];
    let mut display_count: u32 = 0;
    let rect = CGRect::new(&CGPoint::new(x, y), &CGSize::new(0.0, 0.0));

    let error = unsafe {
        CGGetDisplaysWithRect(
            rect,
            1,
            displays.as_mut_ptr(),
            &mut display_count as *mut u32,
        )
    };

    if error != 0 {
        log::warn!("error getting displays at point ({x}, {y}): {error}");
        return Option::None;
    }

    if display_count == 0 {
        log::debug!("no displays found at point ({x}, {y})");
        return Option::None;
    }

    displays.first().copied()
}

fn get_display_bounds(display: CGDirectDisplayID) -> (CGFloat, CGFloat, CGFloat, CGFloat) {
    unsafe {
        let bounds = CGDisplayBounds(display);
        let min_x = bounds.origin.x;
        let max_x = bounds.origin.x + bounds.size.width;
        let min_y = bounds.origin.y;
        let max_y = bounds.origin.y + bounds.size.height;
        (min_x as f64, min_y as f64, max_x as f64, max_y as f64)
    }
}

fn clamp_to_screen_space(
    current_x: CGFloat,
    current_y: CGFloat,
    dx: CGFloat,
    dy: CGFloat,
) -> (CGFloat, CGFloat) {
    // Check which display the mouse is currently on
    // Determine what the location of the mouse would be after applying the move
    // Get the display at the new location
    // If the point is not on a display
    //   Clamp the mouse to the current display
    // Else If the point is on a display
    //   Clamp the mouse to the new display
    let current_display = match get_display_at_point(current_x, current_y) {
        Some(display) => display,
        None => {
            log::warn!("could not get current display!");
            return (current_x, current_y);
        }
    };

    let new_x = current_x + dx;
    let new_y = current_y + dy;

    let final_display = get_display_at_point(new_x, new_y).unwrap_or(current_display);
    let (min_x, min_y, max_x, max_y) = get_display_bounds(final_display);

    (
        new_x.clamp(min_x, max_x - 1.),
        new_y.clamp(min_y, max_y - 1.),
    )
}

#[async_trait]
impl Emulation for MacOSEmulation {
    async fn consume(
        &mut self,
        event: Event,
        handle: EmulationHandle,
    ) -> Result<(), EmulationError> {
        log::trace!("{event:?}");
        match event {
            Event::Pointer(pointer_event) => {
                match pointer_event {
                    PointerEvent::Motion { time: _, dx, dy } => {
                        let mut mouse_location = match self.get_mouse_location() {
                            Some(l) => l,
                            None => {
                                log::warn!("could not get mouse location!");
                                return Ok(());
                            }
                        };

                        let (new_mouse_x, new_mouse_y) =
                            clamp_to_screen_space(mouse_location.x, mouse_location.y, dx, dy);

                        mouse_location.x = new_mouse_x;
                        mouse_location.y = new_mouse_y;

                        // If any button is held, emit a drag event for it;
                        // otherwise emit a normal mouse-moved event.
                        let event_type = self
                            .pressed_buttons
                            .iter()
                            .next()
                            .map(|&btn| drag_event_type(btn))
                            .unwrap_or(CGEventType::MouseMoved);
                        let event = match CGEvent::new_mouse_event(
                            self.event_source.clone(),
                            event_type,
                            mouse_location,
                            CGMouseButton::Left,
                        ) {
                            Ok(e) => e,
                            Err(_) => {
                                log::warn!("mouse event creation failed!");
                                return Ok(());
                            }
                        };
                        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, dx as i64);
                        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, dy as i64);
                        self.post_pointer_event(&event);
                    }
                    PointerEvent::Button {
                        time: _,
                        button,
                        state,
                    } => {
                        // The native relay owns the mouse-down in its own window.
                        // A global down here can grab another app's resize border.
                        if adopt_file_drag(&mut self.pressed_buttons, button, state) {
                            if self.file_drag_owner != Some(handle) {
                                input_event::macos::adopt_file_drag_button();
                            }
                            self.file_drag_owner = Some(handle);
                            return Ok(());
                        }
                        if button == BTN_LEFT && state == 0 {
                            input_event::macos::release_file_drag_button();
                            self.file_drag_owner = None;
                        }
                        // button number for OtherMouse events (3 = back, 4 = forward, etc.)
                        let cg_button_number: Option<i64> = match button {
                            BTN_BACK => Some(3),
                            BTN_FORWARD => Some(4),
                            _ => None,
                        };
                        let (event_type, mouse_button) = match (button, state) {
                            (BTN_LEFT, 1) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
                            (BTN_LEFT, 0) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
                            (BTN_RIGHT, 1) => (CGEventType::RightMouseDown, CGMouseButton::Right),
                            (BTN_RIGHT, 0) => (CGEventType::RightMouseUp, CGMouseButton::Right),
                            (BTN_MIDDLE, 1) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
                            (BTN_MIDDLE, 0) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
                            (BTN_BACK, 1) | (BTN_FORWARD, 1) => {
                                (CGEventType::OtherMouseDown, CGMouseButton::Center)
                            }
                            (BTN_BACK, 0) | (BTN_FORWARD, 0) => {
                                (CGEventType::OtherMouseUp, CGMouseButton::Center)
                            }
                            _ => {
                                log::warn!("invalid button event: {button},{state}");
                                return Ok(());
                            }
                        };
                        // store button state using the evdev button code so
                        // back, forward, and middle are tracked independently
                        if state == 1 {
                            self.pressed_buttons.insert(button);
                        } else {
                            self.pressed_buttons.remove(&button);
                        }

                        // update double-click tracking using the evdev button
                        // code so that back/forward don't alias with middle
                        if state == 1 {
                            if self.previous_button == Some(button)
                                && self
                                    .previous_button_click
                                    .is_some_and(|i| i.elapsed() < DOUBLE_CLICK_INTERVAL)
                            {
                                self.button_click_state += 1;
                            } else {
                                self.button_click_state = 1;
                            }
                            self.previous_button = Some(button);
                            self.previous_button_click = Some(Instant::now());
                        }

                        log::debug!("click_state: {}", self.button_click_state);
                        let location = self.get_mouse_location().unwrap();
                        let event = match CGEvent::new_mouse_event(
                            self.event_source.clone(),
                            event_type,
                            location,
                            mouse_button,
                        ) {
                            Ok(e) => e,
                            Err(()) => {
                                log::warn!("mouse event creation failed!");
                                return Ok(());
                            }
                        };
                        event.set_integer_value_field(
                            EventField::MOUSE_EVENT_CLICK_STATE,
                            self.button_click_state,
                        );
                        // Set the button number for extra buttons (back=3, forward=4)
                        if let Some(btn_num) = cg_button_number {
                            event.set_integer_value_field(
                                EventField::MOUSE_EVENT_BUTTON_NUMBER,
                                btn_num,
                            );
                        }
                        self.post_pointer_event(&event);
                    }
                    PointerEvent::Axis {
                        time: _,
                        axis,
                        value,
                    } => {
                        let value = if natural_scroll_enabled(&self.natural_scroll_key) {
                            -value as i32
                        } else {
                            value as i32
                        };
                        let (count, wheel1, wheel2, wheel3) = match axis {
                            0 => (1, value, 0, 0), // 0 = vertical => 1 scroll wheel device (y axis)
                            1 => (2, 0, value, 0), // 1 = horizontal => 2 scroll wheel devices (y, x) -> (0, x)
                            _ => {
                                log::warn!("invalid scroll event: {axis}, {value}");
                                return Ok(());
                            }
                        };
                        let event = match CGEvent::new_scroll_event(
                            self.event_source.clone(),
                            ScrollEventUnit::PIXEL,
                            count,
                            wheel1,
                            wheel2,
                            wheel3,
                        ) {
                            Ok(e) => e,
                            Err(()) => {
                                log::warn!("scroll event creation failed!");
                                return Ok(());
                            }
                        };
                        self.post_pointer_event(&event);
                    }
                    PointerEvent::AxisDiscrete120 { axis, value } => {
                        let value = if natural_scroll_enabled(&self.natural_scroll_key) {
                            value
                        } else {
                            -value
                        };
                        const LINES_PER_STEP: i32 = 3;
                        let (count, wheel1, wheel2, wheel3) = match axis {
                            0 => (1, value / (120 / LINES_PER_STEP), 0, 0), // 0 = vertical => 1 scroll wheel device (y axis)
                            1 => (2, 0, value / (120 / LINES_PER_STEP), 0), // 1 = horizontal => 2 scroll wheel devices (y, x) -> (0, x)
                            _ => {
                                log::warn!("invalid scroll event: {axis}, {value}");
                                return Ok(());
                            }
                        };
                        let event = match CGEvent::new_scroll_event(
                            self.event_source.clone(),
                            ScrollEventUnit::LINE,
                            count,
                            wheel1,
                            wheel2,
                            wheel3,
                        ) {
                            Ok(e) => e,
                            Err(()) => {
                                log::warn!("scroll event creation failed!");
                                return Ok(());
                            }
                        };
                        self.post_pointer_event(&event);
                    }
                }

                // reset button click state in case it's not a button event
                if !matches!(pointer_event, PointerEvent::Button { .. }) {
                    self.button_click_state = 0;
                }
            }
            Event::Trackpad(trackpad) => {
                // replay only what a capturing Mac forwards
                match trackpad.replayable() {
                    Some(trackpad) => {
                        self.post_trackpad_event(&trackpad);
                        self.button_click_state = 0;
                    }
                    None => log::debug!("ignoring {trackpad}"),
                }
            }
            Event::Keyboard(keyboard_event) => match keyboard_event {
                KeyboardEvent::Key {
                    time: _,
                    key,
                    state,
                } => {
                    // Fallback table for Linux evdev keys that have no macOS CGKeyCode in
                    // the keycode crate's Chromium-derived table. F13/F14/F15 are the
                    // conventional macOS stand-ins for Print Screen / Scroll Lock / Pause,
                    // which do not exist on Apple keyboards.
                    let code: CGKeyCode = match scancode::Linux::try_from(key) {
                        Ok(scancode::Linux::KeySysrq) => 0x69,      // F13
                        Ok(scancode::Linux::KeyScrollLock) => 0x6B, // F14
                        Ok(scancode::Linux::KeyPause) => 0x71,      // F15
                        _ => match KeyMap::from_key_mapping(KeyMapping::Evdev(key as u16)) {
                            Ok(k) => k.mac as CGKeyCode,
                            Err(_) => {
                                log::warn!("unable to map key event");
                                return Ok(());
                            }
                        },
                    };
                    let is_modifier = update_modifiers(&self.modifier_state, key, state);
                    if is_modifier && state == input_event::KEY_REPEATED {
                        return Ok(());
                    }
                    if is_modifier {
                        // Modifier keys are posted as FlagsChanged events carrying
                        // their real keycode (see modifier_key_event). They must NOT
                        // enter the key-repeat machinery: there is only one repeat
                        // slot, so pressing a second modifier would cancel the first
                        // modifier's repeat task and post a keyUp while it is still
                        // physically held, tearing chords apart (issue #450, #357).
                        modifier_key_event(
                            self.event_source.clone(),
                            code,
                            self.modifier_state.get(),
                        );
                    } else {
                        match state {
                            // pressed
                            1 => self.spawn_repeat_task(code).await,
                            input_event::KEY_PRESSED_NO_REPEAT | input_event::KEY_REPEATED => {
                                self.cancel_repeat_task().await;
                                key_event(
                                    self.event_source.clone(),
                                    code,
                                    state,
                                    self.modifier_state.get(),
                                );
                            }
                            _ => {
                                self.cancel_repeat_task().await;
                                key_event(
                                    self.event_source.clone(),
                                    code,
                                    0,
                                    self.modifier_state.get(),
                                );
                            }
                        }
                    }
                }
                KeyboardEvent::Modifiers {
                    depressed,
                    latched,
                    locked,
                    group,
                } => {
                    // The per-key handler above already posts a FlagsChanged
                    // event (with the real keycode) for each modifier Key event
                    // the client sends alongside this state update, so one is
                    // posted here only when the snapshot disagrees with it.
                    // Posting unconditionally would duplicate it — and with the
                    // old bare CGEvent it injected a phantom keycode-0 ("A") key
                    // on every modifier change (#450).
                    let before = self.modifier_state.get();
                    set_modifiers(&self.modifier_state, depressed, latched, locked, group);
                    let after = self.modifier_state.get();
                    if let Some(key) = modifier_resync_key(before, after) {
                        modifier_key_event(self.event_source.clone(), key, after);
                    }
                }
            },
        }
        // FIXME
        Ok(())
    }

    async fn create(&mut self, _handle: EmulationHandle) {}

    async fn destroy(&mut self, handle: EmulationHandle) {
        self.dock_swipe.finish(&self.event_source);
        if self.file_drag_owner == Some(handle) {
            if let Err(error) = self
                .consume(
                    Event::Pointer(PointerEvent::Button {
                        time: 0,
                        button: BTN_LEFT,
                        state: 0,
                    }),
                    handle,
                )
                .await
            {
                log::warn!("could not release adopted file drag: {error}");
            }
        }
    }

    async fn terminate(&mut self) {
        self.dock_swipe.finish(&self.event_source);
        self.cancel_repeat_task().await;
    }

    /// Place the cursor on `pos` edge at the normalized `cross_axis` offset
    /// the peer reported, so it appears where it left the other screen.
    async fn warp_cursor(
        &mut self,
        _handle: EmulationHandle,
        pos: WarpPosition,
        cross_axis: f32,
    ) -> Result<(), EmulationError> {
        if !cross_axis.is_finite() {
            return Ok(());
        }
        let edge = match pos {
            WarpPosition::Left => Edge::Left,
            WarpPosition::Right => Edge::Right,
            WarpPosition::Top => Edge::Top,
            WarpPosition::Bottom => Edge::Bottom,
        };
        let Some((edge_coordinate, cross_coordinate)) =
            EdgeSegments::from_rectangles(edge, display_rectangles()).denormalize(cross_axis)
        else {
            return Ok(());
        };
        let (x, y) = match edge {
            Edge::Left | Edge::Right => (edge_coordinate, cross_coordinate),
            Edge::Top | Edge::Bottom => (cross_coordinate, edge_coordinate),
        };
        let location = CGPoint::new(x as CGFloat, y as CGFloat);
        // Move synchronously so the first relative input cannot read the old
        // capture position while the notification event is still queued.
        CGDisplay::warp_mouse_cursor_position(location).map_err(EmulationError::CoreGraphics)?;
        // Notify applications too, without making the capture tap interpret
        // this absolute placement as physical motion across another edge.
        match CGEvent::new_mouse_event(
            self.event_source.clone(),
            CGEventType::MouseMoved,
            location,
            CGMouseButton::Left,
        ) {
            Ok(event) => {
                event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, 0);
                event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, 0);
                self.post_pointer_event(&event);
            }
            Err(_) => log::warn!("cursor warp: mouse event creation failed"),
        }
        log::debug!("warped cursor to {edge:?} edge @ ({x}, {y})");
        Ok(())
    }
}

/// Bounds of every active display in global (CGEvent) coordinates.
fn display_rectangles() -> Vec<Rect> {
    CGDisplay::active_displays()
        .unwrap_or_default()
        .into_iter()
        .map(|id| {
            let b = CGDisplay::new(id).bounds();
            Rect {
                x: b.origin.x.round() as i32,
                y: b.origin.y.round() as i32,
                width: b.size.width.round() as i32,
                height: b.size.height.round() as i32,
            }
        })
        .collect()
}

fn update_modifiers(modifiers: &Cell<XMods>, key: u32, state: u8) -> bool {
    if let Ok(key) = scancode::Linux::try_from(key) {
        // Caps Lock is a LOCKING modifier: a press toggles a persistent state
        // rather than being active only while physically held. Toggle on
        // key-down and ignore key-up, so the AlphaShift flag stays set on every
        // following keystroke until Caps Lock is pressed again. (A synthetic
        // CGEvent can't flip the hardware Caps Lock LED, but carrying the flag
        // produces the correct upper-case output — and, like real Caps Lock,
        // leaves the number-row symbols unshifted.)
        if matches!(key, scancode::Linux::KeyCapsLock) {
            if matches!(state, 1 | input_event::KEY_PRESSED_NO_REPEAT) {
                let mut mods = modifiers.get();
                mods.toggle(XMods::LockMask);
                modifiers.set(mods);
            }
            return true;
        }
        let mask = match key {
            scancode::Linux::KeyLeftShift | scancode::Linux::KeyRightShift => XMods::ShiftMask,
            scancode::Linux::KeyLeftCtrl | scancode::Linux::KeyRightCtrl => XMods::ControlMask,
            scancode::Linux::KeyLeftAlt => XMods::LeftAlt,
            scancode::Linux::KeyRightalt => XMods::RightAlt,
            scancode::Linux::KeyLeftMeta | scancode::Linux::KeyRightmeta => XMods::Mod4Mask,
            _ => XMods::empty(),
        };
        // unchanged
        if mask.is_empty() {
            return false;
        }
        let mut mods = modifiers.get();
        match state {
            1 | input_event::KEY_PRESSED_NO_REPEAT => mods.insert(mask),
            0 => mods.remove(mask),
            _ => {}
        }
        if mask.intersects(XMods::LeftAlt | XMods::RightAlt) {
            mods.set(
                XMods::Mod1Mask,
                mods.intersects(XMods::LeftAlt | XMods::RightAlt),
            );
        }
        modifiers.set(mods);
        true
    } else {
        false
    }
}

fn set_modifiers(
    active_modifiers: &Cell<XMods>,
    depressed: u32,
    latched: u32,
    locked: u32,
    group: u32,
) {
    let mut depressed = XMods::from_bits(depressed).unwrap_or_default();
    // Wire modifier snapshots have no left/right information. Preserve the
    // side learned from key events, but clear it on reset or Option release.
    depressed.remove(XMods::LeftAlt | XMods::RightAlt);
    if depressed.contains(XMods::Mod1Mask) {
        depressed |= active_modifiers.get() & (XMods::LeftAlt | XMods::RightAlt);
    }
    let _latched = XMods::from_bits(latched).unwrap_or_default();
    let locked = XMods::from_bits_truncate(locked);
    let _group = XMods::from_bits(group).unwrap_or_default();

    active_modifiers.replace(depressed | (locked & XMods::LockMask));
}

fn to_cgevent_flags(depressed: XMods) -> CGEventFlags {
    let mut flags = CGEventFlags::empty();
    if depressed.contains(XMods::ShiftMask) {
        flags |= CGEventFlags::CGEventFlagShift;
    }
    if depressed.contains(XMods::LockMask) {
        flags |= CGEventFlags::CGEventFlagAlphaShift;
    }
    if depressed.contains(XMods::ControlMask) {
        flags |= CGEventFlags::CGEventFlagControl;
    }
    // Mod1 is Alt. Mod5 is ISO_Level3_Shift (AltGr), which is how the Alt key is
    // reported on many xkb keymaps (including COSMIC's default) in the wholesale
    // Modifiers state events. Map both to Option so Alt/Option chords are not
    // silently dropped (issue #450).
    if depressed.contains(XMods::Mod1Mask) || depressed.contains(XMods::Mod5Mask) {
        flags |= CGEventFlags::CGEventFlagAlternate;
        // iTerm2's extended keyboard protocol checks these device-specific
        // flags to recognize Option as Alt. A generic mask alone is not enough.
        // Use left Option when a backend provides only a Mod1 snapshot; AltGr
        // (Mod5) is physically the right Alt key.
        let right = depressed.intersects(XMods::RightAlt | XMods::Mod5Mask);
        if depressed.contains(XMods::LeftAlt)
            || (depressed.contains(XMods::Mod1Mask) && !depressed.contains(XMods::RightAlt))
        {
            flags |= CGEventFlags::from_bits_retain(0x20); // NX_DEVICELALTKEYMASK
        }
        if right {
            flags |= CGEventFlags::from_bits_retain(0x40); // NX_DEVICERALTKEYMASK
        }
    }
    if depressed.contains(XMods::Mod4Mask) {
        flags |= CGEventFlags::CGEventFlagCommand;
    }
    flags
}

// From X11/X.h
bitflags! {
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
    struct XMods: u32 {
        const ShiftMask = (1<<0);
        const LockMask = (1<<1);
        const ControlMask = (1<<2);
        const Mod1Mask = (1<<3);
        const Mod2Mask = (1<<4);
        const Mod3Mask = (1<<5);
        const Mod4Mask = (1<<6);
        const Mod5Mask = (1<<7);
        // Local bookkeeping only; not X11/wire modifier bits.
        const LeftAlt = (1<<8);
        const RightAlt = (1<<9);
    }
}

#[cfg(test)]
mod repeat_tests {
    use super::*;

    #[test]
    fn file_drag_adopts_the_held_button_without_requesting_a_click() {
        let mut pressed = HashSet::new();
        assert!(!adopt_file_drag(&mut pressed, BTN_LEFT, 1));
        assert!(pressed.is_empty());
        assert!(adopt_file_drag(
            &mut pressed,
            BTN_LEFT,
            input_event::BUTTON_ADOPT_FILE_DRAG
        ));
        assert!(pressed.contains(&BTN_LEFT));
        assert!(matches!(
            drag_event_type(BTN_LEFT),
            CGEventType::LeftMouseDragged
        ));
        assert!(!adopt_file_drag(&mut pressed, BTN_LEFT, 0));
        assert!(!adopt_file_drag(
            &mut pressed,
            BTN_RIGHT,
            input_event::BUTTON_ADOPT_FILE_DRAG
        ));
    }

    #[test]
    fn option_side_survives_snapshots_and_clears_on_release() {
        for (key, side) in [
            (scancode::Linux::KeyLeftAlt, 0x20),
            (scancode::Linux::KeyRightalt, 0x40),
        ] {
            let mods = Cell::new(XMods::empty());
            update_modifiers(&mods, key as u32, input_event::KEY_PRESSED_NO_REPEAT);
            set_modifiers(&mods, XMods::Mod1Mask.bits(), 0, 0, 0);
            assert_eq!(to_cgevent_flags(mods.get()).bits(), 0x80000 | side);
            update_modifiers(&mods, key as u32, 0);
            assert!(to_cgevent_flags(mods.get()).is_empty());

            update_modifiers(&mods, key as u32, 1);
            set_modifiers(&mods, 0, 0, 0, 0);
            assert!(to_cgevent_flags(mods.get()).is_empty());
        }
        assert_eq!(to_cgevent_flags(XMods::Mod1Mask).bits(), 0x80020);
        let mods = Cell::new(XMods::empty());
        update_modifiers(&mods, scancode::Linux::KeyLeftAlt as u32, 1);
        update_modifiers(&mods, scancode::Linux::KeyRightalt as u32, 1);
        assert_eq!(to_cgevent_flags(mods.get()).bits(), 0x80060);
        update_modifiers(&mods, scancode::Linux::KeyLeftAlt as u32, 0);
        assert_eq!(to_cgevent_flags(mods.get()).bits(), 0x80040);
        update_modifiers(&mods, scancode::Linux::KeyRightalt as u32, 0);
        assert!(to_cgevent_flags(mods.get()).is_empty());
    }

    #[test]
    fn wheel_notches_keep_their_native_deltas() {
        let source = CGEventSource::new(CGEventSourceStateID::Private).unwrap();
        // macOS reports one line for all of these
        for points in [1i64, 3, 12, 19] {
            let mut wheel = TrackpadEvent::new(CG_SCROLL_WHEEL);
            for (field, value) in [
                (11, TrackpadValue::Integer(-1)),
                (88, TrackpadValue::Integer(0)),
                (93, TrackpadValue::Double(points as f64 / -10.0)),
                (96, TrackpadValue::Integer(-points)),
                (137, TrackpadValue::Integer(1)),
            ] {
                wheel.push(field, value).unwrap();
            }
            let event = cg_event_from(&source, &wheel).unwrap();
            let integer = |field| event.get_integer_value_field(field);
            assert_eq!(integer(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS), 0);
            assert_eq!(integer(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1), -1);
            assert_eq!(
                integer(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1),
                -points
            );
            let fixed = event
                .get_double_value_field(EventField::SCROLL_WHEEL_EVENT_FIXED_POINT_DELTA_AXIS_1);
            assert!((fixed + points as f64 / 10.0).abs() < 1e-4, "{fixed}");
        }
    }

    #[test]
    fn modifier_flags_changed_keeps_the_option_side() {
        const NON_COALESCED: u64 = 0x100;
        for (key, side) in [
            (scancode::Linux::KeyLeftAlt, 0x20),
            (scancode::Linux::KeyRightalt, 0x40),
        ] {
            let mods = Cell::new(XMods::empty());
            update_modifiers(&mods, key as u32, input_event::KEY_PRESSED_NO_REPEAT);
            assert_eq!(
                modifier_flags_changed_flags(mods.get()).bits(),
                0x80000 | NON_COALESCED | side
            );
        }
        // AltGr from a modifier snapshot is the right Option key
        assert_eq!(
            modifier_flags_changed_flags(XMods::Mod5Mask).bits(),
            0x80000 | NON_COALESCED | 0x40
        );
        assert_eq!(to_cgevent_flags(XMods::Mod5Mask).bits(), 0x80040);
        // Shift, Control and Command carry their left device bit
        assert_eq!(
            modifier_flags_changed_flags(XMods::ShiftMask | XMods::ControlMask | XMods::Mod4Mask)
                .bits(),
            0x20000 | 0x40000 | 0x100000 | NON_COALESCED | 0x2 | 0x1 | 0x8
        );
        assert_eq!(
            modifier_flags_changed_flags(XMods::empty()).bits(),
            NON_COALESCED
        );
    }

    #[test]
    fn caps_lock_toggles_and_follows_the_locked_snapshot() {
        let caps = scancode::Linux::KeyCapsLock as u32;
        let mods = Cell::new(XMods::empty());
        // a peer that reports each physical press and release
        assert!(update_modifiers(&mods, caps, 1));
        assert!(update_modifiers(&mods, caps, 0));
        assert_eq!(mods.get(), XMods::LockMask);
        // the lock survives snapshots sent with other keys
        set_modifiers(&mods, XMods::ShiftMask.bits(), 0, XMods::LockMask.bits(), 0);
        assert_eq!(mods.get(), XMods::ShiftMask | XMods::LockMask);
        // presses from a peer that times its own key repeat toggle too
        assert!(update_modifiers(
            &mods,
            caps,
            input_event::KEY_PRESSED_NO_REPEAT
        ));
        assert!(update_modifiers(&mods, caps, 0));
        assert_eq!(mods.get(), XMods::ShiftMask);

        // a Mac peer reports lock on as a press and lock off as a release,
        // each followed by a snapshot; the snapshot turns the lock off
        let mods = Cell::new(XMods::empty());
        update_modifiers(&mods, caps, 1);
        set_modifiers(&mods, XMods::LockMask.bits(), 0, XMods::LockMask.bits(), 0);
        assert_eq!(mods.get(), XMods::LockMask);
        update_modifiers(&mods, caps, 0);
        set_modifiers(&mods, 0, 0, 0, 0);
        assert!(mods.get().is_empty());
    }

    #[test]
    fn snapshots_resync_only_what_key_events_did_not_report() {
        let caps = scancode::Linux::KeyCapsLock as u32;
        let lock = XMods::LockMask.bits();
        let snapshot = |mods: &Cell<XMods>, depressed: u32, locked: u32| {
            let before = mods.get();
            set_modifiers(mods, depressed, 0, locked, 0);
            modifier_resync_key(before, mods.get())
        };

        // Mac peer turns Caps Lock on: the key event reports it
        let mods = Cell::new(XMods::empty());
        update_modifiers(&mods, caps, input_event::KEY_PRESSED_NO_REPEAT);
        assert_eq!(snapshot(&mods, lock, lock), None);
        // ... and off: the release does not toggle, so its FlagsChanged still
        // carries the lock and the snapshot has to clear it
        update_modifiers(&mods, caps, 0);
        assert!(
            modifier_flags_changed_flags(mods.get()).contains(CGEventFlags::CGEventFlagAlphaShift)
        );
        assert_eq!(snapshot(&mods, 0, 0), Some(0x39));
        assert_eq!(modifier_flags_changed_flags(mods.get()).bits(), 0x100);

        // an ordinary press and release is reported by its key events alone
        let shift = scancode::Linux::KeyLeftShift as u32;
        update_modifiers(&mods, shift, input_event::KEY_PRESSED_NO_REPEAT);
        assert_eq!(snapshot(&mods, XMods::ShiftMask.bits(), 0), None);
        update_modifiers(&mods, shift, 0);
        assert_eq!(snapshot(&mods, 0, 0), None);

        // left Shift released while right Shift is still held
        update_modifiers(&mods, shift, input_event::KEY_PRESSED_NO_REPEAT);
        update_modifiers(&mods, shift, 0);
        assert_eq!(snapshot(&mods, XMods::ShiftMask.bits(), 0), Some(0x38));
        // a lost release is healed by the next snapshot
        assert_eq!(snapshot(&mods, 0, 0), Some(0x38));

        // the Option side alone never triggers a resync, and names its key
        let alt = scancode::Linux::KeyRightalt as u32;
        update_modifiers(&mods, alt, input_event::KEY_PRESSED_NO_REPEAT);
        assert_eq!(snapshot(&mods, XMods::Mod1Mask.bits(), 0), None);
        assert_eq!(snapshot(&mods, 0, 0), Some(0x3D));
        assert_eq!(snapshot(&mods, XMods::Mod1Mask.bits(), 0), Some(0x3A));
        assert_eq!(snapshot(&mods, XMods::Mod5Mask.bits(), 0), None);
    }

    #[tokio::test]
    async fn release_before_repeat_task_first_poll_does_not_hang() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let notify = Arc::new(Notify::new());
                let waiter = notify.clone();
                let mut task = Some(tokio::task::spawn_local(async move {
                    waiter.notified().await;
                }));
                let result = tokio::time::timeout(
                    Duration::from_millis(100),
                    stop_repeat_task(&mut task, &notify),
                )
                .await;
                assert!(
                    result.is_ok(),
                    "key release lost before repeat task started"
                );
            })
            .await;
    }
}
