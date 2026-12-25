//! One settings window at a time.
//!
//! Who has the app's name on the bus has the window. One started later has that show the page it was
//! asked for, brings it to the front, and ends. What was changed there and not applied stays.

use std::time::Duration;

use icedtea_bus::Connection;
use icedtea_contract::{
    COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE, COMPOSITOR_PATH, SETTINGS_APP_ID, SETTINGS_PATH,
    Snapshot,
};
use icedtea_ui::view::InboxSender;
use zbus::fdo::{RequestNameFlags, RequestNameReply};

use crate::app::Msg;
use crate::compositor_reload::bus_at;
use crate::pages::{PageId, page_named};

/// How long the other one has to answer. After that there is a second window rather than none.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// The page that these arguments name: `--page displays`.
#[must_use]
pub fn page_from_args(args: impl IntoIterator<Item = String>) -> Option<PageId> {
    let mut args = args.into_iter().skip_while(|arg| arg != "--page").skip(1);
    let name = args.next()?;
    let page = page_named(&name);
    if page.is_none() {
        tracing::warn!(name, "there is no such page");
    }
    page
}

/// What others ask of the window.
struct Asked {
    tx: InboxSender<Msg>,
}

#[zbus::interface(name = "org.icedtea.Settings")]
impl Asked {
    /// Go to this page, or stay on the one there is if there is none of that name. False once the
    /// window is closed.
    fn show_page(&self, page: String) -> bool {
        self.tx.send(Msg::Wanted(page_named(&page))).is_ok()
    }
}

/// Whether there is to be a window.
#[must_use]
pub enum Start {
    /// There is. It is the one that others find for as long as this connection is kept, if any.
    Window(Option<Connection>),
    /// Another one has done what this one is for.
    HandedOver,
}

/// Look for a window that is there already, on this bus or on the session's, and have it show
/// `page`. If there is none, `tx` hears what is asked of the new one.
pub fn start(address: Option<&str>, page: Option<PageId>, tx: InboxSender<Msg>) -> Start {
    let builder = bus_at(address).serve_at(SETTINGS_PATH, Asked { tx });
    let conn = match icedtea_registry::bus::connect(builder, CALL_TIMEOUT) {
        Ok(conn) => conn,
        Err(err) => {
            tracing::warn!(%err, "no other window is looked for");
            return Start::Window(None);
        }
    };
    // In the queue for the name: this one has it once the other is gone.
    match conn.request_name_with_flags(SETTINGS_APP_ID, RequestNameFlags::empty()) {
        Ok(RequestNameReply::InQueue) if is_shown_elsewhere(&conn, page) => Start::HandedOver,
        Ok(_) => Start::Window(Some(conn)),
        Err(err) => {
            tracing::warn!(%err, "another window does not find this one");
            Start::Window(None)
        }
    }
}

/// Whether another window that has the name shows `page` now. If it has ended meanwhile, the name
/// is this one's.
fn is_shown_elsewhere(conn: &Connection, page: Option<PageId>) -> bool {
    let page = page.map_or("", PageId::name);
    let is_shown = || -> zbus::Result<bool> {
        let bus = Some("org.freedesktop.DBus");
        let path = "/org/freedesktop/DBus";
        let owner = conn.call_method(bus, path, bus, "GetNameOwner", &(SETTINGS_APP_ID,))?;
        let owner: String = owner.body().deserialize()?;
        if conn.unique_name().is_some_and(|own| **own == *owner) {
            return Ok(false);
        }
        let (owner, iface) = (Some(owner.as_str()), Some(SETTINGS_APP_ID));
        let answer = conn.call_method(owner, SETTINGS_PATH, iface, "ShowPage", &(page,))?;
        answer.body().deserialize()
    };
    match is_shown() {
        Ok(true) => {}
        Ok(false) => return false,
        Err(err) => {
            tracing::warn!(%err, "the other window does not answer");
            return false;
        }
    }
    if let Err(err) = bring_forward(conn) {
        tracing::warn!(%err, "the window stays where it is");
    }
    true
}

/// Have the compositor focus the settings window, which brings its workspace. One that is not mapped yet gets there itself.
fn bring_forward(conn: &Connection) -> zbus::Result<()> {
    let (name, iface) = (Some(COMPOSITOR_BUS_NAME), Some(COMPOSITOR_IFACE));
    let state = conn.call_method(name, COMPOSITOR_PATH, iface, "GetState", &())?;
    let snapshot: Snapshot = state.body().deserialize()?;
    let mut windows = snapshot.windows.iter();
    if let Some(window) = windows.find(|window| window.app_id == SETTINGS_APP_ID) {
        let id = &(window.id.0,);
        conn.call_method(name, COMPOSITOR_PATH, iface, "FocusWindow", id)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

#[cfg(test)]
mod tests {
    use super::*;

    /// The one that had the name may have ended before it is asked, and this one has it then.
    // Mutation check: ask whoever has it.
    #[test]
    fn a_window_does_not_hand_over_to_itself() {
        let Some(bus) = private_bus::spawn() else {
            eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
            return;
        };
        let (_inbox, tx) = icedtea_ui::view::Inbox::new().expect("an inbox");
        let Start::Window(Some(conn)) = start(Some(&bus.address), None, tx) else {
            panic!("there is no other");
        };
        assert!(!is_shown_elsewhere(&conn, Some(PageId::Displays)));
    }

    // Mutation check: take the first argument for the name.
    #[test]
    fn the_page_is_the_one_that_the_arguments_name() {
        let of = |args: &[&str]| page_from_args(args.iter().map(|&arg| arg.to_owned()));
        assert_eq!(
            of(&["icedtea-settings", "--page", "displays"]),
            Some(PageId::Displays)
        );
        assert_eq!(of(&["icedtea-settings", "--page", "../x"]), None);
        assert_eq!(of(&["icedtea-settings", "--page"]), None);
        assert_eq!(of(&["icedtea-settings", "displays"]), None);
        assert_eq!(of(&["icedtea-settings"]), None);
    }
}
