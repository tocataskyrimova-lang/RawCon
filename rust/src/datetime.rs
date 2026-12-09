//! Minimal civil-datetime helpers (no chrono dependency).

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DateTime {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub min: u32,
    pub sec: u32,
}

/// Howard Hinnant's days-from-civil algorithm.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z_in: i64) -> (i64, u32, u32) {
    let z = z_in + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

impl DateTime {
    pub fn to_epoch_seconds(&self) -> i64 {
        days_from_civil(self.year, self.month, self.day) * 86400
            + self.hour as i64 * 3600
            + self.min as i64 * 60
            + self.sec as i64
    }

    pub fn format(&self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.min, self.sec
        )
    }
}

/// Parse "YYYY-MM-DD HH:MM:SS" (also accepts 'T' separator and EXIF
/// "YYYY:MM:DD HH:MM:SS" after date-separator normalization).
pub fn parse_dt(s: &str) -> Option<DateTime> {
    let s = s.trim().trim_matches('\0');
    if s.len() < 19 {
        return None;
    }
    let b = s.as_bytes();
    let num = |a: usize, b2: usize| -> Option<i64> { s.get(a..b2)?.parse().ok() };
    let _ = b;
    Some(DateTime {
        year: num(0, 4)?,
        month: num(5, 7)? as u32,
        day: num(8, 10)? as u32,
        hour: num(11, 13)? as u32,
        min: num(14, 16)? as u32,
        sec: num(17, 19)? as u32,
    })
}

/// Normalize an EXIF datetime ("YYYY:MM:DD HH:MM:SS") to "YYYY-MM-DD HH:MM:SS".
pub fn normalize_exif_dt(s: &str) -> Option<String> {
    let t = s.trim().trim_matches('\0');
    if t.len() < 19 {
        return None;
    }
    let date = t[..10].replace(':', "-").replace('/', "-");
    let merged = format!("{} {}", date, &t[11..19]);
    parse_dt(&merged).map(|d| d.format())
}

pub fn from_unix_seconds(secs: i64) -> DateTime {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    DateTime {
        year: y,
        month: m,
        day: d,
        hour: (rem / 3600) as u32,
        min: ((rem % 3600) / 60) as u32,
        sec: (rem % 60) as u32,
    }
}

pub fn diff_minutes(a: &str, b: &str) -> Option<f64> {
    let (x, y) = (parse_dt(a)?, parse_dt(b)?);
    Some((x.to_epoch_seconds() - y.to_epoch_seconds()).abs() as f64 / 60.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_diff() {
        let d = parse_dt("2026-01-15 10:00:00").unwrap();
        assert_eq!(d.format(), "2026-01-15 10:00:00");
        assert_eq!(
            normalize_exif_dt("2026:01:15 10:30:00").unwrap(),
            "2026-01-15 10:30:00"
        );
        assert_eq!(
            diff_minutes("2026-01-15 11:30:00", "2026-01-15 10:00:00"),
            Some(90.0)
        );
        assert_eq!(from_unix_seconds(0).format(), "1970-01-01 00:00:00");
    }
}
