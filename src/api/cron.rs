//! Schedules of CronJobs.

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
/// Schedules without a match in this time never match.
const MAX_YEARS: i16 = 5;

/// A parsed schedule. Each set has one bit per permitted value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Schedule {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// If both days and weekdays are restricted, one of them has to match, otherwise both.
    either_day: bool,
}

impl Schedule {
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let text = match text.trim() {
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@monthly" => "0 0 1 * *",
            "@weekly" => "0 0 * * 0",
            "@daily" | "@midnight" => "0 0 * * *",
            "@hourly" => "0 * * * *",
            text if text.starts_with('@') => return Err(format!("unknown descriptor {text:?}")),
            text => text,
        };
        let fields: Vec<_> = text.split_whitespace().collect();
        let [minutes, hours, days, months, weekdays] = fields.as_slice() else {
            return Err(format!("expected 5 fields, found {}", fields.len()));
        };
        let (minutes, _) = parse_field(minutes, 0, 59, &[])?;
        let (hours, _) = parse_field(hours, 0, 23, &[])?;
        let (days, any_day) = parse_field(days, 1, 31, &[])?;
        let (months, _) = parse_field(months, 1, 12, &MONTHS)?;
        let (weekdays, any_weekday) = parse_field(weekdays, 0, 6, &WEEKDAYS)?;
        Ok(Self {
            minutes,
            hours,
            days,
            months,
            weekdays,
            either_day: !any_day && !any_weekday,
        })
    }

    /// The first matching time after `after`, in Unix seconds.
    ///
    /// Local times that a clock change skips do not match. Those that it repeats match twice.
    pub(crate) fn next(&self, after: i64, zone: &TimeZone) -> Option<i64> {
        let mut time = after.div_euclid(60) * 60 + 60;
        let mut last_year = None;
        loop {
            let local = zone.to_datetime(Timestamp::from_second(time).ok()?);
            if local.year() > *last_year.get_or_insert(local.year() + MAX_YEARS) {
                return None;
            }
            if !has(self.months, local.month()) {
                time = start_of(local.date().last_of_month().tomorrow().ok()?, zone)?;
            } else if !self.matches_day(local.date()) {
                time = start_of(local.date().tomorrow().ok()?, zone)?;
            } else if !has(self.hours, local.hour()) {
                time += (60 - i64::from(local.minute())) * 60;
            } else if !has(self.minutes, local.minute()) {
                time += 60;
            } else {
                return Some(time);
            }
        }
    }

    /// The last matching time after `after` that is not later than `until`.
    pub(crate) fn latest(&self, after: i64, until: i64, zone: &TimeZone) -> Option<i64> {
        // Look at a short time first, because the schedule can match very often.
        let mut span = 60;
        loop {
            let start = after.max(until.saturating_sub(span));
            let next = |time| self.next(time, zone).filter(|time| *time <= until);
            if let Some(first) = next(start) {
                return std::iter::successors(Some(first), |time| next(*time)).last();
            }
            if start == after {
                return None;
            }
            span *= 2;
        }
    }

    fn matches_day(&self, date: Date) -> bool {
        let day = has(self.days, date.day());
        let weekday = has(self.weekdays, date.weekday().to_sunday_zero_offset());
        if self.either_day {
            day || weekday
        } else {
            day && weekday
        }
    }
}

fn has(set: u64, value: i8) -> bool {
    set >> value & 1 == 1
}

fn start_of(date: Date, zone: &TimeZone) -> Option<i64> {
    let midnight = date.at(0, 0, 0, 0);
    Some(zone.to_timestamp(midnight).ok()?.as_second())
}

/// Parse one field to a set. Also returns whether the field permits everything.
fn parse_field(text: &str, min: u32, max: u32, names: &[&str]) -> Result<(u64, bool), String> {
    let number = |text: &str| {
        let name = names
            .iter()
            .position(|name| text.eq_ignore_ascii_case(name));
        let name = name.and_then(|index| u32::try_from(index).ok());
        let digits = || {
            let is_number = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
            text.parse().ok().filter(|_| is_number)
        };
        name.map(|index| index + min)
            .or_else(digits)
            .filter(|number| (min..=max).contains(number))
            .ok_or_else(|| format!("{text:?} is not a value from {min} to {max}"))
    };
    let mut set = 0;
    let mut any = false;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, Some(step)),
            None => (part, None),
        };
        let is_any = range == "*" || range == "?";
        let (first, last) = match range.split_once('-') {
            _ if is_any => (min, max),
            Some((first, last)) => (number(first)?, number(last)?),
            None if step.is_some() => (number(range)?, max),
            None => (number(range)?, number(range)?),
        };
        if first > last {
            return Err(format!("the start of the range {range:?} is after its end"));
        }
        let step = match step {
            Some(step) => step
                .parse::<usize>()
                .ok()
                .filter(|step| *step > 0)
                .ok_or_else(|| format!("{step:?} is not a valid step"))?,
            None => 1,
        };
        any |= is_any && step == 1;
        for value in (first..=last).step_by(step) {
            set |= 1 << value;
        }
    }
    Ok((set, any))
}

