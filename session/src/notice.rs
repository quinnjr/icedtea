//! Tell the user, on their screen, that locking does not work.
//!
//! The journal is no place for that: whoever walks away from a machine that they
//! believe to be locked does not read it.

use std::collections::HashMap;
use std::sync::mpsc::Sender;

use zbus::blocking::Connection;
use zbus::zvariant::Value;

/// Why the session is not locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trouble {
    /// There is no `locker_command`.
    NoLocker,
    /// The settings that would name it cannot be read.
    NoPolicy,
    /// The locker does not lock.
    NotLocking,
    /// The machine slept, and was not locked in time.
    SleptUnlocked,
}

impl Trouble {
    fn text(self) -> &'static str {
        match self {
            Self::NoLocker => {
                "No lock screen is set up. Set a lock command in the power settings to lock this computer."
            }
            Self::NoPolicy => {
                "The settings cannot be read, so it is not known how to lock this computer. It is locked as soon as they can be."
            }
            Self::NotLocking => {
                "The lock screen was started several times and did not lock this computer. Check the lock command in the power settings."
            }
            Self::SleptUnlocked => {
                "The computer went to sleep before its screen was locked. Anyone who woke it up could use it."
            }
        }
    }
}

/// Whoever tells the user.
pub type Tell = dyn Fn(Trouble) + Send + Sync;

/// One that shows a notification. It does not wait for that: the notification
/// daemon may hang, or not be there yet.
pub fn notifier() -> std::io::Result<Box<Tell>> {
    let (troubles, received) = std::sync::mpsc::channel::<Trouble>();
    std::thread::Builder::new()
        .name("icedtea-session-notice".to_string())
        .spawn(move || {
            let mut last = 0;
            for trouble in received {
                match show(trouble, last) {
                    Ok(id) => last = id,
                    Err(err) => tracing::error!(%err, ?trouble, "cannot tell the user"),
                }
            }
        })?;
    let troubles = std::sync::Mutex::<Sender<Trouble>>::new(troubles);
    Ok(Box::new(move |trouble| {
        let troubles = troubles.lock().unwrap_or_else(|e| e.into_inner());
        let _ = troubles.send(trouble);
    }))
}

/// Replaces the one before. It stays until it is dismissed.
fn show(trouble: Trouble, replaces: u32) -> zbus::Result<u32> {
    let critical = HashMap::from([("urgency", Value::U8(2))]);
    let actions: [&str; 0] = [];
    let content = (
        "icedtea",
        replaces,
        "dialog-warning",
        "This computer is not locked",
        trouble.text(),
        &actions[..],
        critical,
        0_i32,
    );
    let name = "org.freedesktop.Notifications";
    let path = "/org/freedesktop/Notifications";
    Connection::session()?
        .call_method(Some(name), path, Some(name), "Notify", &content)?
        .body()
        .deserialize()
}
