//! Versioned wire records. Domain types never serialize themselves.
use crate::{Event, Outcome};
use jiff::{civil::DateTime, tz::Offset};
use serde::Serialize;
use std::{
    net::{IpAddr, SocketAddr},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;

pub const SCHEMA: &str = "tcping.v3";

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ReportError {
    #[error("timestamp is outside the supported RFC 3339 range")]
    TimestampRange,
}

#[derive(Clone, Debug, Serialize)]
pub struct Timestamp {
    pub unix_ms: i128,
    pub utc: String,
}
impl Timestamp {
    pub fn from_system_time(value: SystemTime) -> Result<Self, ReportError> {
        let (unix_ms, utc) = Self::parts(value)?;
        Ok(Self {
            unix_ms,
            utc: format!("{utc}Z"),
        })
    }

    /// Format UTC with exactly three fractional digits, truncating submilliseconds.
    pub fn from_system_time_millis(value: SystemTime) -> Result<Self, ReportError> {
        let (unix_ms, utc) = Self::parts(value)?;
        Ok(Self {
            unix_ms,
            utc: format!("{utc:.3}Z"),
        })
    }

    fn parts(value: SystemTime) -> Result<(i128, DateTime), ReportError> {
        let nanos = match value.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos() as i128,
            Err(error) => -(error.duration().as_nanos() as i128),
        };

        // Jiff reserves Offset::MAX at the upper bound. Shift both ways to include all of year 9999.
        const SHIFT: i128 = Offset::MAX.seconds() as i128 * 1_000_000_000;
        let shifted = jiff::Timestamp::from_nanosecond(nanos - SHIFT)
            .map_err(|_| ReportError::TimestampRange)?;
        let utc = Offset::MAX.to_datetime(shifted);
        if utc.year() < 0 {
            return Err(ReportError::TimestampRange);
        }
        Ok((nanos.div_euclid(1_000_000), utc))
    }
}

#[derive(Debug, Serialize)]
pub struct Record {
    pub schema: &'static str,
    pub mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<Timestamp>,
    #[serde(flatten)]
    pub data: RecordData,
}

#[derive(Debug, Serialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub enum RecordData {
    Resolved(ResolvedRecord),
    Probe(ProbeRecord),
    Summary(SummaryRecord),
}

#[derive(Debug, Serialize)]
pub struct ResolvedRecord {
    pub target: String,
    pub address: SocketAddr,
    pub candidates: Vec<SocketAddr>,
    pub source: &'static str,
    pub dns_server: Option<IpAddr>,
    pub elapsed_ms: f64,
}
#[derive(Debug, Serialize)]
pub struct FailureRecord {
    pub kind: &'static str,
    pub os_code: Option<i32>,
    pub message: String,
}
#[derive(Debug, Serialize)]
pub struct ProbeRecord {
    pub sequence: u64,
    pub address: SocketAddr,
    pub status: &'static str,
    pub elapsed_ms: f64,
    pub timeout_ms: f64,
    pub rtt_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub failure: Option<FailureRecord>,
}
#[derive(Debug, Serialize)]
pub struct CountsRecord {
    pub attempted: u64,
    pub open: u64,
    pub failed: u64,
    pub timed_out: u64,
    pub cancelled: u64,
}
#[derive(Debug, Serialize)]
pub struct LatencyRecord {
    pub min_ms: f64,
    pub average_ms: f64,
    pub max_ms: f64,
}
#[derive(Debug, Serialize)]
pub struct SummaryRecord {
    pub target: String,
    pub address: Option<SocketAddr>,
    pub stop_reason: &'static str,
    pub elapsed_ms: f64,
    pub resolution_ms: Option<f64>,
    pub counts: CountsRecord,
    pub failure_rate_pct: Option<f64>,
    pub rtt: Option<LatencyRecord>,
    pub jitter_samples: u64,
    pub jitter_p95_ms: Option<f64>,
}

pub fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

