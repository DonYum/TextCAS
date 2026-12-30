use std::time::{Duration, SystemTime, UNIX_EPOCH};

use textcas_core::{validate_rfc3339_timestamp, CoreError};

/// Return the current UTC wall-clock time as `(unix_secs, subsec_nanos)`.
pub fn utc_now_unix_nanos() -> (i64, u32) {
    system_time_to_unix_nanos(SystemTime::now())
}

/// Convert a [`SystemTime`] into `(unix_secs, subsec_nanos)` where `subsec_nanos < 1_000_000_000`.
pub fn system_time_to_unix_nanos(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            if d.subsec_nanos() == 0 {
                (-(d.as_secs() as i64), 0)
            } else {
                (-(d.as_secs() as i64) - 1, 1_000_000_000 - d.subsec_nanos())
            }
        }
    }
}

/// Convert `(unix_secs, subsec_nanos)` back into a [`SystemTime`].
pub fn unix_nanos_to_system_time((secs, nanos): (i64, u32)) -> SystemTime {
    if secs >= 0 {
        UNIX_EPOCH + Duration::new(secs as u64, nanos)
    } else if nanos == 0 {
        UNIX_EPOCH - Duration::new(secs.unsigned_abs(), 0)
    } else {
        let abs_secs = (secs + 1).unsigned_abs();
        UNIX_EPOCH - Duration::new(abs_secs, 1_000_000_000 - nanos)
    }
}

/// Subtract a [`Duration`] from a `(unix_secs, subsec_nanos)` UTC timestamp.
pub fn sub_duration((secs, nanos): (i64, u32), d: Duration) -> (i64, u32) {
    let d_secs = d.as_secs().min(i64::MAX as u64) as i64;
    let d_nanos = d.subsec_nanos();
    if nanos >= d_nanos {
        (secs.saturating_sub(d_secs), nanos - d_nanos)
    } else {
        (
            secs.saturating_sub(d_secs).saturating_sub(1),
            1_000_000_000 + nanos - d_nanos,
        )
    }
}

/// Format the current wall-clock UTC time as RFC 3339 (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn utc_now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format_unix_secs_rfc3339(secs)
}

/// Format the current wall-clock UTC time as RFC 3339 with nanosecond precision
/// (`YYYY-MM-DDTHH:MM:SS.NNNNNNNNNZ`).
pub fn utc_now_rfc3339_nanos() -> String {
    format_unix_nanos_rfc3339(utc_now_unix_nanos())
}

/// Convert `(unix_secs, subsec_nanos)` into an RFC 3339 string with 9 fractional digits.
pub fn format_unix_nanos_rfc3339((secs, nanos): (i64, u32)) -> String {
    let (year, m, d, hour, minute, second) = civil_from_unix_secs(secs);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z",
        year, m, d, hour, minute, second, nanos
    )
}

/// Convert UNIX epoch seconds (UTC) into an RFC 3339 string (`YYYY-MM-DDTHH:MM:SSZ`).
///
/// Uses Howard Hinnant's civil-from-days algorithm without external date/time crates.
pub fn format_unix_secs_rfc3339(unix_secs: u64) -> String {
    let (year, m, d, hour, minute, second) = civil_from_unix_secs(unix_secs as i64);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, m, d, hour, minute, second
    )
}

fn civil_from_unix_secs(unix_secs: i64) -> (i64, u64, u64, u64, u64, u64) {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400) as u64;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };

    (year, m, d, hour, minute, second)
}

/// Howard Hinnant's `days_from_civil` (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64; // [0, 399]
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + (doe as i64) - 719_468
}

