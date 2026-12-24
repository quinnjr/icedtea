//! Until when a request holds.

use std::time::Duration;

use rustix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Serialize};
use zvariant::Type;

/// How long a request to end or suspend the session is good for. Nobody expects it after that.
pub const POWER_REQUEST_LASTS: Duration = Duration::from_secs(25);

/// Until when a request to end or suspend the session may be carried out. It comes with the
/// request, and whoever carries that out looks at it last of all. So it does not matter who
/// hung on the way there, or whether whoever asked still waits.
///
/// Milliseconds since the machine was started, which all its processes agree on, and which
/// nobody sets. They go on while it sleeps: what was asked for before that is over after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Expiry(u64);

impl Expiry {
    /// That of a request which is made now.
    #[must_use]
    pub fn of_now() -> Self {
        Self::after(POWER_REQUEST_LASTS)
    }

    /// One in `time` from now.
    #[must_use]
    pub fn after(time: Duration) -> Self {
        Self(now().saturating_add(millis(time)))
    }

    /// How much time is left, if any. There is none for one that is further away than
    /// [`Expiry::of_now`]: nobody gets to end the session some time later.
    #[must_use]
    pub fn left(self) -> Option<Duration> {
        let left = Duration::from_millis(self.0.checked_sub(now())?);
        (!left.is_zero() && left <= POWER_REQUEST_LASTS).then_some(left)
    }
}

fn now() -> u64 {
    let now = clock_gettime(ClockId::Boottime);
    let now = Duration::try_from(now).unwrap_or_default();
    millis(now)
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mutation checks: take any that is in the future; take the last moment for one before it.
    #[test]
    fn a_request_holds_for_as_long_as_its_kind_and_no_longer() {
        let left = Expiry::of_now().left().expect("it was just made");
        assert!(left <= POWER_REQUEST_LASTS, "{left:?}");
        assert!(left + Duration::from_secs(10) > POWER_REQUEST_LASTS);
        for over in [
            Expiry(0),
            Expiry(now()),
            Expiry::after(POWER_REQUEST_LASTS + Duration::from_secs(20)),
            Expiry(u64::MAX),
        ] {
            assert_eq!(over.left(), None, "{over:?}");
        }
        let short = Expiry::after(Duration::from_millis(30));
        assert!(short.left().is_some());
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(short.left(), None);
    }
}