impl Record {
    pub fn from_event(event: Event<'_>, timestamps: bool) -> Result<Self, ReportError> {
        let (mode, at, data) = match event {
            Event::Resolved(value) => (
                value.mode(),
                value.started_at(),
                RecordData::Resolved(ResolvedRecord {
                    target: value.target().to_string(),
                    address: value.selected(),
                    candidates: value.candidates().to_vec(),
                    source: value.source().code(),
                    dns_server: value.source().dns_server(),
                    elapsed_ms: milliseconds(value.elapsed()),
                }),
            ),
            Event::Probe(value) => (
                value.mode(),
                value.started_at(),
                RecordData::Probe(ProbeRecord {
                    sequence: value.sequence(),
                    address: value.address(),
                    status: value.outcome().code(),
                    elapsed_ms: milliseconds(value.elapsed()),
                    timeout_ms: milliseconds(value.timeout()),
                    rtt_ms: value.rtt().map(milliseconds),
                    jitter_ms: value.jitter().map(milliseconds),
                    failure: match value.outcome() {
                        Outcome::Failed(failure) => Some(FailureRecord {
                            kind: failure.kind().code(),
                            os_code: failure.os_code(),
                            message: failure.message().to_owned(),
                        }),
                        _ => None,
                    },
                }),
            ),
            Event::Summary(value) => {
                let counts = value.counts();
                (
                    value.mode(),
                    value.finished_at(),
                    RecordData::Summary(SummaryRecord {
                        target: value.target().to_string(),
                        address: value.address(),
                        stop_reason: value.reason().code(),
                        elapsed_ms: milliseconds(value.elapsed()),
                        resolution_ms: value.resolution_elapsed().map(milliseconds),
                        counts: CountsRecord {
                            attempted: counts.attempted(),
                            open: counts.open(),
                            failed: counts.failed(),
                            timed_out: counts.timed_out(),
                            cancelled: counts.cancelled(),
                        },
                        failure_rate_pct: counts.failure_ratio().map(|ratio| ratio * 100.0),
                        rtt: value.latency().map(|latency| LatencyRecord {
                            min_ms: milliseconds(latency.min()),
                            average_ms: milliseconds(latency.average()),
                            max_ms: milliseconds(latency.max()),
                        }),
                        jitter_samples: value.jitter_samples(),
                        jitter_p95_ms: value.jitter_p95().map(milliseconds),
                    }),
                )
            }
        };
        Ok(Self {
            schema: SCHEMA,
            mode: mode.code(),
            timestamp: timestamps
                .then(|| Timestamp::from_system_time(at))
                .transpose()?,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_preserve_utc_precision_and_floor_unix_milliseconds() {
        for (at, unix_ms, utc) in [
            (UNIX_EPOCH, 0, "1970-01-01T00:00:00Z"),
            (
                UNIX_EPOCH - Duration::from_nanos(100),
                -1,
                "1969-12-31T23:59:59.9999999Z",
            ),
            (
                UNIX_EPOCH + Duration::from_nanos(123_456_700),
                123,
                "1970-01-01T00:00:00.1234567Z",
            ),
        ] {
            let timestamp = Timestamp::from_system_time(at).unwrap();
            assert_eq!(timestamp.unix_ms, unix_ms);
            assert_eq!(timestamp.utc, utc);
        }
    }

    #[test]
    fn timestamps_require_four_digit_rfc3339_years() {
        if let Some(first) = UNIX_EPOCH.checked_sub(Duration::from_secs(62_167_219_200)) {
            assert_eq!(
                Timestamp::from_system_time(first).unwrap().utc,
                "0000-01-01T00:00:00Z"
            );
            assert!(matches!(
                Timestamp::from_system_time(first - Duration::from_secs(1)),
                Err(ReportError::TimestampRange)
            ));
        }
        if let Some(end) = UNIX_EPOCH.checked_add(Duration::from_secs(253_402_300_800)) {
            assert_eq!(
                Timestamp::from_system_time(end - Duration::from_secs(1))
                    .unwrap()
                    .utc,
                "9999-12-31T23:59:59Z"
            );
            assert!(matches!(
                Timestamp::from_system_time(end),
                Err(ReportError::TimestampRange)
            ));
        }
        if let Some(large) = UNIX_EPOCH.checked_add(Duration::from_millis(i64::MAX as u64)) {
            assert!(Timestamp::from_system_time(large).is_err());
        }
    }
}