/// Parse an RFC 3339 timestamp string into UTC `(unix_secs, subsec_nanos)`.
pub fn parse_rfc3339_to_unix_nanos(value: &str) -> Result<(i64, u32), CoreError> {
    validate_rfc3339_timestamp(value)?;
    let bytes = value.as_bytes();

    let parse_u32 = |slice: &[u8]| -> u32 {
        let mut acc = 0u32;
        for &b in slice {
            acc = acc * 10 + (b - b'0') as u32;
        }
        acc
    };

    let year = parse_u32(&bytes[0..4]) as i64;
    let month = parse_u32(&bytes[5..7]);
    let day = parse_u32(&bytes[8..10]);
    let hour = parse_u32(&bytes[11..13]) as i64;
    let minute = parse_u32(&bytes[14..16]) as i64;
    let second = parse_u32(&bytes[17..19]).min(59) as i64;

    let mut idx = 19;
    let mut nanos = 0u32;
    if idx < bytes.len() && bytes[idx] == b'.' {
        idx += 1;
        let mut scale = 100_000_000u32;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            if scale > 0 {
                nanos += (bytes[idx] - b'0') as u32 * scale;
                scale /= 10;
            }
            idx += 1;
        }
    }

    let offset_secs: i64 = match bytes[idx] {
        b'Z' | b'z' => 0,
        b'+' => {
            let off_h = parse_u32(&bytes[idx + 1..idx + 3]) as i64;
            let off_m = parse_u32(&bytes[idx + 4..idx + 6]) as i64;
            off_h * 3_600 + off_m * 60
        }
        b'-' => {
            let off_h = parse_u32(&bytes[idx + 1..idx + 3]) as i64;
            let off_m = parse_u32(&bytes[idx + 4..idx + 6]) as i64;
            -(off_h * 3_600 + off_m * 60)
        }
        _ => return Err(CoreError::InvalidTimestamp(value.to_string())),
    };

    let days = days_from_civil(year, month, day);
    let unix_secs = days * 86_400 + hour * 3_600 + minute * 60 + second - offset_secs;
    Ok((unix_secs, nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_timestamps() {
        assert_eq!(format_unix_secs_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_unix_secs_rfc3339(1_700_000_000),
            "2023-11-14T22:13:20Z"
        );
        // Leap day 2024-02-29T12:34:56Z = 1709210096
        assert_eq!(
            format_unix_secs_rfc3339(1_709_210_096),
            "2024-02-29T12:34:56Z"
        );
    }

    #[test]
    fn parses_rfc3339_roundtrip_and_offsets() {
        assert_eq!(
            parse_rfc3339_to_unix_nanos("1970-01-01T00:00:00Z").unwrap(),
            (0, 0)
        );
        assert_eq!(
            parse_rfc3339_to_unix_nanos("2023-11-14T22:13:20Z").unwrap(),
            (1_700_000_000, 0)
        );
        assert_eq!(
            parse_rfc3339_to_unix_nanos("2024-02-29T12:34:56.123456789Z").unwrap(),
            (1_709_210_096, 123_456_789)
        );
        // Timezone offset normalization: 2026-01-01T08:00:00+08:00 == 2026-01-01T00:00:00Z
        let utc = parse_rfc3339_to_unix_nanos("2026-01-01T00:00:00Z").unwrap();
        let cst = parse_rfc3339_to_unix_nanos("2026-01-01T08:00:00+08:00").unwrap();
        let est = parse_rfc3339_to_unix_nanos("2025-12-31T19:00:00-05:00").unwrap();
        assert_eq!(utc, cst);
        assert_eq!(utc, est);
        // Fractional padding
        assert_eq!(
            parse_rfc3339_to_unix_nanos("2026-01-01T00:00:00.5Z").unwrap(),
            (utc.0, 500_000_000)
        );
    }

    #[test]
    fn sub_duration_handles_borrow() {
        assert_eq!(
            sub_duration((100, 200_000_000), Duration::from_millis(500)),
            (99, 700_000_000)
        );
        assert_eq!(
            sub_duration((100, 500_000_000), Duration::from_secs(10)),
            (90, 500_000_000)
        );
    }
}
