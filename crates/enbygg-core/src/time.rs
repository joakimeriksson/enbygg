//! Timestamps without a date-time dependency: microseconds since the Unix epoch, in UTC.

use std::time::{SystemTime, UNIX_EPOCH};

/// Microseconds since the Unix epoch, UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp(i64);

impl Timestamp {
    pub fn now() -> Self {
        let d = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self(i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
    }

    pub const fn from_micros(us: i64) -> Self {
        Self(us)
    }

    pub const fn as_micros(self) -> i64 {
        self.0
    }

    pub const fn as_millis(self) -> i64 {
        self.0.div_euclid(1000)
    }

    /// Seconds as a float: the compressed-state format (`lc`, `lu`).
    pub fn as_secs_f64(self) -> f64 {
        self.0 as f64 / 1e6
    }

    /// ISO 8601 like Python's `datetime.isoformat()` on an aware UTC datetime:
    /// `2026-12-17T10:00:00.123456+00:00`, with the fraction left out when it is zero.
    pub fn to_iso(self) -> String {
        let secs = self.0.div_euclid(1_000_000);
        let micros = self.0.rem_euclid(1_000_000);
        let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
        let sod = secs.rem_euclid(86_400);
        let (hh, mm, ss) = (sod / 3600, sod % 3600 / 60, sod % 60);
        if micros == 0 {
            format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}+00:00")
        } else {
            format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{micros:06}+00:00")
        }
    }
}

impl Timestamp {
    /// Parse what [`Timestamp::to_iso`] writes, and the other forms HA's `.storage` files hold:
    /// `YYYY-MM-DDTHH:MM:SS[.ffffff](+HH:MM|-HH:MM|Z)`, a space allowed instead of `T`.
    pub fn parse_iso(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() < 19 || !matches!(b[10], b'T' | b't' | b' ') {
            return None;
        }
        let num = |r: std::ops::Range<usize>| -> Option<i64> {
            let part = s.get(r)?;
            if !part.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        };
        let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
        let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
        if b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
            return None;
        }
        if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
            return None;
        }
        let mut rest = &s[19..];
        let mut micros = 0i64;
        if let Some(frac) = rest.strip_prefix('.') {
            let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None;
            }
            let mut scale = 100_000;
            for c in frac[..digits].bytes().take(6) {
                micros += i64::from(c - b'0') * scale;
                scale /= 10;
            }
            rest = &frac[digits..];
        }
        let offset = match rest {
            "" | "Z" | "z" => 0,
            _ => {
                let sign = match rest.as_bytes()[0] {
                    b'+' => 1,
                    b'-' => -1,
                    _ => return None,
                };
                let o = &rest[1..];
                let (oh, om) = match o.len() {
                    5 if o.as_bytes()[2] == b':' => (o.get(0..2)?, o.get(3..5)?),
                    4 => (o.get(0..2)?, o.get(2..4)?),
                    _ => return None,
                };
                sign * (oh.parse::<i64>().ok()? * 3600 + om.parse::<i64>().ok()? * 60)
            }
        };
        let days = days_from_civil(y, mo as u32, d as u32);
        let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset;
        Some(Self(secs * 1_000_000 + micros))
    }
}

/// (year, month, day) to days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = yoe + era * 400;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_formats_like_python() {
        assert_eq!(
            Timestamp::from_micros(0).to_iso(),
            "1970-01-01T00:00:00+00:00"
        );
        // 2026-12-17T21:00:00.5Z
        let t = Timestamp::from_micros(1_797_541_200_500_000);
        assert_eq!(t.to_iso(), "2026-12-17T21:00:00.500000+00:00");
        // Leap day.
        let t = Timestamp::from_micros(951_782_400_000_000);
        assert_eq!(t.to_iso(), "2000-02-29T00:00:00+00:00");
    }

    #[test]
    fn iso_round_trip_and_offsets() {
        for us in [
            0,
            1_797_541_200_500_000,
            951_782_400_000_000,
            1_797_541_200_000_001,
        ] {
            let t = Timestamp::from_micros(us);
            assert_eq!(Timestamp::parse_iso(&t.to_iso()), Some(t));
        }
        assert_eq!(
            Timestamp::parse_iso("2026-12-17T22:00:00.5+01:00"),
            Some(Timestamp::from_micros(1_797_541_200_500_000))
        );
        assert_eq!(
            Timestamp::parse_iso("2026-12-17 21:00:00Z"),
            Some(Timestamp::from_micros(1_797_541_200_000_000))
        );
        assert_eq!(Timestamp::parse_iso("2026-13-01T00:00:00Z"), None);
        assert_eq!(Timestamp::parse_iso("yesterday"), None);
    }

    #[test]
    fn float_seconds() {
        assert_eq!(Timestamp::from_micros(1_500_000).as_secs_f64(), 1.5);
    }
}
