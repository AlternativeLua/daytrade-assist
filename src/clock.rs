//! The local calendar day, for the daily loss caps, without a time-zone crate.

/// Days since 1970-01-01 of today's local date, and milliseconds since local midnight.
pub fn local_day() -> (i64, i64) {
    let (y, m, d, h, min, s, ms) = local_now();
    (days_from_civil(y, m, d), ((h * 60 + min) * 60 + s) * 1000 + ms)
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Local year, month, day, hour, minute, second, millisecond.
#[cfg(unix)]
fn local_now() -> (i64, i64, i64, i64, i64, i64, i64) {
    use std::time::{SystemTime, UNIX_EPOCH};
    // `struct tm` on macOS and glibc: nine ints, then the UTC offset and zone name.
    #[repr(C)]
    struct Tm {
        sec: i32,
        min: i32,
        hour: i32,
        mday: i32,
        mon: i32,
        year: i32,
        wday: i32,
        yday: i32,
        isdst: i32,
        gmtoff: i64,
        zone: *const u8,
    }
    unsafe extern "C" {
        fn localtime_r(t: *const i64, tm: *mut Tm) -> *mut Tm;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = now.as_secs() as i64;
    let mut tm = Tm { sec: 0, min: 0, hour: 0, mday: 1, mon: 0, year: 70, wday: 0, yday: 0, isdst: 0, gmtoff: 0, zone: std::ptr::null() };
    // SAFETY: both pointers are valid for the call, and `Tm` matches the C layout the function writes.
    let ok = unsafe { !localtime_r(&secs, &mut tm).is_null() };
    if !ok {
        // No local time available: fall back to UTC.
        let days = secs.div_euclid(86_400);
        let (y, m, d) = civil_from_days(days);
        let rem = secs.rem_euclid(86_400);
        return (y, m, d, rem / 3600, rem / 60 % 60, rem % 60, now.subsec_millis() as i64);
    }
    (tm.year as i64 + 1900, tm.mon as i64 + 1, tm.mday as i64, tm.hour as i64, tm.min as i64, tm.sec as i64, now.subsec_millis() as i64)
}

#[cfg(windows)]
fn local_now() -> (i64, i64, i64, i64, i64, i64, i64) {
    #[repr(C)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocalTime(t: *mut SystemTime);
    }
    let mut t = SystemTime { year: 1970, month: 1, day_of_week: 0, day: 1, hour: 0, minute: 0, second: 0, milliseconds: 0 };
    // SAFETY: the pointer is valid for the call and the struct matches SYSTEMTIME.
    unsafe { GetLocalTime(&mut t) };
    (t.year as i64, t.month as i64, t.day as i64, t.hour as i64, t.minute as i64, t.second as i64, t.milliseconds as i64)
}

#[cfg(not(any(unix, windows)))]
fn local_now() -> (i64, i64, i64, i64, i64, i64, i64) {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = now.as_secs() as i64;
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    (y, m, d, rem / 3600, rem / 60 % 60, rem % 60, now.subsec_millis() as i64)
}

#[allow(dead_code)]
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 2, 29), 11_016);
        assert_eq!(days_from_civil(2026, 10, 24), 20_750);
        for days in [0, 11_016, 20_750, -1, 60_000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
    }

    #[test]
    fn local_day_is_within_a_time_zone_of_utc() {
        let now = crate::feed::now_ms();
        let (day, into) = local_day();
        assert!((0..86_400_000).contains(&into));
        let local = day * 86_400_000 + into;
        assert!((local - now).abs() <= 15 * 3_600_000, "{local} vs {now}");
    }
}
