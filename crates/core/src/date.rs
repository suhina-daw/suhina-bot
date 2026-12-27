// Copyright (C) 2026 The Suhina contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Dates for reminders: reading the one a person types, finding the ones a pull request names,
//! and turning a day and a time in Finland into a moment. Days are counted in the proleptic
//! Gregorian calendar; the daylight saving rule is the EU's (last Sundays of March and October,
//! 01:00 UTC).

/// The time of a date given without one: 09:00.
const MORNING: Time = Time { hour: 9, minute: 0 };

const HOUR_MS: i64 = 60 * 60 * 1000;
const DAY_MS: i64 = 24 * HOUR_MS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Date {
    year: i64,
    month: i64,
    day: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Time {
    hour: i64,
    minute: i64,
}

impl std::fmt::Display for Date {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl Date {
    /// A day that exists, in a year of four digits.
    fn new(year: i64, month: i64, day: i64) -> Option<Self> {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let length = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return None,
        };
        ((1000..=9999).contains(&year) && (1..=length).contains(&day)).then_some(Self {
            year,
            month,
            day,
        })
    }

    /// `2027-01-17` or `17.1.2027`.
    fn parse(text: &str) -> Option<Self> {
        if let [year, month, day] = text.split('-').collect::<Vec<_>>().as_slice() {
            return Self::new(year_of(year)?, number(month)?, number(day)?);
        }
        if let [day, month, year] = text.split('.').collect::<Vec<_>>().as_slice() {
            return Self::new(year_of(year)?, number(month)?, number(day)?);
        }
        None
    }

    /// Days since 1970-01-01. The year is counted from March, so a leap day is its last.
    fn days(self) -> i64 {
        let year = if self.month <= 2 {
            self.year - 1
        } else {
            self.year
        };
        let month = (self.month + 9) % 12;
        let day_of_year = (153 * month + 2) / 5 + self.day - 1;
        365 * year + year / 4 - year / 100 + year / 400 + day_of_year - 719_468
    }

    /// 09:00 in Finland on this day, in milliseconds since the epoch.
    pub fn morning(self) -> u64 {
        self.at(MORNING)
    }

    fn at(self, time: Time) -> u64 {
        let local = self.days() * DAY_MS + time.hour * HOUR_MS + time.minute * 60_000;
        let summer = local - 3 * HOUR_MS;
        let utc = if is_summer(self.year, summer) {
            summer
        } else {
            local - 2 * HOUR_MS
        };
        u64::try_from(utc).unwrap_or(0)
    }
}

/// Whether daylight saving time holds at `utc` in the EU.
fn is_summer(year: i64, utc: i64) -> bool {
    // 1970-01-01 was a Thursday: (days + 4) % 7 is 0 on a Sunday. Both months have 31 days.
    let last_sunday = |month| {
        let last = Date {
            year,
            month,
            day: 31,
        }
        .days();
        (last - (last + 4).rem_euclid(7)) * DAY_MS + HOUR_MS
    };
    (last_sunday(3)..last_sunday(10)).contains(&utc)
}

fn number(text: &str) -> Option<i64> {
    let plain = matches!(text.len(), 1 | 2) && text.bytes().all(|b| b.is_ascii_digit());
    plain.then(|| text.parse().ok())?
}

fn year_of(text: &str) -> Option<i64> {
    let plain = text.len() == 4 && text.bytes().all(|b| b.is_ascii_digit());
    plain.then(|| text.parse().ok())?
}

/// What a person typed: a date, and a time after a space if they want another than 09:00. In
/// Finland's time, as milliseconds since the epoch; `None` when it is not a date.
pub fn parse_moment(text: &str) -> Option<u64> {
    let mut words = text.split_whitespace();
    let date = Date::parse(words.next()?)?;
    let time = match words.next() {
        None => MORNING,
        Some(word) => {
            let (hour, minute) = word.split_once(':')?;
            let time = Time {
                hour: number(hour)?,
                minute: number(minute).filter(|_| minute.len() == 2)?,
            };
            if time.hour > 23 || time.minute > 59 {
                return None;
            }
            time
        }
    };
    words.next().is_none().then(|| date.at(time))
}

/// The dates a text names, each once, earliest first: `2027-01-17`, `17.1.2027`,
/// `January 17, 2027` and `17 January 2027`. A date inside a longer word or a link is not one.
pub fn dates_in(text: &str) -> Vec<Date> {
    let words: Vec<&str> = text
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .collect();
    let mut dates: Vec<Date> = words.iter().filter_map(|word| Date::parse(word)).collect();
    dates.extend(words.windows(3).filter_map(|three| {
        let [first, second, year] = three else {
            return None;
        };
        let (month, day) = match month_of(first) {
            Some(month) => (month, day_of(second)?),
            None => (month_of(second)?, day_of(first)?),
        };
        Date::new(year_of(year)?, month, day)
    }));
    dates.sort_unstable();
    dates.dedup();
    dates
}

/// `17`, `17th`.
fn day_of(word: &str) -> Option<i64> {
    let digits = ["st", "nd", "rd", "th"]
        .iter()
        .find_map(|ending| word.strip_suffix(*ending))
        .unwrap_or(word);
    number(digits)
}

/// An English month, in full or as its first three letters.
fn month_of(word: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    let word = word.to_ascii_lowercase();
    let index = MONTHS
        .iter()
        .position(|month| *month == word || month.get(..3) == Some(word.as_str()))?;
    i64::try_from(index).ok().map(|index| index + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Vec<String> {
        dates_in(text).iter().map(Date::to_string).collect()
    }

    #[test]
    fn counts_days_from_the_epoch() {
        for (text, days) in [
            ("1970-01-01", 0),
            ("2000-02-29", 11_016),
            ("2000-03-01", 11_017),
            ("2027-01-17", 20_835),
        ] {
            assert_eq!(Date::parse(text).unwrap().days(), days, "{text}");
        }
    }

    #[test]
    fn a_date_is_nine_in_the_morning_in_finland() {
        // 07:00 UTC in winter, 06:00 in summer.
        assert_eq!(parse_moment("2027-01-17"), Some(1_800_169_200_000));
        assert_eq!(parse_moment("17.1.2027"), parse_moment("2027-01-17"));
        assert_eq!(
            parse_moment("2027-07-01"),
            Some(Date::parse("2027-07-01").unwrap().days() as u64 * 86_400_000 + 6 * 3_600_000)
        );
    }

    #[test]
    fn the_clock_changes_on_the_last_sundays_of_march_and_october() {
        // In 2027: March 28 and October 31.
        let utc_hour = |text: &str| parse_moment(text).unwrap() / 3_600_000 % 24;
        assert_eq!(utc_hour("2027-03-27 09:00"), 7);
        assert_eq!(utc_hour("2027-03-28 02:59"), 0);
        assert_eq!(utc_hour("2027-03-28 04:00"), 1);
        assert_eq!(utc_hour("2027-03-28 09:00"), 6);
        assert_eq!(utc_hour("2027-10-30 09:00"), 6);
        assert_eq!(utc_hour("2027-10-31 02:59"), 23);
        assert_eq!(utc_hour("2027-10-31 04:00"), 2);
        assert_eq!(utc_hour("2027-10-31 09:00"), 7);
    }

    #[test]
    fn reads_a_time_after_the_date() {
        let morning = parse_moment("2027-01-17").unwrap();
        assert_eq!(
            parse_moment(" 17.1.2027  14:30 "),
            Some(morning + 5 * 3_600_000 + 1_800_000)
        );
        assert_eq!(
            parse_moment("2027-01-17 0:05"),
            Some(morning - 9 * 3_600_000 + 300_000)
        );
    }

    #[test]
    fn refuses_what_is_not_a_date() {
        for text in [
            "",
            "soon",
            "2027-02-29",
            "2027-13-01",
            "2027-00-10",
            "2027-01-00",
            "31.4.2027",
            "17.1.",
            "17.1.27",
            "2027-01-17 24:00",
            "2027-01-17 12:60",
            "2027-01-17 12:5",
            "2027-01-17 noon",
            "2027-01-17 12:00 UTC",
            "+027-01-17",
            "99999999999999999999-01-01",
            "２０２７-01-17",
        ] {
            assert_eq!(parse_moment(text), None, "{text:?}");
        }
    }

    #[test]
    fn finds_the_dates_a_text_names() {
        assert_eq!(
            found("Deps: accept RUSTSEC-2026-0724 and recheck on 2027-01-17"),
            ["2027-01-17"]
        );
        assert_eq!(
            found("**Recheck on January 17, 2027**, three weeks after this."),
            ["2027-01-17"]
        );
        assert_eq!(
            found("Until 1st Mar 2027 (or 17.1.2027), again 2027-01-17."),
            ["2027-01-17", "2027-03-01"]
        );
    }

    #[test]
    fn leaves_other_numbers_alone() {
        assert_eq!(
            found(
                "nightly.20270117 https://example.org/2027-01-17/x v1.2.3 may 2027 \
                 February 30, 2027 January 2027"
            ),
            Vec::<String>::new()
        );
    }
}
