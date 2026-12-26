//! The icon theme that the user has chosen in our Settings, for all of this program.
//!
//! Without one it is that of GTK's own file. The helpers that draw are told by a variable.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::drawn;

/// Tells a helper, and no other program.
pub(crate) const VARIABLE: &str = "ICEDTEA_ICON_THEME";

static CHOSEN: Mutex<Option<String>> = Mutex::new(None);

/// How often another was chosen.
static TIMES: AtomicU64 = AtomicU64::new(0);

/// Draw the icons of `theme` from now on, by the name of its directory. One that is not installed
/// is as good as none. What is on the screen is drawn anew.
pub fn choose_theme(theme: Option<&str>) {
    {
        let mut chosen = CHOSEN.lock().unwrap_or_else(PoisonError::into_inner);
        if chosen.as_deref() == theme {
            return;
        }
        *chosen = theme.map(str::to_owned);
        TIMES.fetch_add(1, Ordering::Release);
    }
    drawn::expire_and_tell();
}

pub(crate) fn theme() -> Option<String> {
    CHOSEN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// It is another number once another theme was chosen.
pub(crate) fn times() -> u64 {
    TIMES.load(Ordering::Acquire)
}
