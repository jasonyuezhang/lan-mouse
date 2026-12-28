//! Replays a synthetic pinch, phased scroll or mouse wheel through the real wire encoding
//! and a DTLS session, and reports event rate and capture-to-replay latency.
//! It posts no input: the receiver decodes and filters each event as the
//! daemon does, then discards it. Use it to compare network paths between two
//! machines without touching the running daemons.
//!
//! ```sh
//! # on the receiving machine
//! cargo run --release --no-default-features --example trackpad_latency -- recv 4299
//! # on the sending machine, once per path
//! cargo run --release --no-default-features --example trackpad_latency -- send <ip>:4299 pinch
//! cargo run --release --no-default-features --example trackpad_latency -- send <ip>:4299 scroll
//! cargo run --release --no-default-features --example trackpad_latency -- send <ip>:4299 wheel
//! ```
//!
//! Latency is the round trip of each event's acknowledgement divided by two,
//! so the two clocks need not agree. `late` counts frames that arrived more
//! than one frame interval behind schedule, which is what a gesture shows as
//! a stutter.
use input_event::{
    Event, TrackpadEvent,
    trackpad::{CG_GESTURE, CG_SCROLL_WHEEL, TrackpadValue::*},
};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;
use webrtc_dtls::{
    config::{ClientAuthType::RequireAnyClientCert, Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
    listener::listen,
};
use webrtc_util::{Conn, conn::Listener};

/// Frames per second of a trackpad gesture.
const FRAME_RATE: u32 = 120;
/// Notches per second of a briskly turned mouse wheel.
const NOTCH_RATE: u32 = 30;
const SECONDS: u32 = 10;
/// Capacity of the queue between the macOS event tap and the daemon.
const CAPTURE_QUEUE: usize = 32;
/// Spare forwarded fields that carry the frame number.
const SEQUENCE_FIELD: u8 = 190;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let run = async {
        match args.as_slice() {
            ["recv", port] => recv(port.parse().expect("port")).await,
            ["send", addr, kind @ ("pinch" | "scroll" | "wheel")] => {
                send(addr.parse().expect("ip:port"), kind).await
            }
            _ => {
                eprintln!("usage: trackpad_latency recv <port> | send <ip:port> pinch|scroll|wheel")
            }
        }
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(tokio::task::LocalSet::new().run_until(run));
}

fn config() -> Config {
    Config {
        certificates: vec![
            Certificate::generate_self_signed(["ignored".to_owned()]).expect("certificate"),
        ],
        insecure_skip_verify: true,
        extended_master_secret: ExtendedMasterSecretType::Require,
        ..Default::default()
    }
}

fn rate(wheel: bool) -> u32 {
    if wheel { NOTCH_RATE } else { FRAME_RATE }
}

/// One frame as the capturing Mac forwards it: a pinch is a zoom event and a
/// bare terminator, a scroll is one event with its deltas and phase, a wheel
/// notch has deltas only.
fn frame(kind: &str, sequence: u32, last: bool) -> Vec<TrackpadEvent> {
    let phase = match (sequence, last) {
        (0, _) => 1,
        (_, true) => 4,
        _ => 2,
    };
    let mut event;
    if kind == "pinch" {
        event = TrackpadEvent::new(CG_GESTURE);
        event.push(110, Integer(8)).unwrap();
        event.push(113, Double(0.004)).unwrap();
        event.push(132, Integer(phase)).unwrap();
    } else if kind == "wheel" {
        event = TrackpadEvent::new(CG_SCROLL_WHEEL);
        event.push(11, Integer(-1)).unwrap();
        event.push(88, Integer(0)).unwrap();
        event.push(93, Double(-0.4)).unwrap();
        event.push(96, Integer(-4)).unwrap();
        event.push(137, Integer(1)).unwrap();
    } else {
        event = TrackpadEvent::new(CG_SCROLL_WHEEL);
        event.push(11, Integer(-1)).unwrap();
        event.push(88, Integer(1)).unwrap();
        event.push(93, Double(-0.4)).unwrap();
        event.push(96, Integer(-4)).unwrap();
        event.push(99, Integer(phase)).unwrap();
        event.push(137, Integer(1)).unwrap();
    }
    event
        .push(SEQUENCE_FIELD, Integer(sequence.into()))
        .unwrap();
    if kind == "pinch" {
        vec![event, TrackpadEvent::new(CG_GESTURE)]
    } else {
        vec![event]
    }
}

fn sequence(event: &TrackpadEvent) -> Option<u32> {
    event.fields().find_map(|(field, value)| match value {
        Integer(v) if field == SEQUENCE_FIELD => Some(v as u32),
        _ => None,
    })
}

async fn recv(port: u16) {
    let config = Config {
        client_auth: RequireAnyClientCert,
        ..config()
    };
    let listener = listen(SocketAddr::from(([0, 0, 0, 0], port)), config)
        .await
        .expect("listen");
    println!("listening on {port}");
    loop {
        let Ok((conn, addr)) = listener.accept().await else {
            continue;
        };
        tokio::task::spawn_local(async move {
            let mut received = [0u8; 1024];
            let mut arrivals: Vec<(u32, Instant)> = vec![];
            let mut events = 0u32;
            let mut wheel = false;
            while let Ok(size) = conn.recv(&mut received).await {
                if size == 0 || size > MAX_EVENT_SIZE {
                    continue;
                }
                let mut buf = [0u8; MAX_EVENT_SIZE];
                buf[..size].copy_from_slice(&received[..size]);
                let event = match ProtoEvent::try_from(buf) {
                    Ok(ProtoEvent::Input(Event::Trackpad(event))) => event,
                    // lets a daemon's connection code be pointed at this listener
                    Ok(ProtoEvent::Ping) => {
                        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) =
                            ProtoEvent::Pong(true).into();
                        let _ = conn.send(&buf[..len]).await;
                        continue;
                    }
                    _ => continue,
                };
                // what the emulation replays
                let Some(event) = event.replayable() else {
                    continue;
                };
                events += 1;
                wheel = event.is_wheel();
                if let Some(sequence) = sequence(&event) {
                    arrivals.push((sequence, Instant::now()));
                    let (buf, len): ([u8; MAX_EVENT_SIZE], usize) =
                        ProtoEvent::Ack(sequence).into();
                    let _ = conn.send(&buf[..len]).await;
                }
            }
            report_arrivals(addr, events, &arrivals, rate(wheel));
        });
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    match sorted.len() {
        0 => f64::NAN,
        n => sorted[((n as f64 * p) as usize).min(n - 1)],
    }
}

fn report_arrivals(addr: SocketAddr, events: u32, arrivals: &[(u32, Instant)], rate: u32) {
    let (Some(first), Some(last)) = (arrivals.first(), arrivals.last()) else {
        return;
    };
    let seconds = last.1.duration_since(first.1).as_secs_f64();
    let mut gaps: Vec<f64> = arrivals
        .windows(2)
        .map(|w| w[1].1.duration_since(w[0].1).as_secs_f64() * 1e3)
        .collect();
    gaps.sort_by(f64::total_cmp);
    let interval = 1e3 / f64::from(rate);
    println!(
        "from {addr}: {events} events replayed, {:.0} events/s, {:.0} frames/s; \
         gap between frames p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms; \
         {} gaps over two frame intervals",
        f64::from(events) / seconds,
        arrivals.len() as f64 / seconds,
        percentile(&gaps, 0.5),
        percentile(&gaps, 0.95),
        percentile(&gaps, 1.0),
        gaps.iter().filter(|gap| **gap > 2.0 * interval).count(),
    );
}

async fn send(addr: SocketAddr, kind: &str) {
    let rate = rate(kind == "wheel");
    let frames = rate * SECONDS;
    let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await.expect("bind"));
    socket.connect(addr).await.expect("connect");
    let conn = Arc::new(
        DTLSConn::new(socket, config(), true, None)
            .await
            .expect("dtls handshake"),
    );

    // The event tap runs on its own thread and never blocks on the daemon.
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(CAPTURE_QUEUE);
    let tap_kind = kind.to_owned();
    let tap = std::thread::spawn(move || {
        let start = Instant::now();
        let (mut captured, mut dropped) = (0u32, 0u32);
        for sequence in 0..frames {
            let due = start + Duration::from_secs(1) * sequence / rate;
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            let now = Instant::now();
            for event in frame(&tap_kind, sequence, sequence + 1 == frames) {
                captured += 1;
                if event_tx.try_send((now, event)).is_err() {
                    dropped += 1;
                }
            }
        }
        (captured, dropped, start.elapsed())
    });

    let mut sent_at = vec![None; frames as usize];
    let mut round_trips: Vec<f64> = vec![];
    let mut received = [0u8; 1024];
    let mut emitted = 0u32;
    let mut closed = false;
    let mut deadline = None;
    loop {
        let idle = tokio::time::sleep_until(
            deadline.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(60)),
        );
        tokio::select! {
            event = event_rx.recv(), if !closed => match event {
                Some((captured_at, event)) => {
                    if let Some(sequence) = sequence(&event) {
                        sent_at[sequence as usize] = Some(captured_at);
                    }
                    let (buf, len): ([u8; MAX_EVENT_SIZE], usize) =
                        ProtoEvent::Input(Event::Trackpad(event)).into();
                    conn.send(&buf[..len]).await.expect("send");
                    emitted += 1;
                }
                None => {
                    closed = true;
                    deadline = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                }
            },
            size = conn.recv(&mut received) => {
                let Ok(size) = size else { break };
                if size == 0 || size > MAX_EVENT_SIZE {
                    continue;
                }
                let mut buf = [0u8; MAX_EVENT_SIZE];
                buf[..size].copy_from_slice(&received[..size]);
                if let Ok(ProtoEvent::Ack(sequence)) = ProtoEvent::try_from(buf) {
                    if let Some(Some(at)) = sent_at.get(sequence as usize) {
                        round_trips.push(at.elapsed().as_secs_f64() * 1e3);
                    }
                }
            },
            _ = idle => break,
        }
    }
    let _ = conn.close().await;
    let (captured, dropped, elapsed) = tap.join().expect("tap thread");
    let seconds = elapsed.as_secs_f64();

    let interval = 1e3 / f64::from(rate);
    let best = round_trips.iter().copied().fold(f64::INFINITY, f64::min);
    let late = round_trips
        .iter()
        .filter(|trip| **trip - best > 2.0 * interval)
        .count();
    let mut latency: Vec<f64> = round_trips.iter().map(|trip| trip / 2.0).collect();
    latency.sort_by(f64::total_cmp);
    println!(
        "{kind} to {addr}: captured {:.0} events/s, emitted {:.0} events/s, \
         {dropped} dropped at the capture queue, {} of {frames} frames unanswered; \
         capture-to-replay latency p50 {:.2} ms, p95 {:.2} ms, max {:.2} ms; \
         {late} frames late by more than one frame interval ({:.1}%)",
        f64::from(captured) / seconds,
        f64::from(emitted) / seconds,
        frames as usize - round_trips.len(),
        percentile(&latency, 0.5),
        percentile(&latency, 0.95),
        percentile(&latency, 1.0),
        100.0 * late as f64 / f64::from(frames),
    );
}
