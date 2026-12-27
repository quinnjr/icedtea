//! The time of the day and the date, as the clock shows them.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::time::{
    ClockId, Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec, clock_gettime,
    timerfd_create, timerfd_settime,
};

/// What the clock shows for a minute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Moment {
    pub time: String,
    pub date: String,
}

/// The clock, which goes on at each full minute, and as soon as someone sets it.
pub struct Clock {
    calendar: Calendar,
    minute: OwnedFd,
    now: Moment,
}

impl Clock {
    /// This may read files.
    pub fn new() -> io::Result<Self> {
        let flags = TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK;
        let calendar = Calendar::new();
        let mut clock = Self {
            now: calendar.at(0),
            calendar,
            minute: timerfd_create(TimerfdClockId::Realtime, flags)?,
        };
        clock.wind()?;
        Ok(clock)
    }

    pub fn now(&self) -> &Moment {
        &self.now
    }

    /// It can be read from once there is another minute.
    pub fn minute(&self) -> BorrowedFd<'_> {
        self.minute.as_fd()
    }

    /// Look whether there is.
    pub fn tick(&mut self) -> io::Result<()> {
        match rustix::io::read(&self.minute, &mut [0; 8]) {
            Err(rustix::io::Errno::AGAIN) => Ok(()),
            // An error says that the clock was set.
            _ => self.wind(),
        }
    }

    fn wind(&mut self) -> io::Result<()> {
        let now = clock_gettime(ClockId::Realtime).tv_sec;
        let next = Timespec {
            tv_sec: now - now.rem_euclid(60) + 60,
            tv_nsec: 0,
        };
        let once = Itimerspec {
            it_interval: Timespec::default(),
            it_value: next,
        };
        let flags = TimerfdTimerFlags::ABSTIME | TimerfdTimerFlags::CANCEL_ON_SET;
        timerfd_settime(&self.minute, flags, &once)?;
        self.now = self.calendar.at(now);
        Ok(())
    }
}

/// The user's language, for the names of days and months.
pub struct Calendar {
    locale: libc::locale_t,
    order: Order,
}

/// How a date is put together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    /// Thursday, 24 December
    DayFirst,
    /// Donnerstag, 24. Dezember
    DayWithDot,
    /// jueves, 24 de diciembre
    DayOf,
    /// Thursday, December 24
    MonthFirst,
    /// 12月24日 木曜日
    MonthAndDaySigns,
}

impl Order {
    /// That of a locale by its name, such as `de_AT.UTF-8`, and by how it writes a date in numbers.
    fn of(name: &str, numbers: &str) -> Self {
        let language = name.split(['_', '.', '@']).next().unwrap_or_default();
        match language {
            "ja" | "zh" => Self::MonthAndDaySigns,
            "cs" | "da" | "de" | "et" | "fi" | "fo" | "hr" | "is" | "nb" | "nn" | "no" | "sk"
            | "sl" | "sr" => Self::DayWithDot,
            "ca" | "es" | "gl" | "pt" => Self::DayOf,
            _ => {
                let at =
                    |signs: [&str; 2]| signs.into_iter().filter_map(|it| numbers.find(it)).min();
                match (at(["%m", "%D"]), at(["%d", "%e"])) {
                    (Some(month), Some(day)) if month < day => Self::MonthFirst,
                    (Some(_), None) => Self::MonthFirst,
                    _ => Self::DayFirst,
                }
            }
        }
    }

    fn format(self) -> &'static CStr {
        match self {
            Self::DayFirst => c"%A, %-d %B",
            Self::DayWithDot => c"%A, %-d. %B",
            Self::DayOf => c"%A, %-d de %B",
            Self::MonthFirst => c"%A, %B %-d",
            Self::MonthAndDaySigns => c"%-m月%-d日 %A",
        }
    }
}

impl Calendar {
    /// By what the environment says. One that is not installed is English.
    pub fn new() -> Self {
        let set = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
        let name = ["LC_ALL", "LC_TIME", "LANG"].into_iter().find_map(set);
        Self::of(&name.unwrap_or_default())
    }