/// Find a time zone by its name. Without a name, this is the time zone of the system.
pub(crate) fn time_zone(name: Option<&str>) -> Result<TimeZone, String> {
    match name {
        None => Ok(TimeZone::system()),
        // This name would mean something else on every computer.
        Some(name) if name.is_empty() || name.eq_ignore_ascii_case("local") => {
            Err("must be the name of a time zone, such as Europe/Berlin".to_owned())
        }
        Some(name) => TimeZone::get(name).map_err(|error| error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::{Schedule, time_zone};

    fn seconds(time: &str) -> i64 {
        time.parse::<Timestamp>().expect("timestamp").as_second()
    }

    fn next(schedule: &str, zone: &str, after: &str) -> Option<String> {
        let schedule = Schedule::parse(schedule).expect("schedule");
        let zone = time_zone(Some(zone)).expect("time zone");
        let time = schedule.next(seconds(after), &zone)?;
        Some(Timestamp::from_second(time).expect("time").to_string())
    }

    #[test]
    fn the_next_time_follows_all_fields() {
        // This is a Tuesday.
        let after = "2026-12-29T10:07:30Z";
        for (schedule, expected) in [
            ("* * * * *", "2026-12-29T10:08:00Z"),
            ("*/15 * * * *", "2026-12-29T10:15:00Z"),
            ("5/20 * * * *", "2026-12-29T10:25:00Z"),
            ("7 10 * * *", "2026-12-30T10:07:00Z"),
            ("0 8-9,20 * * *", "2026-12-29T20:00:00Z"),
            ("30 2 * * mon-FRI", "2026-12-30T02:30:00Z"),
            ("0 0 29 2 ?", "2028-02-29T00:00:00Z"),
            // One of the two day fields is enough.
            ("0 0 15 * fri", "2027-01-01T00:00:00Z"),
            ("0 0 */2 * fri", "2026-12-31T00:00:00Z"),
            ("@monthly", "2027-01-01T00:00:00Z"),
            ("@hourly", "2026-12-29T11:00:00Z"),
        ] {
            let actual = next(schedule, "UTC", after);
            assert_eq!(actual.as_deref(), Some(expected), "{schedule}");
        }
        assert_eq!(next("0 0 30 2 *", "UTC", after), None);
    }

    #[test]
    fn time_zones_change_their_clocks() {
        let zone = "Europe/Berlin";
        for (schedule, after, expected) in [
            ("0 9 * * *", "2026-03-28T12:00:00Z", "2026-03-29T07:00:00Z"),
            // 02:30 does not exist on 29 March.
            ("30 2 * * *", "2026-03-28T12:00:00Z", "2026-03-30T00:30:00Z"),
            // 02:30 happens twice on 25 October.
            ("30 2 * * *", "2026-10-24T12:00:00Z", "2026-10-25T00:30:00Z"),
            ("30 2 * * *", "2026-10-25T00:30:00Z", "2026-10-25T01:30:00Z"),
        ] {
            let actual = next(schedule, zone, after);
            assert_eq!(actual.as_deref(), Some(expected), "{after}");
        }
    }

    #[test]
    fn the_latest_time_is_found_after_long_breaks() {
        let zone = time_zone(Some("UTC")).expect("time zone");
        let latest = |schedule: &str, after, until| {
            let schedule = Schedule::parse(schedule).expect("schedule");
            schedule.latest(seconds(after), seconds(until), &zone)
        };
        let until = "2026-12-29T10:07:30Z";
        for (schedule, after, expected) in [
            (
                "* * * * *",
                "2006-01-01T00:00:00Z",
                Some("2026-12-29T10:07:00Z"),
            ),
            (
                "0 0 1 6 *",
                "2020-01-01T00:00:00Z",
                Some("2026-06-01T00:00:00Z"),
            ),
            (
                "7 10 * * *",
                "2026-12-29T10:06:00Z",
                Some("2026-12-29T10:07:00Z"),
            ),
            ("7 10 * * *", "2026-12-29T10:07:00Z", None),
            ("0 0 30 2 *", "2020-01-01T00:00:00Z", None),
        ] {
            assert_eq!(
                latest(schedule, after, until),
                expected.map(seconds),
                "{schedule}"
            );
        }
    }

    #[test]
    fn invalid_schedules_are_refused() {
        for schedule in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 7",
            "5-1 * * * *",
            "*/0 * * * *",
            "+5 * * * *",
            "a * * * *",
            "1- * * * *",
            "1,,2 * * * *",
            "@every 1h",
            "@reboot",
        ] {
            assert!(Schedule::parse(schedule).is_err(), "{schedule}");
        }
        for zone in ["", "Local", "Mars/Olympus"] {
            assert!(time_zone(Some(zone)).is_err(), "{zone}");
        }
    }
}
