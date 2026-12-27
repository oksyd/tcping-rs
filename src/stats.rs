use crate::{Counts, LatencyStats, Outcome};
use std::time::Duration;

enum JitterP95 {
    Exact(Vec<Duration>),
    Streaming {
        positions: [u64; 5],
        heights: [f64; 5],
    },
}

impl JitterP95 {
    const PERCENTILE: usize = 95;
    const PROBABILITIES: [f64; 5] = {
        let p = Self::PERCENTILE as f64 / 100.0;
        [0.0, p / 2.0, p, (1.0 + p) / 2.0, 1.0]
    };
    const WARMUP: usize = 100;

    fn len(&self) -> u64 {
        match self {
            Self::Exact(samples) => samples.len() as u64,
            Self::Streaming { positions, .. } => positions[4] + 1,
        }
    }

    fn estimate(&self) -> Option<Duration> {
        let nanos = match self {
            Self::Exact(samples) => {
                let rank = samples.len().checked_sub(1)? * Self::PERCENTILE;
                let lo = samples[rank / 100].as_nanos();
                let hi = samples[rank.div_ceil(100)].as_nanos();
                lo + ((hi - lo) * (rank % 100) as u128 + 50) / 100
            }
            Self::Streaming { heights, .. } => {
                // Duration::MAX rounds up to 2^64 seconds as a float.
                (heights[2].round() as u128).min(Duration::MAX.as_nanos())
            }
        };
        Some(Duration::from_nanos_u128(nanos))
    }

    fn observe(&mut self, sample: Duration) {
        match self {
            Self::Exact(samples) => {
                let index = samples.partition_point(|&value| value <= sample);
                samples.insert(index, sample);
                if samples.len() > Self::WARMUP {
                    // Seed the five P² markers from the sorted samples, then release the buffer.
                    let positions =
                        Self::PROBABILITIES.map(|p| (p * Self::WARMUP as f64).round() as u64);
                    let heights = positions.map(|i| samples[i as usize].as_nanos() as f64);
                    *self = Self::Streaming { positions, heights };
                }
            }
            Self::Streaming { positions, heights } => {
                let x = sample.as_nanos() as f64;
                heights[0] = heights[0].min(x);
                heights[4] = heights[4].max(x);
                let k = heights[1..4].partition_point(|&height| height <= x);
                for position in &mut positions[k + 1..] {
                    *position += 1;
                }
                for i in 1..=3 {
                    let desired = positions[4] as f64 * Self::PROBABILITIES[i];
                    let delta = desired - positions[i] as f64;
                    if delta >= 1.0 && positions[i + 1] - positions[i] > 1 {
                        heights[i] = Self::adjusted_height(positions, heights, i, 1.0);
                        positions[i] += 1;
                    } else if delta <= -1.0 && positions[i] - positions[i - 1] > 1 {
                        heights[i] = Self::adjusted_height(positions, heights, i, -1.0);
                        positions[i] -= 1;
                    }
                }
            }
        }
    }

    fn adjusted_height(positions: &[u64; 5], heights: &[f64; 5], i: usize, step: f64) -> f64 {
        let left = (positions[i] - positions[i - 1]) as f64;
        let right = (positions[i + 1] - positions[i]) as f64;
        let down = (heights[i] - heights[i - 1]) / left;
        let up = (heights[i + 1] - heights[i]) / right;
        let candidate =
            heights[i] + step * ((left + step) * up + (right - step) * down) / (left + right);
        if heights[i - 1] < candidate && candidate < heights[i + 1] {
            candidate
        } else if step > 0.0 {
            heights[i] + up
        } else {
            heights[i] - down
        }
    }
}

pub(crate) struct Statistics {
    counts: Counts,
    min: Duration,
    max: Duration,
    mean_ns: i128,
    mean_remainder: i128,
    previous_rtt: Option<Duration>,
    jitter_p95: Option<JitterP95>,
}

