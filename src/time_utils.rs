//! Local wall-clock helpers used to age log events.
//!
//! VRChat writes local wall-clock timestamps (`YYYY.MM.DD HH:MM:SS`), so
//! judging whether a log event is "older than five minutes" only works when
//! the current time is read from the same clock. On Windows the OS local
//! time is used; on Unix the system local time (`localtime_r`) is used, so a
//! Linux test that writes a local timestamp is compared against the same
//! clock.
//!
//! The seconds value is an *approximate* monotonic ordering of civil
//! timestamps (the same formula [`crate::history_store::parse_vrchat_timestamp`]
//! uses). It is only ever used for differences, never as an epoch.

/// Approximate seconds for a civil date-time, for ordering and differences.
pub fn civil_naive_secs(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
) -> i64 {
    ((((year * 366 + month * 31 + day) * 24 + hour) * 60 + minute) * 60) + second
}

/// Current local time as `(year, month, day, hour, minute, second)`.
fn local_parts() -> (i64, i64, i64, i64, i64, i64) {
    #[cfg(windows)]
    {
        let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        (
            i64::from(st.wYear),
            i64::from(st.wMonth),
            i64::from(st.wDay),
            i64::from(st.wHour),
            i64::from(st.wMinute),
            i64::from(st.wSecond),
        )
    }
    #[cfg(unix)]
    {
        unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&now, &mut tm).is_null() {
                // Local time unavailable: fall back to UTC so age checks
                // still have a sane ordering.
                let days = now.div_euclid(86400);
                let secs = now.rem_euclid(86400);
                let (y, m, d) = utc_civil_from_days(days);
                return (y, i64::from(m), i64::from(d), secs / 3600, (secs % 3600) / 60, secs % 60);
            }
            (
                i64::from(tm.tm_year) + 1900,
                i64::from(tm.tm_mon) + 1,
                i64::from(tm.tm_mday),
                i64::from(tm.tm_hour),
                i64::from(tm.tm_min),
                i64::from(tm.tm_sec),
            )
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let days = secs.div_euclid(86400);
        let rem = secs.rem_euclid(86400);
        let (y, m, d) = utc_civil_from_days(days);
        (y, i64::from(m), i64::from(d), rem / 3600, (rem % 3600) / 60, rem % 60)
    }
}

/// Days-since-epoch to `(year, month, day)` (Howard Hinnant's algorithm).
#[cfg(not(windows))]
fn utc_civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// Current local time in the same approximate-seconds scale as
/// [`civil_naive_secs`].
pub fn now_local_naive_secs() -> i64 {
    let (y, m, d, h, min, s) = local_parts();
    civil_naive_secs(y, m, d, h, min, s)
}

/// Current local time formatted as `YYYY/MM/DD HH:MM:SS`.
pub fn now_local_label() -> String {
    let (y, m, d, h, min, s) = local_parts();
    format!("{y:04}/{m:02}/{d:02} {h:02}:{min:02}:{s:02}")
}

/// Age of a log timestamp (as returned by
/// [`crate::history_store::parse_vrchat_timestamp`]) in seconds.
/// Negative values mean the timestamp is in the future.
pub fn age_secs_from_naive(timestamp_secs: i64, now_secs: i64) -> i64 {
    now_secs - timestamp_secs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_seconds_are_monotonic_with_time() {
        let a = civil_naive_secs(2026, 12, 16, 10, 0, 0);
        let b = civil_naive_secs(2026, 12, 16, 10, 0, 1);
        let c = civil_naive_secs(2026, 12, 16, 10, 1, 0);
        let d = civil_naive_secs(2026, 12, 17, 10, 0, 0);
        assert!(a < b && b < c && c < d);
        assert_eq!(b - a, 1);
        assert_eq!(c - a, 60);
    }

    #[test]
    fn local_now_matches_its_own_label() {
        // Both helpers read the same clock; parsing the label back must give
        // the same approximate seconds (no timezone/format drift).
        let label = now_local_label();
        let secs = now_local_naive_secs();
        // VRChat log lines use dots, the display label uses slashes.
        let dotted = label.replace('/', ".");
        let parsed = crate::history_store::parse_vrchat_timestamp(&dotted)
            .map(|(_, s)| s)
            .expect("label must parse as a VRChat timestamp");
        assert!((parsed - secs).abs() <= 2, "label={label} secs={secs} parsed={parsed}");
    }

    #[test]
    fn age_is_now_minus_timestamp() {
        let now = civil_naive_secs(2026, 12, 16, 12, 0, 0);
        let ts = civil_naive_secs(2026, 12, 16, 11, 55, 30);
        assert_eq!(age_secs_from_naive(ts, now), 270);
        // Future timestamps are negative (treated as recent).
        assert!(age_secs_from_naive(now + 60, now) < 0);
    }
}
