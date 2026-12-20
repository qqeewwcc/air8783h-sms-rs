//! UTC/RFC3339 helpers and explicit local-time conversion.
//!
//! `sms-core` deliberately does not depend on the host timezone APIs. Storage
//! and runtime inject a [`LocalTimezone`] implementation, while tests use
//! [`FixedOffsetTimezone`] so legacy migration/export results are deterministic.

use chrono::{DateTime, FixedOffset, NaiveDateTime, Utc};

use crate::error::CoreError;

/// Legacy CSV/TXT timestamp layout, interpreted in the injected local timezone.
pub const LEGACY_TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

/// Conversion between UTC instants and local wall-clock values.
pub trait LocalTimezone: Send + Sync {
    fn to_local_naive(&self, utc: DateTime<Utc>) -> Option<NaiveDateTime>;
    fn to_utc(&self, local: NaiveDateTime) -> Option<DateTime<Utc>>;
}

/// Fixed-offset timezone useful for tests and deterministic exports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixedOffsetTimezone {
    offset_seconds: i32,
}

impl FixedOffsetTimezone {
    /// `offset_seconds` is east-positive, in `(-86400, 86400)`.
    #[must_use]
    pub fn new(offset_seconds: i32) -> Option<Self> {
        if (-86_400 < offset_seconds) && (offset_seconds < 86_400) {
            Some(Self { offset_seconds })
        } else {
            None
        }
    }

    #[must_use]
    pub const fn utc() -> Self {
        Self { offset_seconds: 0 }
    }

    #[must_use]
    pub const fn offset_seconds(self) -> i32 {
        self.offset_seconds
    }
}

impl LocalTimezone for FixedOffsetTimezone {
    fn to_local_naive(&self, utc: DateTime<Utc>) -> Option<NaiveDateTime> {
        let offset = FixedOffset::east_opt(self.offset_seconds)?;
        Some(utc.with_timezone(&offset).naive_local())
    }

    fn to_utc(&self, local: NaiveDateTime) -> Option<DateTime<Utc>> {
        let offset = FixedOffset::east_opt(self.offset_seconds)?;
        local
            .and_local_timezone(offset)
            .single()
            .map(|localized| localized.with_timezone(&Utc))
    }
}

/// Convert UTC epoch milliseconds to a UTC `DateTime`.
pub fn utc_from_ms(ms: i64) -> Result<DateTime<Utc>, CoreError> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .ok_or_else(|| CoreError::InvalidInput(format!("UTC timestamp out of range: {ms}")))
}

/// Convert a UTC `DateTime` to epoch milliseconds.
#[must_use]
pub fn utc_to_ms(utc: DateTime<Utc>) -> i64 {
    utc.timestamp_millis()
}

/// Parse the legacy local-wall-clock format in the supplied timezone.
#[must_use]
pub fn parse_local_timestamp(text: &str, timezone: &dyn LocalTimezone) -> Option<i64> {
    let naive = NaiveDateTime::parse_from_str(text, LEGACY_TIME_FORMAT).ok()?;
    timezone.to_utc(naive).map(|utc| utc.timestamp_millis())
}

/// Format a UTC instant as legacy local-wall-clock `yyyy-MM-dd HH:mm:ss`.
#[must_use]
pub fn format_local_timestamp(utc_ms: i64, timezone: &dyn LocalTimezone) -> Option<String> {
    let utc = DateTime::<Utc>::from_timestamp_millis(utc_ms)?;
    let local = timezone.to_local_naive(utc)?;
    Some(local.format(LEGACY_TIME_FORMAT).to_string())
}

