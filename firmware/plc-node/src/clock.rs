//! Local time of day and weekday for the program, from the clock SNTP sets.

use std::time::{SystemTime, UNIX_EPOCH};

use enbygg_rules::WallClock;

/// Before this (2025-01-01) the clock has not been set yet.
const SET_AFTER: i64 = 1_735_689_600;

/// The local wall clock, or `None` until SNTP has set the time.
pub fn wall(utc_offset_min: i64, eu_dst: bool) -> Option<WallClock> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let utc = now.as_secs() as i64;
    if utc < SET_AFTER {
        return None;
    }
    let dst = if eu_dst && eu_summer_time(utc) {
        3600
    } else {
        0
    };
    let local = utc + utc_offset_min * 60 + dst;
    let day = local.div_euclid(86_400);
    let tod = local.rem_euclid(86_400) * 1_000_000 + i64::from(now.subsec_micros());
    // 1970-01-01 was a Thursday (ISO 4).
    let weekday = ((day + 3).rem_euclid(7) + 1) as u8;
    Some(WallClock { tod, weekday })
}

/// EU summer time: from 01:00 UTC on the last Sunday of March to 01:00 UTC on the last Sunday
/// of October.
fn eu_summer_time(utc: i64) -> bool {
    let (year, _, _) = civil(utc.div_euclid(86_400));
    let start = last_sunday(year, 3) * 86_400 + 3_600;
    let end = last_sunday(year, 10) * 86_400 + 3_600;
    utc >= start && utc < end
}

/// Days since 1970 of the last Sunday of a month.
fn last_sunday(year: i64, month: i64) -> i64 {
    let last = days(year, month + 1, 1) - 1;
    let weekday = (last + 3).rem_euclid(7) + 1; // ISO: 7 = Sunday
    last - weekday % 7
}

/// Days since 1970 of a date (Howard Hinnant's algorithm).
fn days(year: i64, month: i64, day: i64) -> i64 {
    let (y, m) = if month > 12 {
        (year + 1, month - 12)
    } else {
        (year, month)
    };
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of a day since 1970.
fn civil(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Checked at start, since the firmware has no test runner: a wrong calendar would make every
/// `NOW_TOD()` rule fire at the wrong hour for half the year.
pub fn self_check() -> bool {
    // 2026: summer time from 29 March to 25 October.
    days(2026, 3, 29) == 20_541
        && last_sunday(2026, 3) == days(2026, 3, 29)
        && last_sunday(2026, 10) == days(2026, 10, 25)
        && civil(days(2024, 2, 29)) == (2024, 2, 29)
        && eu_summer_time(days(2026, 7, 1) * 86_400)
        && !eu_summer_time(days(2026, 12, 23) * 86_400)
}
