//! Notices that this machine slept, from the gap between a clock that keeps
//! counting while suspended and one that stops.

use std::time::Duration;

/// Shorter gaps are scheduling jitter between the two clock reads.
const MIN_SLEEP: Duration = Duration::from_secs(1);

pub(crate) struct ResumeDetector {
    suspended: Option<Duration>,
}

impl ResumeDetector {
    pub(crate) fn new() -> Self {
        Self {
            suspended: suspended_since_boot(),
        }
    }

    /// Whether the machine slept since the previous call.
    pub(crate) fn resumed(&mut self) -> bool {
        self.observe(suspended_since_boot())
    }

    fn observe(&mut self, now: Option<Duration>) -> bool {
        let previous = std::mem::replace(&mut self.suspended, now);
        matches!((previous, now), (Some(previous), Some(now)) if now.saturating_sub(previous) >= MIN_SLEEP)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn suspended_since_boot() -> Option<Duration> {
    #[cfg(target_os = "macos")]
    let (with_sleep, without_sleep) = (libc::CLOCK_MONOTONIC_RAW, libc::CLOCK_UPTIME_RAW);
    #[cfg(target_os = "linux")]
    let (with_sleep, without_sleep) = (libc::CLOCK_BOOTTIME, libc::CLOCK_MONOTONIC);
    let read = |clock| {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid, writable timespec.
        (unsafe { libc::clock_gettime(clock, &mut ts) } == 0)
            .then(|| Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
    };
    Some(read(with_sleep)?.saturating_sub(read(without_sleep)?))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn suspended_since_boot() -> Option<Duration> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detector(start: Option<u64>) -> ResumeDetector {
        ResumeDetector {
            suspended: start.map(Duration::from_millis),
        }
    }

    #[test]
    fn sleeping_is_reported_once() {
        let mut d = detector(Some(5_000));
        assert!(!d.observe(Some(Duration::from_millis(5_002))));
        assert!(d.observe(Some(Duration::from_millis(65_002))));
        assert!(!d.observe(Some(Duration::from_millis(65_002))));
    }

    #[test]
    fn unknown_clocks_never_report_sleep() {
        let mut d = detector(None);
        assert!(!d.observe(Some(Duration::from_secs(60))));
        assert!(!d.observe(None));
        assert!(!d.observe(Some(Duration::from_secs(600))));
    }

    #[test]
    fn clocks_are_readable_here() {
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            assert!(suspended_since_boot().is_some());
        }
    }
}
