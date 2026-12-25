//! Deciding by age without trusting one reading of the system's clock.

use std::time::{Duration, Instant};

/// Gives the time by which things may be judged too old to keep. The system's clock can jump
/// ahead (a wrong time server, a flat battery), which would make everything old at once. So a
/// reading counts only when an earlier one, at least a set monotonic time before, agrees: the
/// result is the earlier of the two, and something is old by it only if both found it old.
#[derive(Debug)]
pub struct AgeClock {
    apart: Duration,
    last: Option<(Instant, i64)>,
}

impl AgeClock {
    /// A clock that compares readings at least `apart` from each other.
    pub fn new(apart: Duration) -> Self {
        Self { apart, last: None }
    }

    /// Takes the reading `now_ms` (milliseconds since the Unix epoch) made at `at`. Returns
    /// the time to judge ages by; `None` for the first reading and for one too soon after the
    /// one before, which is then left out.
    pub fn reading(&mut self, at: Instant, now_ms: i64) -> Option<i64> {
        let Some((last_at, last_ms)) = self.last else {
            self.last = Some((at, now_ms));
            return None;
        };
        if at.saturating_duration_since(last_at) < self.apart {
            return None;
        }
        self.last = Some((at, now_ms));
        Some(last_ms.min(now_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reading_counts_when_an_earlier_one_agrees() {
        let hour = Duration::from_secs(3600);
        let start = Instant::now();
        let at = |hours: u32| start + hour * hours;
        let mut clock = AgeClock::new(hour);
        assert_eq!(clock.reading(at(0), 0), None);
        assert_eq!(clock.reading(at(0) + hour / 2, 1), None, "too soon");
        assert_eq!(clock.reading(at(1), 10), Some(0));
        // A jump ahead that is put right before the next reading never counts.
        assert_eq!(clock.reading(at(2), 1_000_000), Some(10));
        assert_eq!(clock.reading(at(3), 30), Some(30));
        assert_eq!(clock.reading(at(4), 40), Some(30));
    }
}