impl Statistics {
    pub(crate) fn new(jitter_enabled: bool) -> Self {
        Self {
            counts: Counts::default(),
            min: Duration::MAX,
            max: Duration::ZERO,
            mean_ns: 0,
            mean_remainder: 0,
            previous_rtt: None,
            jitter_p95: jitter_enabled.then(|| JitterP95::Exact(Vec::new())),
        }
    }
    pub(crate) fn observe(&mut self, outcome: &Outcome) -> Option<Duration> {
        self.counts.attempted += 1;
        let rtt = match outcome {
            Outcome::Open { rtt } => {
                self.counts.open += 1;
                *rtt
            }
            Outcome::Failed(_) => {
                self.counts.failed += 1;
                return None;
            }
            Outcome::TimedOut => {
                self.counts.timed_out += 1;
                return None;
            }
            Outcome::Cancelled => {
                self.counts.cancelled += 1;
                return None;
            }
        };
        self.min = self.min.min(rtt);
        self.max = self.max.max(rtt);
        // Carry the remainder: an exact integer mean without an unbounded sum.
        let count = i128::from(self.counts.open);
        let adjustment = rtt.as_nanos() as i128 - self.mean_ns + self.mean_remainder;
        self.mean_ns += adjustment.div_euclid(count);
        self.mean_remainder = adjustment.rem_euclid(count);
        let p95 = self.jitter_p95.as_mut()?;
        let jitter = self.previous_rtt.replace(rtt)?.abs_diff(rtt);
        p95.observe(jitter);
        Some(jitter)
    }
    pub(crate) fn counts(&self) -> Counts {
        self.counts
    }
    pub(crate) fn latency(&self) -> Option<LatencyStats> {
        (self.counts.open != 0).then(|| LatencyStats {
            min: self.min,
            average: Duration::from_nanos_u128(self.mean_ns as u128),
            max: self.max,
        })
    }
    pub(crate) fn jitter_samples(&self) -> u64 {
        self.jitter_p95.as_ref().map_or(0, JitterP95::len)
    }
    pub(crate) fn jitter_p95(&self) -> Option<Duration> {
        self.jitter_p95.as_ref()?.estimate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Failure;
    use std::io;

    fn open(rtt: Duration) -> Outcome {
        Outcome::Open { rtt }
    }

    #[test]
    fn no_completed_connections_have_no_latency_or_failure_rate() {
        let mut stats = Statistics::new(true);
        assert!(stats.latency().is_none());
        assert!(stats.jitter_p95().is_none());
        stats.observe(&Outcome::Cancelled);
        assert_eq!(stats.counts().failure_ratio(), None);
        assert!(stats.latency().is_none());
    }

    #[test]
    fn failures_are_excluded_and_zero_rtt_is_a_valid_sample() {
        let mut stats = Statistics::new(true);
        stats.observe(&open(Duration::ZERO));
        stats.observe(&Outcome::TimedOut);
        stats.observe(&Outcome::Failed(Failure::from_io(
            io::ErrorKind::ConnectionRefused.into(),
        )));
        assert_eq!(
            stats.observe(&open(Duration::from_millis(40))),
            Some(Duration::from_millis(40))
        );
        let latency = stats.latency().unwrap();
        assert_eq!(latency.min(), Duration::ZERO);
        assert_eq!(latency.average(), Duration::from_millis(20));
        assert_eq!(latency.max(), Duration::from_millis(40));
        assert_eq!(stats.counts().failure_ratio(), Some(0.5));
    }

    #[test]
    fn integer_mean_does_not_accumulate_rounding_error() {
        let mut stats = Statistics::new(false);
        stats.observe(&open(Duration::ZERO));
        for _ in 0..1000 {
            stats.observe(&open(Duration::from_nanos(10)));
        }
        assert_eq!(stats.latency().unwrap().average(), Duration::from_nanos(9));
        for _ in 0..1000 {
            stats.observe(&open(Duration::ZERO));
        }
        assert_eq!(stats.latency().unwrap().average(), Duration::from_nanos(4));
    }

    #[test]
    fn latency_and_jitter_preserve_large_durations() {
        let mut stats = Statistics::new(true);
        let large = Duration::from_nanos((1_u64 << 53) + 1);
        stats.observe(&open(Duration::ZERO));
        stats.observe(&open(large));
        assert_eq!(stats.jitter_p95(), Some(large));
        stats.observe(&open(Duration::ZERO));
        stats.observe(&open(large + Duration::from_nanos(10)));
        assert_eq!(stats.jitter_p95(), Some(large + Duration::from_nanos(9)));
    }

    #[test]
    fn maximum_duration_survives_the_switch_to_streaming_p95() {
        let mut stats = Statistics::new(true);
        for _ in 0..64 {
            stats.observe(&open(Duration::ZERO));
            stats.observe(&open(Duration::MAX));
        }
        assert_eq!(stats.jitter_samples(), 127);
        assert_eq!(stats.jitter_p95(), Some(Duration::MAX));
        assert_eq!(stats.latency().unwrap().average(), Duration::MAX / 2);
    }

    #[test]
    fn jitter_can_be_disabled_without_affecting_rtt() {
        let mut stats = Statistics::new(false);
        for ms in [10, 40, 25] {
            assert_eq!(stats.observe(&open(Duration::from_millis(ms))), None);
        }
        assert_eq!(
            stats.latency().unwrap().average(),
            Duration::from_millis(25)
        );
        assert_eq!(stats.jitter_samples(), 0);
        assert_eq!(stats.jitter_p95(), None);
    }

    #[test]
    fn p95_is_exact_during_warmup_then_uses_bounded_storage() {
        let mut stats = Statistics::new(true);
        let mut rtt = 0;
        stats.observe(&open(Duration::ZERO));
        for jitter in 1..=10_000 {
            rtt += jitter;
            stats.observe(&open(Duration::from_micros(rtt)));
            if jitter == 100 {
                assert_eq!(stats.jitter_p95(), Some(Duration::from_nanos(95_050)));
            } else if jitter == 101 {
                assert_eq!(stats.jitter_p95(), Some(Duration::from_micros(96)));
            }
        }
        let p95 = stats.jitter_p95().unwrap().as_micros();
        assert!((9400..=9600).contains(&p95), "p95 = {p95}");
        assert_eq!(stats.jitter_samples(), 10_000);
    }

    #[test]
    fn quantile_handles_constant_and_nonmonotonic_samples() {
        let mut constant = JitterP95::Exact(Vec::new());
        let mut shuffled = JitterP95::Exact(Vec::new());
        for index in 0..10_000 {
            constant.observe(Duration::ZERO);
            shuffled.observe(Duration::from_micros((index * 7919) % 10_000));
        }
        assert_eq!(constant.estimate(), Some(Duration::ZERO));
        assert!(shuffled.estimate().unwrap().as_micros().abs_diff(9499) < 100);
    }
}
