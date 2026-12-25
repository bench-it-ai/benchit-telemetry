//! Small time helpers that avoid pulling in a date/time crate.
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_f64() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn now() -> i64 {
    now_f64() as i64
}

/// Parse a duration such as `90`, `90s`, `15m`, `2h`, `7d` into seconds.
pub fn parse_duration(s: &str) -> Option<f64> {
    let s = s.trim();
    let (num, mul) = match s.chars().last()? {
        's' => (&s[..s.len() - 1], 1.0),
        'm' => (&s[..s.len() - 1], 60.0),
        'h' => (&s[..s.len() - 1], 3600.0),
        'd' => (&s[..s.len() - 1], 86400.0),
        'w' => (&s[..s.len() - 1], 604800.0),
        _ => (s, 1.0),
    };
    num.trim().parse::<f64>().ok().filter(|v| *v >= 0.0).map(|v| v * mul)
}

/// UTC timestamp `YYYYMMDDThhmmssZ` for export filenames.
#[cfg(unix)]
pub fn compact_utc(ts: i64) -> String {
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    let t = ts as libc::time_t;
    // SAFETY: `gmtime_r` writes a complete `tm` into `tm` or returns null.
    unsafe {
        if libc::gmtime_r(&t, tm.as_mut_ptr()).is_null() {
            return format!("{ts}");
        }
        let tm = tm.assume_init();
        format!(
            "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

/// UTC timestamp `YYYYMMDDThhmmssZ` for export filenames.
#[cfg(not(unix))]
pub fn compact_utc(ts: i64) -> String {
    compact_utc_portable(ts)
}

/// Same output without libc, from the civil-date arithmetic (used where `gmtime_r` does not exist).
#[cfg_attr(unix, allow(dead_code))]
fn compact_utc_portable(ts: i64) -> String {
    // days since 1970-01-01 to a civil date (Howard Hinnant's algorithm)
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", secs / 3600, secs % 3600 / 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90"), Some(90.0));
        assert_eq!(parse_duration("15m"), Some(900.0));
        assert_eq!(parse_duration("2h"), Some(7200.0));
        assert_eq!(parse_duration("7d"), Some(604800.0));
        assert_eq!(parse_duration("x"), None);
        assert_eq!(parse_duration("-5m"), None);
    }

    #[test]
    fn compact_utc_epoch() {
        assert_eq!(compact_utc(0), "19700101T000000Z");
        assert_eq!(compact_utc(1_000_000_000), "20010909T014640Z");
    }

    #[test]
    fn portable_compact_utc_matches() {
        for ts in [0, 59, 86_399, 951_782_400, 1_000_000_000, 1_709_251_199, 1_796_700_000, 4_102_444_800] {
            let want = match ts {
                0 => "19700101T000000Z",
                59 => "19700101T000059Z",
                86_399 => "19700101T235959Z",
                951_782_400 => "20000229T000000Z",
                1_000_000_000 => "20010909T014640Z",
                1_709_251_199 => "20240229T235959Z",
                1_796_700_000 => "20261208T032000Z",
                _ => "21000101T000000Z",
            };
            assert_eq!(compact_utc_portable(ts), want, "{ts}");
            assert_eq!(compact_utc(ts), want, "{ts}");
        }
    }
}
