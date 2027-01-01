pub mod clipboard;
pub mod event;
pub mod expiry;
pub mod notifications;
pub mod opening;
pub mod pixels;
pub mod system;
pub mod transfer;
pub mod types;

/// What `icedtea-session <request>` exits with when it may still be done: logind has it and does
/// not say, or the session daemon has ended with it.
pub const SESSION_CLI_NO_ANSWER: u8 = 75;

/// What it exits with when it asked for nothing, as an earlier one of the same kind still waits
/// for its answer.
pub const SESSION_CLI_EARLIER: u8 = 77;

/// What it exits with when the request, which was not for a lock, is over: it is not done any
/// more.
pub const SESSION_CLI_GAVE_UP: u8 = 76;

/// How the line on stderr begins that says how it is about to exit, before it tells the user, and
/// why: this, the number, a space, and the reason. It comes if the request was not
/// done, and always if it was for a lock. Nothing else there is meant for whoever asked.
pub const SESSION_CLI_ANSWER: &str = "icedtea-session answers: ";

pub const COMPOSITOR_BUS_NAME: &str = "org.icedtea.Compositor";
pub const COMPOSITOR_PATH: &str = "/org/icedtea/Compositor";
/// The name on the bus that the shell has, for the compositor to know which process it is. There
/// is nothing to be asked for there.
pub const SHELL_BUS_NAME: &str = "org.icedtea.Shell";
/// The namespace of the layer surface that is the shell's bar.
pub const BAR_NAMESPACE: &str = "icedtea-shell";
/// The namespace of the layer surface that is the shell's start menu.
pub const LAUNCHER_NAMESPACE: &str = "icedtea-launcher";
/// The namespace of the one that has the notification area for the keyboard.
pub const TRAY_NAMESPACE: &str = "icedtea-tray";
/// The app id of the settings app, by which its windows are known.
/// It is its name on the bus too, and that of the interface it has there.
pub const SETTINGS_APP_ID: &str = "org.icedtea.Settings";
/// Where the settings app has that, with `ShowPage(s)->(b)`: a [`SettingsPage::name`], or nothing
/// for the page it is on.
pub const SETTINGS_PATH: &str = "/org/icedtea/Settings";

/// The same for the file manager.
pub const FILES_APP_ID: &str = "org.icedtea.Files";
/// Where the file manager has that, with `Open(as)->(b)`: absolute paths, or `file:///` addresses.
pub const FILES_PATH: &str = "/org/icedtea/Files";

/// A page of the settings app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingsPage {
    /// What `icedtea-settings --page` calls it. It stays when the title changes.
    pub name: &'static str,
    /// What users see.
    pub title: &'static str,
    /// Its icon, by its name in the theme.
    pub icon: &'static str,
    /// Other words that the search of the start menu finds it by.
    pub keywords: &'static [&'static str],
}

/// The pages of the settings app, in the order they are listed in. The list there and the start
/// menu have them from here.
pub const SETTINGS_PAGES: &[SettingsPage] = &[
    SettingsPage {
        name: "appearance",
        title: "Appearance",
        icon: "preferences-desktop-appearance-symbolic",
        keywords: &[
            "accent",
            "colours",
            "colors",
            "dark",
            "light",
            "mode",
            "theme",
            "wallpaper",
            "taskbar",
        ],
    },
    SettingsPage {
        name: "themes",
        title: "Themes",
        icon: "applications-graphics-symbolic",
        keywords: &["gtk", "icons", "cursor", "pointer", "mouse", "fonts"],
    },
    SettingsPage {
        name: "behavior",
        title: "Windows",
        icon: "focus-windows-symbolic",
        keywords: &["behavior", "focus", "snapping", "terminal"],
    },
    SettingsPage {
        name: "workspaces",
        title: "Workspaces",
        icon: "view-app-grid-symbolic",
        keywords: &[],
    },
    SettingsPage {
        name: "keybindings",
        title: "Shortcuts",
        icon: "preferences-desktop-keyboard-shortcuts-symbolic",
        keywords: &["keybindings", "keyboard"],
    },
    SettingsPage {
        name: "displays",
        title: "Displays",
        icon: "preferences-desktop-display-symbolic",
        keywords: &["screen", "monitor", "resolution", "scale"],
    },
];
/// The `org.icedtea.Compositor` D-Bus interface name. Shared by the shell's
/// proxy, the session daemon's `WmClient`, and the settings reload path so the
/// literal lives in exactly one place.
pub const COMPOSITOR_IFACE: &str = "org.icedtea.Compositor";

