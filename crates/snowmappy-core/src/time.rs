//! Proleptic-Gregorian calendar helpers, so the core needs no date crate.

pub const DAY: i64 = 86_400;

/// Terra's last day, 1 December 2026, in days since 1970-01-01. NASA ended its data collection
/// then: the days after it have images of Aqua alone.
pub const TERRA_LAST: i64 = days_from_civil(2026, 12, 1);

/// Days since 1970-01-01 of a civil date.
pub const fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// Civil date (year, month, day) of a day number since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64, m, doy - (153 * mp + 2) / 5 + 1)
}

/// `YYYY-MM-DD` of epoch seconds.
pub fn iso_date(secs: i64) -> String {
    let (y, m, d) = civil_from_days(secs.div_euclid(DAY));
    format!("{y:04}-{m:02}-{d:02}")
}

/// `YYYY-MM-DDTHH:MM:SSZ` of epoch seconds.
pub fn iso_datetime(secs: i64) -> String {
    let s = secs.rem_euclid(DAY);
    format!("{}T{:02}:{:02}:{:02}Z", iso_date(secs), s / 3600, s / 60 % 60, s % 60)
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// CF `<unit> since <date>[ T]<time>` -> (seconds per unit, epoch seconds of the base).
pub fn parse_cf_units(units: &str) -> Result<(i64, i64), String> {
    let bad = || format!("cannot decode time units {units:?}");
    let (unit, base) = units.trim().split_once(" since ").ok_or_else(bad)?;
    let unit = match unit.trim() {
        "days" | "day" => DAY,
        "hours" | "hour" => 3600,
        "minutes" | "minute" => 60,
        "seconds" | "second" => 1,
        _ => return Err(bad()),
    };
    let nums: Vec<i64> = base
        .trim()
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .take(6)
        .map(|p| p.parse().map_err(|_| bad()))
        .collect::<Result<_, _>>()?;
    let get = |i: usize| nums.get(i).copied().unwrap_or(0);
    if nums.len() < 3 {
        return Err(bad());
    }
    Ok((unit, days_from_civil(get(0), get(1), get(2)) * DAY + get(3) * 3600 + get(4) * 60 + get(5)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_round_trip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2020, 1, 4), 18_265);
        for z in [-800_000, -1, 0, 59, 60, 18_321, 20_000, 800_000] {
            let (y, m, d) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, d), z);
        }
        assert_eq!(iso_datetime(18_321 * DAY + 3_723), "2020-02-29T01:02:03Z");
        assert_eq!(parse_cf_units("days since 2020-01-01 00:00:00"), Ok((DAY, 18_262 * DAY)));
        assert_eq!(parse_cf_units("hours since 1970-01-02T03:00:00"), Ok((3600, DAY + 3 * 3600)));
    }
}