/// Format an already-local `NaiveDateTime` in the legacy layout.
#[must_use]
pub fn format_naive_timestamp(local: NaiveDateTime) -> String {
    local.format(LEGACY_TIME_FORMAT).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn naive(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d)
            .expect("valid date")
            .and_hms_opt(h, mi, s)
            .expect("valid time")
    }

    fn utc_ms_of(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
        naive(y, mo, d, h, mi, s).and_utc().timestamp_millis()
    }

    #[test]
    fn fixed_offset_bounds_and_accessors() {
        let utc = FixedOffsetTimezone::utc();
        assert_eq!(utc.offset_seconds(), 0);
        assert_eq!(FixedOffsetTimezone::new(0), Some(utc));

        for valid in [-86_399, -12_600, -1, 0, 1, 19_800, 28_800, 86_399] {
            let tz = FixedOffsetTimezone::new(valid).expect("offset in (-86400, 86400)");
            assert_eq!(tz.offset_seconds(), valid);
        }
        for invalid in [i32::MIN, -86_401, -86_400, 86_400, 86_401, i32::MAX] {
            assert_eq!(FixedOffsetTimezone::new(invalid), None);
        }
    }

    #[test]
    fn legacy_format_parse_roundtrip_and_boundaries() {
        assert_eq!(LEGACY_TIME_FORMAT, "%Y-%m-%d %H:%M:%S");
        let leap = utc_ms_of(2024, 2, 29, 23, 45, 10);
        let year_end = utc_ms_of(2024, 12, 31, 20, 30, 5);
        let cases = [
            (0, 0, "1970-01-01 00:00:00"),
            (0, 28_800, "1970-01-01 08:00:00"),
            (0, 19_800, "1970-01-01 05:30:00"),
            (0, -12_600, "1969-12-31 20:30:00"),
            (0, 86_399, "1970-01-01 23:59:59"),
            (0, -86_399, "1969-12-31 00:00:01"),
            (-3_600_000, 28_800, "1970-01-01 07:00:00"),
            (-3_600_000, -12_600, "1969-12-31 19:30:00"),
            (leap, 0, "2024-02-29 23:45:10"),
            (leap, 28_800, "2024-03-01 07:45:10"),
            (leap, 19_800, "2024-03-01 05:15:10"),
            (leap, -12_600, "2024-02-29 20:15:10"),
            (year_end, 19_800, "2025-01-01 02:00:05"),
            (year_end, 28_800, "2025-01-01 04:30:05"),
            (
                utc_ms_of(2025, 1, 1, 2, 15, 0),
                -12_600,
                "2024-12-31 22:45:00",
            ),
        ];

        for (utc_ms, offset_secs, expected) in cases {
            let tz = FixedOffsetTimezone::new(offset_secs).expect("valid offset");
            assert_eq!(
                format_local_timestamp(utc_ms, &tz).as_deref(),
                Some(expected)
            );
            assert_eq!(parse_local_timestamp(expected, &tz), Some(utc_ms));
        }
    }

    #[test]
    fn format_drops_subsecond_millis_by_flooring_epoch_seconds() {
        let utc = FixedOffsetTimezone::utc();
        // Whole-second formatting drops sub-second digits, flooring negative ms toward -inf.
        let cases = [
            (1_999, "1970-01-01 00:00:01", 1_000),
            (1_704_067_200_123, "2024-01-01 00:00:00", 1_704_067_200_000),
            (-1, "1969-12-31 23:59:59", -1_000),
            (-1_234, "1969-12-31 23:59:58", -2_000),
        ];

        for (input_ms, expected_text, reparsed_ms) in cases {
            let text = format_local_timestamp(input_ms, &utc).expect("valid instant");
            assert_eq!(text, expected_text);
            assert_eq!(parse_local_timestamp(&text, &utc), Some(reparsed_ms));
        }
    }

    #[test]
    fn parse_rejects_invalid_and_overwidth_inputs() {
        let utc = FixedOffsetTimezone::utc();
        let invalid = [
            "",
            "not-a-timestamp",
            "2024-01-01T00:00:00",
            "2024/01/01 00:00:00",
            "2024-01-01 00:00",
            "2024-01-01",
            "20240-01-01 00:00:00",
            "2024-001-01 00:00:00",
            "2024-01-001 00:00:00",
            "2024-01-01 000:00:00",
            "2024-01-01 00:00:000",
            "2023-02-29 00:00:00",
            "2024-02-30 00:00:00",
            "2024-00-01 00:00:00",
            "2024-13-01 00:00:00",
            "2024-01-00 00:00:00",
            "2024-04-31 00:00:00",
            "2024-01-01 24:00:00",
            "2024-01-01 00:60:00",
            "2024-01-01 00:00:61",
            "2024-01-01 00:00:00Z",
            "2024-01-01 00:00:00.123",
            "2024-01-01 00:00:00 extra",
        ];

        for text in invalid {
            assert_eq!(parse_local_timestamp(text, &utc), None, "input: {text:?}");
        }
        // chrono's numeric directives accept leading ASCII spaces; record the
        // existing parser behavior without claiming it is strict canonical input.
        assert_eq!(
            parse_local_timestamp(" 2024-01-01 00:00:00", &utc),
            Some(1_704_067_200_000)
        );
    }

    #[test]
    fn utc_ms_conversions_and_out_of_range_errors() {
        let cases = [
            (0, naive(1970, 1, 1, 0, 0, 0).and_utc(), 0),
            (1_704_067_200_123, naive(2024, 1, 1, 0, 0, 0).and_utc(), 123),
            (-1, naive(1969, 12, 31, 23, 59, 59).and_utc(), 999),
            (-1_234, naive(1969, 12, 31, 23, 59, 58).and_utc(), 766),
            (-86_400_000, naive(1969, 12, 31, 0, 0, 0).and_utc(), 0),
        ];

        for (ms, expected_sec_dt, expected_subsec_ms) in cases {
            let dt = utc_from_ms(ms).expect("valid UTC ms");
            assert_eq!(dt.timestamp(), expected_sec_dt.timestamp());
            assert_eq!(dt.timestamp_subsec_millis(), expected_subsec_ms);
            assert_eq!(utc_to_ms(dt), ms);
        }

        let utc = FixedOffsetTimezone::utc();
        for invalid in [i64::MIN, i64::MAX] {
            match utc_from_ms(invalid) {
                Err(CoreError::InvalidInput(msg)) => {
                    assert!(msg.contains(&invalid.to_string()), "unexpected msg: {msg}");
                }
                other => panic!("expected InvalidInput for {invalid}, got {other:?}"),
            }
            assert_eq!(format_local_timestamp(invalid, &utc), None);
        }
    }

    #[test]
    fn format_naive_timestamp_outputs_exact_layout() {
        assert_eq!(
            format_naive_timestamp(naive(1970, 1, 1, 0, 0, 0)),
            "1970-01-01 00:00:00"
        );
        assert_eq!(
            format_naive_timestamp(naive(2024, 1, 2, 3, 4, 5)),
            "2024-01-02 03:04:05"
        );
        let leap_ms = NaiveDate::from_ymd_opt(2024, 2, 29)
            .expect("valid leap date")
            .and_hms_milli_opt(23, 59, 59, 987)
            .expect("valid time");
        assert_eq!(format_naive_timestamp(leap_ms), "2024-02-29 23:59:59");
    }

    #[test]
    fn fixed_offset_trait_inverts_both_directions_without_dst_gaps() {
        // Includes wall-clock times that fall in DST gaps/folds in zoned timezones.
        let samples = [
            (
                -18_000,
                naive(2024, 3, 10, 2, 30, 0),
                naive(2024, 3, 10, 7, 30, 0),
            ),
            (
                -18_000,
                naive(2024, 11, 3, 1, 30, 0),
                naive(2024, 11, 3, 6, 30, 0),
            ),
            (
                19_800,
                naive(2024, 3, 1, 0, 15, 30),
                naive(2024, 2, 29, 18, 45, 30),
            ),
            (
                -12_600,
                naive(1969, 12, 31, 20, 30, 0),
                naive(1970, 1, 1, 0, 0, 0),
            ),
        ];

        for (offset_secs, local, utc_naive) in samples {
            let tz = FixedOffsetTimezone::new(offset_secs).expect("valid offset");
            let utc = utc_naive.and_utc();
            assert_eq!(tz.to_utc(local), Some(utc));
            assert_eq!(tz.to_local_naive(utc), Some(local));
            assert_eq!(tz.to_local_naive(tz.to_utc(local).unwrap()), Some(local));
            assert_eq!(tz.to_utc(tz.to_local_naive(utc).unwrap()), Some(utc));
        }
    }
}
