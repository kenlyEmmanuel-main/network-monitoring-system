//! Notices when the laptop slept.

use std::fs;
use std::time::{Duration, Instant};

/// The two clocks are read one after the other, so small differences mean nothing.
const NOISE: Duration = Duration::from_secs(2);

/// Compares a clock that runs during sleep with one that does not, so corrections to the
/// wall clock are never mistaken for sleep.
pub struct SleepWatch {
    boot: Option<Duration>,
    awake: Instant,
}

impl SleepWatch {
    pub fn start() -> Self {
        Self { boot: uptime(), awake: Instant::now() }
    }

    /// Time slept since `start` or the previous call.
    pub fn slept(&mut self) -> Duration {
        let last = std::mem::replace(self, Self::start());
        match (last.boot, self.boot) {
            (Some(before), Some(after)) => {
                asleep(after.saturating_sub(before), self.awake.duration_since(last.awake))
            }
            _ => Duration::ZERO,
        }
    }
}

fn asleep(with_sleep: Duration, without_sleep: Duration) -> Duration {
    let gap = with_sleep.saturating_sub(without_sleep);
    if gap < NOISE { Duration::ZERO } else { gap }
}

/// Time since boot, including time spent suspended.
fn uptime() -> Option<Duration> {
    let text = fs::read_to_string("/proc/uptime").ok()?;
    Duration::try_from_secs_f64(text.split_whitespace().next()?.parse().ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_clear_gap_is_sleep() {
        let s = Duration::from_secs;
        assert_eq!(asleep(s(61), s(60)), Duration::ZERO);
        assert_eq!(asleep(s(360), s(60)), s(300));
        assert_eq!(asleep(s(59), s(60)), Duration::ZERO);
    }
}
