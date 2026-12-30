//! Sizes, dates and counts, as they are read.

use jiff::civil::Date;
use jiff::{Timestamp, Zoned};

/// `1.2 MB`: with one digit after the point where there is one before it. As the makers of disks
/// count, 1000 of each make one of the next.
#[must_use]
pub fn size(bytes: u64) -> String {
    let mut units = ["KB", "MB", "GB", "TB", "PB", "EB"].into_iter();
    if bytes < 1000 {
        return match bytes {
            1 => "1 byte".to_owned(),
            _ => format!("{bytes} bytes"),
        };
    }
    let (mut value, mut unit) = (bytes as f64 / 1000.0, units.next().unwrap_or_default());
    // What is rounded up to 1000 is one of the next.
    while value >= 999.5
        && let Some(next) = units.next()
    {
        (value, unit) = (value / 1000.0, next);
    }
    match value < 9.95 {
        true => format!("{value:.1} {unit}").replace(".0 ", " "),
        false => format!("{value:.0} {unit}"),
    }
}

/// When a file was changed: `Today 14:05`, `Yesterday 14:05`, `3 December 2026`.
#[must_use]
pub fn date(seconds: i64, now: &Zoned) -> String {
    let Ok(at) = Timestamp::from_second(seconds) else {
        return String::new();
    };
    let at = at.to_zoned(now.time_zone().clone());
    let day = match at.date() {
        day if day == now.date() => "Today",
        day if Some(day) == yesterday(now) => "Yesterday",
        _ => return at.strftime("%-d %B %Y").to_string(),
    };
    format!("{day} {}", at.strftime("%H:%M"))
}

fn yesterday(now: &Zoned) -> Option<Date> {
    now.date().yesterday().ok()
}

/// Whether [`date`] says something else of it tomorrow.
#[must_use]
pub fn is_recent(seconds: i64, now: &Zoned) -> bool {
    let at = Timestamp::from_second(seconds).ok();
    let day = at.map(|at| at.to_zoned(now.time_zone().clone()).date());
    day.is_some_and(|day| day == now.date() || Some(day) == yesterday(now))
}

/// `1 item`, `12 400 items`.
#[must_use]
pub fn items(count: usize) -> String {
    match count {
        1 => "1 item".to_owned(),
        _ => format!("{} items", number(count)),
    }
}

/// `12 400`, with a space that no line is broken at.
#[must_use]
pub fn number(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push('\u{a0}');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mutation checks: count by 1024; go on with 999.5 of a unit.
    #[test]
    fn sizes_have_two_or_three_digits() {
        for (bytes, text) in [
            (0, "0 bytes"),
            (1, "1 byte"),
            (999, "999 bytes"),
            (1000, "1 KB"),
            (2_440_000, "2.4 MB"),
            (9_960, "10 KB"),
            (38_400, "38 KB"),
            (999_499, "999 KB"),
            (999_500, "1 MB"),
            (214_000_000_000, "214 GB"),
            (u64::MAX, "18 EB"),
        ] {
            assert_eq!(size(bytes), text);
        }
        assert_eq!(number(3214).replace('\u{a0}', "_"), "3_214");
        assert_eq!(number(1_234_567).replace('\u{a0}', "_"), "1_234_567");
        assert_eq!(items(1), "1 item");
        assert_eq!(items(100), "100 items");
    }

    // Mutation check: go by 24 hours instead of the day.
    #[test]
    fn a_date_goes_by_the_day() {
        let now: Zoned = "2026-12-30T00:30:00+01:00[Europe/Berlin]"
            .parse()
            .expect("a time");
        let of = |at: &str| {
            let at: Zoned = at.parse().expect("a time");
            let seconds = at.timestamp().as_second();
            (date(seconds, &now), is_recent(seconds, &now))
        };
        let berlin = |at: &str| of(&format!("{at}+01:00[Europe/Berlin]"));
        assert_eq!(berlin("2026-12-30T00:05:00"), ("Today 00:05".into(), true));
        assert_eq!(
            berlin("2026-12-29T00:05:00"),
            ("Yesterday 00:05".into(), true)
        );
        assert_eq!(
            berlin("2026-12-28T23:59:00"),
            ("28 December 2026".into(), false)
        );
        assert_eq!(
            berlin("2027-01-03T10:00:00"),
            ("3 January 2027".into(), false)
        );
        assert_eq!(date(i64::MAX, &now), "");
    }
}
