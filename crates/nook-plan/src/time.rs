//! Dates for the names of snapshots, in UTC.

pub const DAY: u64 = 86_400;

/// `now` as `20261213T053015Z`.
pub fn stamp(now: u64) -> String {
    let (y, m, d) = civil(now / DAY);
    let s = now % DAY;
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

/// The Gregorian date of a day counted from 1970-01-01, by Howard Hinnant's
/// `civil_from_days`.
pub fn civil(day: u64) -> (u64, u32, u32) {
    let z = day + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_are_utc() {
        assert_eq!(stamp(1_797_139_815), "20261213T053015Z");
        assert_eq!(stamp(1_709_251_199), "20240229T235959Z");
    }
}