/// The `org.icedtea.Compositor` wire-contract revision, exposed on the bus as
/// the interface's read-only `Version` property and compiled into every
/// client that links this crate.
///
/// Review finding F7: the shell and the compositor marshal these types
/// independently, so a compositor upgrade that changes a *signature* --
/// `WindowInfo` gaining the `attention` bit turned `GetState`'s reply from
/// `...bbbb` into `...bbbbb` -- makes an older shell's `GetState` fail with
/// `SignatureMismatch` and nothing else. Bumping this on every such change
/// gives the mismatch a name: the shell reads the property at connect and
/// says which side is stale, instead of only reporting a deserialization
/// error from one call.
///
/// A property, not a method argument, so adding it changes no method
/// signature and cannot itself become the next incompatibility.
///
/// * `1` -- the pre-A2 contract.
/// * `2` -- A2 batch 2: `WindowInfo.attention` / `WindowUpdate.attention`.
/// * `3` -- M8 IME depth: `Snapshot.ime_active` (the IME indicator bit).
/// * `4` -- M8 remainder: `Snapshot.keyboard_layout` +
///   `Snapshot.shortcuts_inhibited` (the keyboard-layout and
///   shortcuts-inhibit indicator fields).
/// * `5` -- M7 pointer/cursor/touch: `Snapshot.cursor_visible` /
///   `cursor_pos` / `touch_active`, plus the `GestureBegan` / `GestureEnded`
///   / `SwitchToggled` signals.
/// * `6` -- B1 launcher: `SpawnApp(s)->(b)` (launch-by-id method taking one
///   app-id string and returning one bool).
/// * `7` -- names the already-shipped A3 session-lock surface:
///   `IsLocked()->(b)` on the [`COMPOSITOR_IFACE`] interface and the
///   `SessionLockChanged(bool)` signal. Both shipped additively at revision
///   `6` (which deliberately did not bump for them); this revision only
///   records them in the ledger so a client can discover the surface.
/// * `8` -- `LockScreen()->(by)` (locked, and a [`LockScreenState`]),
///   `WaylandDisplay()->(s)`, for a session daemon that outlives a compositor,
///   `LockerDisplay()->(s)`, the Wayland socket for the lockers that it starts,
///   and `LockCount()->(u)`, by which to tell whether that one has locked.
///   `IsLocked` and `SessionLockChanged(true)` wait until no screen shows the
///   desktop any more; `LockScreen` tells of the lock from its request on.
/// * `9` -- `Quit(t)`: until when it holds (an [`Expiry`]). A client from before is refused, as
///   the session could end long after it asked. It answers when the session is about to end.
/// * `10` -- the `ShortcutsInhibited(bool)` signal, as `Snapshot.shortcuts_inhibited` changes.
/// * `11` -- the `PressedOutside` signal, for each press of a pointer button on a window or the
///   desktop.
/// * `12` -- the `StartMenuRequested` signal, for the shortcut that opens and closes the menu.
/// * `13` -- `OpenSettings(s)->(b)`: like `SpawnApp` of the settings app, on the page with this
///   [`SettingsPage::name`], or on none in particular for an empty one.
/// * `14` -- `StartMenuIs(tb)`: what the shell did for the `StartMenuRequested` of this `seq`,
///   `true` once the menu is on screen and `false` once it closes it. Keys are held until then.
///   And the `StartMenuDismissed` signal, for Escape before the menu is there, which is answered
///   in the same way. Since `16` it is for the notification area as well, whichever was asked for
///   last, and has kept its name.
/// * `15` -- `ScreenLayout()->(a(iiii)au)` (a [`ScreenLayout`]), and the `ScreensChanged` signal.
/// * `16` -- the `TrayRequested` signal, for the shortcut that opens and closes the notification
///   area. `StartMenuIs` answers it as well.
/// * `17` -- `TrayActivated(u)`: the user has clicked the icon of the program with this process
///   number. It counts from the shell alone, and gives a window of that one the keyboard, once and
///   soon, if it asks for it with a token that names no window.
/// * `18` -- `OpenWith(sast)->(yu)`: have the program of this `.desktop` id open these addresses,
///   at most [`OPEN_WITH_MOST`] of them, until this [`Expiry`]. Each is `file:///...` or of a
///   scheme that GVfs has, with a path and without a password. The answer is an [`OpenOutcome`],
///   and how many programs were started.
///
/// Additive changes are recorded here too, not only signature rewrites: a
/// client compiled against an older revision needs to know whether a method
/// it plans to call (or a signal it plans to subscribe to) exists on the
/// peer, and this property is the only revision the compositor advertises.
/// The count still names the `F7` *signature* mismatch above; it is never
/// needed to decode an old reply, only to discover the peer's surface.
pub const COMPOSITOR_CONTRACT_VERSION: u32 = 18;

/// What the lock screen of a locked session is doing, as `LockScreen` tells it.
/// `docs/superpowers/specs/2026-09-19-de-session-vm-design.md` has who decides
/// each, and what follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LockScreenState {
    /// There is none, and no locker asked for the lock.
    Absent = 0,
    /// A locker asked for the lock, and shows nothing yet.
    Blank = 1,
    /// There is one, or no output for one.
    Shown = 2,
    /// It is of no use, and another locker has to take over.
    Broken = 3,
}

impl LockScreenState {
    pub fn from_wire(state: u8) -> Option<Self> {
        [Self::Absent, Self::Blank, Self::Shown, Self::Broken]
            .into_iter()
            .find(|known| *known as u8 == state)
    }
}

pub use clipboard::{CLIP_BUS_NAME, CLIP_PATH, ClipEntry, ClipKind};
pub use event::{Event, SeqEvent};
pub use expiry::{Expiry, POWER_REQUEST_LASTS};
pub use notifications::{
    CloseReason, DEFAULT_ACTION, Icon, MAX_NOTIFICATIONS, NOTIF_BUS_NAME, NOTIF_PATH, Notification,
    NotificationAction, NotificationKey, Urgency,
};
pub use opening::{
    OPEN_WITH_LASTS, OPEN_WITH_MOST, OPEN_WITH_MOST_BYTES, OPEN_WITH_MOST_STARTS, OpenOutcome,
};
pub use pixels::Pixels;
pub use types::*;