    fn of(name: &str) -> Self {
        let mask = libc::LC_TIME_MASK | libc::LC_CTYPE_MASK;
        let make = |name: &CStr| {
            // SAFETY: the name is a string of C's, and there is no locale to start from.
            unsafe { libc::newlocale(mask, name.as_ptr(), std::ptr::null_mut()) }
        };
        let locale = std::ffi::CString::new(name).map(|name| make(&name));
        let locale = locale.ok().filter(|locale| !locale.is_null());
        let is_there = locale.is_some();
        let locale = locale.unwrap_or_else(|| make(c"C"));
        let order = match (is_there, locale.is_null()) {
            (true, false) => {
                // SAFETY: the locale is one, and the text is there as long as that is.
                let numbers = unsafe { CStr::from_ptr(libc::nl_langinfo_l(libc::D_FMT, locale)) };
                Order::of(name, &numbers.to_string_lossy())
            }
            _ => Order::DayFirst,
        };
        Self { locale, order }
    }

    /// `seconds` since 1970, in the time zone that the user has now.
    pub fn at(&self, seconds: i64) -> Moment {
        unsafe extern "C" {
            fn tzset();
        }
        // SAFETY: a time of zeros is one. `tzset` looks whether the zone has changed, and nobody
        // else reads the environment.
        let time = unsafe {
            let mut time: libc::tm = std::mem::zeroed();
            tzset();
            libc::localtime_r(&raw const seconds, &raw mut time);
            time
        };
        self.describe(&time)
    }

    fn describe(&self, time: &libc::tm) -> Moment {
        Moment {
            time: self.write(c"%H:%M", time),
            date: self.write(self.order.format(), time),
        }
    }

    fn write(&self, format: &CStr, time: &libc::tm) -> String {
        if self.locale.is_null() {
            return String::new();
        }
        let mut text = [0_u8; 256];
        // SAFETY: there is room for as many bytes as it is told, and the locale is one.
        let len = unsafe {
            libc::strftime_l(
                text.as_mut_ptr().cast(),
                text.len(),
                format.as_ptr(),
                time,
                self.locale,
            )
        };
        String::from_utf8_lossy(&text[..len]).trim().to_string()
    }
}

impl Drop for Calendar {
    fn drop(&mut self) {
        if !self.locale.is_null() {
            // SAFETY: it is one, and nobody has it any more.
            unsafe { libc::freelocale(self.locale) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_date_is_put_together_as_its_language_does() {
        for (name, numbers, order) in [
            ("en_GB.UTF-8", "%d/%m/%y", Order::DayFirst),
            ("en_US.UTF-8", "%m/%d/%Y", Order::MonthFirst),
            ("fr_FR.UTF-8", "%d/%m/%Y", Order::DayFirst),
            ("de_DE.UTF-8", "%d.%m.%Y", Order::DayWithDot),
            ("de", "%d.%m.%Y", Order::DayWithDot),
            ("pt_BR", "%d/%m/%Y", Order::DayOf),
            ("ja_JP.UTF-8", "%Y年%m月%d日", Order::MonthAndDaySigns),
            ("hu_HU.UTF-8", "%Y-%m-%d", Order::MonthFirst),
            ("C", "%m/%d/%y", Order::MonthFirst),
            ("xx", "", Order::DayFirst),
        ] {
            assert_eq!(Order::of(name, numbers), order, "{name}");
        }
    }

    #[test]
    fn a_locale_that_is_not_there_is_no_reason_to_have_no_clock() {
        for name in ["", "xx_YY.UTF-8", "a\0b", "C"] {
            // SAFETY: a time of zeros is one.
            let time = unsafe {
                let mut time: libc::tm = std::mem::zeroed();
                libc::gmtime_r(&1_798_147_440, &raw mut time);
                time
            };
            let moment = Calendar::of(name).describe(&time);
            assert_eq!(moment.time, "21:24", "{name:?}");
            assert!(
                moment.date.contains("Thursday"),
                "{name:?}: {}",
                moment.date
            );
            assert!(moment.date.contains("24"), "{name:?}: {}", moment.date);
        }
    }
}
