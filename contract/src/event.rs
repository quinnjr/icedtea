use crate::{AltTabState, Appearance, WindowId, WindowInfo, WindowUpdate, WorkspaceInfo};

/// A compositor event forwarded to session-bus subscribers.
///
/// `#[non_exhaustive]`: this enum gains variants as new compositor features
/// land, and a downstream exhaustive `match` would otherwise turn every such
/// addition into a source break (review finding: the additive
/// `SessionLockChanged` variant had no present consumer, so breaking
/// exhaustive matchers bought nothing). Cross-crate consumers must carry a
/// wildcard arm; within `contract`'s own crate a wildcard is not required.
/// The compositor's `dbus.rs` emitter is the one in-repo cross-crate matcher
/// and carries an explicit wildcard for that reason.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    WindowOpened(WindowInfo),
    WindowClosed(WindowId),
    WindowUpdated {
        id: WindowId,
        update: WindowUpdate,
    },
    WorkspaceSet {
        id: u32,
        active: bool,
    },
    WorkspaceList(Vec<WorkspaceInfo>),
    AltTabState(AltTabState),
    ConfigReloaded(Appearance),
    /// M7: a pointer gesture began (swipe/pinch/hold announced by hardware).
    /// Phase-only: the full-fidelity forward (kind, deltas, finger count)
    /// already reached gesture clients through the crate's token path, so
    /// all that remains for the shell feed is the phase. Emitted by the
    /// consumer's `SeatHandler::gesture_began`.
    GestureBegan,
    /// M7: the in-flight gesture ended (completed or cancelled).
    /// Emitted by the consumer's `SeatHandler::gesture_ended`.
    GestureEnded,
    /// M7: a switch toggled. `lid_closed` is the session reading derived
    /// from the `(type, on)` pair (lid type and on position); non-lid
    /// switches arrive with `false`. Emitted by the consumer's switch path;
    /// the session (not the compositor model) decides what a closed lid
    /// means. Signals, not widgets: the shell folds but does not render.
    SwitchToggled {
        lid_closed: bool,
    },
    /// A3: the session lock state changed. `true` means the session is now
    /// locked and no screen shows the desktop any more, `false` that it unlocked.
    /// A session daemon can subscribe to it instead of polling.
    ///
    /// Intended consumer: the session daemon's `WmClient`, built by a sibling
    /// (it currently subscribes to the D-Bus `SessionLockChanged` signal
    /// directly rather than consuming this `Event`). A signal, not a widget:
    /// it has no presentational consumer — the shell currently drops it.
    SessionLockChanged(bool),
    /// [`crate::Snapshot::shortcuts_inhibited`] is this now.
    ShortcutsInhibited(bool),
    /// A pointer button was pressed on a window or on the empty desktop: not on a layer surface
    /// above the windows, a popup of one, or the popup of an input method. An open menu of the
    /// shell closes then. It holds the keyboard, and so has no other way to know.
    PressedOutside,
    /// The user pressed what opens and closes the start menu: by default the Super key, alone.
    StartMenuRequested,
    /// The user pressed what opens and closes the notification area for the keyboard.
    TrayRequested,
    /// The user pressed Escape after either, before what was asked for was there. It closes, or
    /// stays closed.
    StartMenuDismissed,
    /// [`crate::ScreenLayout::screens`] are others now: whoever shows them asks again.
    ScreensChanged,
}

/// An [`Event`] tagged with the `seq` its producing mutation advanced the
/// model's sequence counter to.
///
/// Review finding I2: the design doc's client-connection model says "the
/// snapshot envelope carries a monotonically increasing sequence number so a
/// client can detect missed events and re-sync", but only [`crate::Snapshot`]
/// carried one -- signals didn't, so a client that called `GetState()` at
/// seq N and then subscribed could neither tell which signals were already
/// folded into that snapshot (they may have been queued but not yet emitted
/// when the snapshot was answered) nor detect a gap. Every event now travels
/// with the `seq` value it produced: a client discards any signal whose
/// `seq <= snapshot.seq`, and treats `seq > last_seen + 1` as a missed
/// event requiring a fresh `GetState()`.
///
/// `seq` is the *first* argument of every D-Bus signal (see
/// `compositor/src/dbus.rs`).
#[derive(Debug, Clone, PartialEq)]
pub struct SeqEvent {
    pub seq: u64,
    pub event: Event,
}
