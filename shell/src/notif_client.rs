//! The `org.icedtea.Notifications` client. [`NotifierProxy`] puts the daemon's
//! interface on a [`BusLink`]: it turns the link's events into
//! [`NotifUpdate`]s, reads the daemon's state ([`Snapshot`]) and single cards,
//! and issues commands (`InvokeAction`/`Dismiss`/`HoldExpiry`/DND), all over
//! the one connection. [`NotifModel`] is the pure popup-stack they feed;
//! `notif_view::Forwarder` stands between the two, and keeps the stack true
//! to the daemon through every loss of it.
//!
//! Wire-member source of truth: `notifications/src/service.rs`. The icedtea
//! extension interface (`org.icedtea.Notifications`) serves `GetState`,
//! `GetActive`, `GetNotification`, `GetHistory`, `Dismiss`, `DismissAll`,
//! `HoldExpiry`, `InvokeAction`, `SetDoNotDisturb`, `GetDoNotDisturb`;
//! `CloseNotification` lives on the standard
//! `org.freedesktop.Notifications` interface at the same object path.
//! Signals are `NotificationAdded` / `NotificationClosed` (standard) /
//! `NotificationRemoved` / `ActionInvoked` (standard) /
//! `DoNotDisturbChanged` — none of them is the bare `Added`/`Closed`/`
//! DndChanged` shorthand the plan uses; the constants below pin the real
//! names so a rename on the daemon side breaks the pin tests here instead of
//! silently delivering nothing.
//!
//! IDs and action keys cross the bus only as method/signal arguments, never
//! via argv (B1 hardening rationale applies: no id/key ever touches a
//! command line).

use std::collections::BTreeSet;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use icedtea_contract::{
    CloseReason, IconSource, NOTIF_BUS_NAME, NOTIF_PATH, Notification, NotificationAction, Urgency,
};
use icedtea_ui::widgets::picture::DecodedPicture;

use crate::bus_link::{Bus, BusLink, Line, LinkEvent, Service, is_unknown_method};

/// The standard notifications interface `CloseNotification` and the
/// `NotificationClosed`/`ActionInvoked` signals live on (same bus name and
/// object path as the icedtea extension interface, different interface).
const STANDARD_IFACE: &str = "org.freedesktop.Notifications";

/// The icedtea extension interface both the query surface and most signals
/// live on (see `notifications/src/service.rs`'s `ICEDTEA_INTERFACE`).
const ICEDTEA_IFACE: &str = "org.icedtea.Notifications";

/// Wire members for [`NotifierCommands`], kept as named constants (rather
/// than inline literals at the calls) so the unit tests below can pin them
/// against `notifications/src/service.rs`'s `#[interface]` methods.
///
/// A reminder, not a guard — the real pin is the daemon's own introspection
/// coverage: if the literals disagree, the proxy call reaches no method and
/// every command silently does nothing.
const GET_ACTIVE_MEMBER: &str = "GetActive";
const GET_HISTORY_MEMBER: &str = "GetHistory";
const INVOKE_ACTION_MEMBER: &str = "InvokeAction";
const CLOSE_NOTIFICATION_MEMBER: &str = "CloseNotification";
const GET_DND_MEMBER: &str = "GetDoNotDisturb";
const GET_NOTIFICATION_MEMBER: &str = "GetNotification";
const GET_STATE_MEMBER: &str = "GetState";
const DISMISS_MEMBER: &str = "Dismiss";
const HOLD_EXPIRY_MEMBER: &str = "HoldExpiry";
const SET_DND_MEMBER: &str = "SetDoNotDisturb";

/// Wire signal members, pinned for the same reason: [`classify`] goes by
/// these, so a rename on the daemon side must break a test here, not just
/// stop delivering popups.
const NOTIFICATION_ADDED_MEMBER: &str = "NotificationAdded";
const NOTIFICATION_CLOSED_MEMBER: &str = "NotificationClosed";
const NOTIFICATION_REMOVED_MEMBER: &str = "NotificationRemoved";
const ACTION_INVOKED_MEMBER: &str = "ActionInvoked";
const DND_CHANGED_MEMBER: &str = "DoNotDisturbChanged";

/// Max visible popups per app. Overflow never reaches the stack — it stays in
/// the daemon's history (the center's `GetHistory` view), which is the v1
/// answer to popup storms (see the design spec's risks).
pub const MAX_VISIBLE_PER_APP: usize = 3;

/// Max cards the model keeps in [`NotifModel::history`]. Mirrors the daemon's
/// own `HISTORY_MAX` (`notifications/src/store.rs`): the client never needs
/// more than the daemon remembers, and an unbounded `Vec` would let a chatty
/// or hostile app balloon the shell process via [`Snapshot`]s.
pub const HISTORY_MAX: usize = 200;

/// What the link to the daemon has to say. Payloads are ids/keys only: a card's
/// contents are fetched from the daemon (`GetNotification`, off the UI
/// thread — see `notif_view::Resolver`), so the daemon stays the source of
/// truth. The shell keeps no expiry heap: the daemon expires and closes
/// notifications; a popup's own timeout only retires the popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifUpdate {
    /// A daemon is there: the first, or another one, or the same one over a
    /// new connection. Whatever was known may be out of date.
    Up,
    /// No daemon can be reached; [`NotifUpdate::Up`] follows once one can.
    Down,
    /// Something may have been missed, though the daemon is still there: a
    /// command got no answer, or a surface has opened that knows nothing yet.
    Stale,
    /// `NotificationAdded(id)`: fetch the card via
    /// [`NotifierCommands::get_notification`], then
    /// [`NotifModel::apply_added`].
    Added(u32),
    /// `NotificationClosed(id, _)` or `NotificationRemoved(id, reason)` with
    /// a real reason: the card is gone — drop it from the stack and the
    /// center list. A `Removed` with [`CloseReason::Undefined`] is instead a
    /// DND suppression (see `service.rs`'s `Change::Suppressed`), decoded as
    /// [`NotifUpdate::Suppressed`] below, never as this.
    Removed(u32),
    /// The same two signals, closing the card because its deadline passed
    /// (reason 1 / [`CloseReason::Expired`]): it goes as with
    /// [`NotifUpdate::Removed`], except that a card under the pointer stays
    /// on screen until the pointer leaves it.
    Expired(u32),
    /// `NotificationRemoved(id, Undefined)`: DND hid the card without
    /// closing it — drop it from the stack but keep it in the center list.
    /// The card rejoins via `Added` when DND lifts (the daemon re-announces
    /// newly-visible cards), and the center re-reads `GetHistory` directly.
    Suppressed(u32),
    /// `ActionInvoked(id, key)`.
    ActionInvoked { id: u32, key: String },
    /// `DoNotDisturbChanged(on)`.
    DndChanged(bool),
}

/// The daemon's state as of one moment: what the popup stack is seeded from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub dnd: bool,
    /// What `GetActive` lists: live, and not hidden by DND.
    pub active: Vec<Notification>,
    /// The live cards DND hides, as `(id, created_at_ms)`; `None` when the
    /// daemon (an older one) cannot say.
    pub hidden: Option<Vec<(u32, u64)>>,
    /// The cards whose expiry this client holds.
    pub held: Vec<u32>,
}

/// The update a link event stands for, if any.
fn update_for(event: &LinkEvent) -> Option<NotifUpdate> {
    match event {
        LinkEvent::Up => Some(NotifUpdate::Up),
        LinkEvent::Down => Some(NotifUpdate::Down),
        LinkEvent::Stale => Some(NotifUpdate::Stale),
        LinkEvent::Signal(msg) => classify(msg),
    }
}

/// What one of the daemon's signals says; `None` for one that is not on
/// either of its interfaces, is unknown, or is malformed (already logged).
/// The link has checked who sent it.
fn classify(msg: &zbus::message::Message) -> Option<NotifUpdate> {
    let header = msg.header();
    let iface = header.interface().map(|i| i.as_str().to_string());
    let member = header.member().map(|m| m.as_str().to_string());
    if !matches!(iface.as_deref(), Some(STANDARD_IFACE | ICEDTEA_IFACE)) {
        tracing::warn!(?iface, "dropping signal from unexpected interface");
        return None;
    }
    let body = msg.body();
    match member.as_deref() {
        Some(NOTIFICATION_ADDED_MEMBER) => decode_id(&body).map(NotifUpdate::Added),
        Some(NOTIFICATION_CLOSED_MEMBER) => decode_closed(&body),
        // `NotificationRemoved` is ambiguous on the wire: a real close
        // carries its reason, while DND suppression always carries
        // `Undefined` (see `service.rs`'s `Change::Suppressed` comment).
        // Decode accordingly so a suppression hides the popup but keeps the
        // center entry.
        Some(NOTIFICATION_REMOVED_MEMBER) => decode_removed(&body),
        Some(ACTION_INVOKED_MEMBER) => {
            decode_action(&body).map(|(id, key)| NotifUpdate::ActionInvoked { id, key })
        }
        Some(DND_CHANGED_MEMBER) => decode_bool(&body).map(NotifUpdate::DndChanged),
        // The rule admits every signal the daemon emits on this path: an
        // unknown member is either a daemon addition we should handle or a
        // mis-pinned constant — either way it must be visible, never
        // silently discarded.
        _ => {
            tracing::warn!(?member, ?iface, "unknown notification signal; dropping");
            None
        }
    }
}

/// The one warn-and-drop arm behind every signal decoder: a daemon payload
/// change must be visible in the logs (the member-name pin tests stay green
/// through a payload change), never a silent delivery stop.
fn decode_failed<T>(member: &str, err: impl std::fmt::Debug) -> Option<T> {
    tracing::warn!(?err, member, "signal body decode failed; dropping");
    None
}

/// The notification spec's reason code for a card whose deadline passed.
const REASON_EXPIRED: u32 = 1;

/// Standard `NotificationClosed(id, reason_code)`: any close drops the card;
/// only an expiry is told apart (see [`NotifUpdate::Expired`]).
fn decode_closed(body: &zbus::message::Body) -> Option<NotifUpdate> {
    match body.deserialize::<(u32, u32)>() {
        Ok((id, REASON_EXPIRED)) => Some(NotifUpdate::Expired(id)),
        Ok((id, _)) => Some(NotifUpdate::Removed(id)),
        Err(err) => decode_failed(NOTIFICATION_CLOSED_MEMBER, err),
    }
}

/// Icedtea `NotificationRemoved(id, reason)`: `Undefined` means DND
/// suppression (hidden, not closed), anything else a real close.
fn decode_removed(body: &zbus::message::Body) -> Option<NotifUpdate> {
    match body.deserialize::<(u32, CloseReason)>() {
        Ok((id, CloseReason::Undefined)) => Some(NotifUpdate::Suppressed(id)),
        Ok((id, CloseReason::Expired)) => Some(NotifUpdate::Expired(id)),
        Ok((id, _)) => Some(NotifUpdate::Removed(id)),
        Err(err) => decode_failed(NOTIFICATION_REMOVED_MEMBER, err),
    }
}

/// Standard `ActionInvoked(id, key)`.
fn decode_action(body: &zbus::message::Body) -> Option<(u32, String)> {
    match body.deserialize::<(u32, String)>() {
        Ok(v) => Some(v),
        Err(err) => decode_failed(ACTION_INVOKED_MEMBER, err),
    }
}

/// `emit_signal` bodies for id-only signals arrive as a 1-tuple struct;
/// accept that form (falling back to a bare value so an emitter-side shape
/// change degrades to a dropped signal, never a panic on this thread). One
/// macro stamps out every single-value decoder; the warn-and-drop policy
/// lives in [`decode_failed`], shared with the tuple decoders.
macro_rules! decode_single {
    ($name:ident, $ty:ty, $member:expr) => {
        fn $name(body: &zbus::message::Body) -> Option<$ty> {
            if let Ok((v,)) = body.deserialize::<($ty,)>() {
                return Some(v);
            }
            match body.deserialize::<$ty>() {
                Ok(v) => Some(v),
                Err(err) => decode_failed($member, err),
            }
        }
    };
}
decode_single!(decode_id, u32, NOTIFICATION_ADDED_MEMBER);
decode_single!(decode_bool, bool, DND_CHANGED_MEMBER);

/// The notification daemon could not be read (already logged).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unreachable;

/// The notification command surface — abstracted so a test can inject a
/// recording mock in place of the real D-Bus proxy.
///
/// Every method takes ids/keys as plain arguments crossing D-Bus directly;
/// nothing here ever builds an argv (B1 hardening rationale applies).
///
/// Reads return `None` when the bus is unreachable — deliberately distinct
/// from an empty `Vec` / `false`, so the caller retains its last-known model
/// instead of reconciling against a phantom empty set (a transient bus error
/// must not wipe the stack or flip DND off).
pub trait NotifierCommands {
    /// Everything the stack is seeded from, as of one moment.
    ///
    /// # Errors
    /// [`Unreachable`] when it could not be read; worth another try.
    fn get_state(&self) -> Result<Snapshot, Unreachable>;
    fn get_active(&self) -> Option<Vec<Notification>>;
    fn get_history(&self) -> Option<Vec<Notification>>;
    fn invoke_action(&self, id: u32, key: &str);
    fn close_notification(&self, id: u32);
    /// Close `id` as the user's dismissal (reason 2), not a call's (3).
    fn dismiss(&self, id: u32);
    /// Ask the daemon not to expire `id` (`hold`), or to start its timeout
    /// afresh. A daemon without the method goes on expiring cards by its own
    /// clock.
    fn hold_expiry(&self, id: u32, hold: bool);
    /// One active notification; `Ok(None)` when it is gone or suppressed.
    ///
    /// # Errors
    /// [`Unreachable`] when the daemon could not be read, which says nothing
    /// about the card.
    fn get_notification(&self, id: u32) -> Result<Option<Notification>, Unreachable>;
    fn get_dnd(&self) -> Option<bool>;
    fn set_dnd(&self, on: bool);
}

/// A shared handle commands through to what it shares: lets one recorder
/// (a test's [`MockNotifier`]) serve the stack and the thread that resolves
/// its cards at once.
impl<T: NotifierCommands + ?Sized> NotifierCommands for Arc<T> {
    fn get_state(&self) -> Result<Snapshot, Unreachable> {
        (**self).get_state()
    }
    fn get_active(&self) -> Option<Vec<Notification>> {
        (**self).get_active()
    }
    fn get_history(&self) -> Option<Vec<Notification>> {
        (**self).get_history()
    }
    fn invoke_action(&self, id: u32, key: &str) {
        (**self).invoke_action(id, key);
    }
    fn close_notification(&self, id: u32) {
        (**self).close_notification(id);
    }
    fn dismiss(&self, id: u32) {
        (**self).dismiss(id);
    }
    fn hold_expiry(&self, id: u32, hold: bool) {
        (**self).hold_expiry(id, hold);
    }
    fn get_notification(&self, id: u32) -> Result<Option<Notification>, Unreachable> {
        (**self).get_notification(id)
    }
    fn get_dnd(&self) -> Option<bool> {
        (**self).get_dnd()
    }
    fn set_dnd(&self, on: bool) {
        (**self).set_dnd(on);
    }
}

/// Talks to the daemon over its [`BusLink`].
///
/// Commands (`invoke_action`, `dismiss`, `hold_expiry`, …) never block their
/// caller, the shell's loop thread: the link queues them, in order.
///
/// Reads (`get_state`, `get_notification`, …) do block, first for the
/// commands issued before them ([`BusLink::read`]). They belong on a worker
/// thread, never the loop thread.
///
/// Every failure collapses to a default (logged), never a panic on a foreign
/// thread.
pub struct NotifierProxy {
    link: BusLink,
}

impl NotifierProxy {
    /// A proxy for the daemon on `bus`, which sends every [`NotifUpdate`] to
    /// `tx` once connected ([`NotifierProxy::connect`]), and connects again
    /// until the receiver has gone.
    #[must_use]
    pub fn new(bus: Bus, tx: Sender<NotifUpdate>) -> Self {
        let service = Service {
            name: NOTIF_BUS_NAME,
            path: NOTIF_PATH,
        };
        let sink = move |event| match update_for(&event) {
            Some(update) => tx.send(update).is_ok(),
            None => true,
        };
        NotifierProxy {
            link: BusLink::new(bus, service, sink),
        }
    }

    /// Start connecting; see [`BusLink::connect`].
    ///
    /// # Errors
    /// When the link's thread cannot be started.
    pub fn connect(&self) -> std::io::Result<()> {
        self.link.connect()
    }

    /// One read-warn-`None` helper behind every plain read, so the
    /// "unreachable, retain last-known" policy lives in exactly one place.
    fn read<T>(&self, member: &str) -> Option<T>
    where
        T: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
    {
        self.link
            .read(ICEDTEA_IFACE, member, &())
            .map_err(|err| tracing::warn!(?err, member, "a read failed"))
            .ok()
    }

    /// Call one method of the extension interface, without waiting for it.
    fn fire<B>(&self, member: &'static str, body: B)
    where
        B: serde::Serialize + zbus::zvariant::DynamicType + Send + 'static,
    {
        self.link.command(member, move |daemon: &Line| {
            daemon.call(ICEDTEA_IFACE, member, &body).map(drop)
        });
    }

    /// [`NotifierCommands::get_state`] from a daemon without `GetState`. It
    /// has only one read for each part, so the parts are of one moment only
    /// if DND was not toggled in between; if it was, this is a failed read
    /// like any other. Such a daemon cannot say what DND hides, and has no
    /// holds.
    fn state_in_parts(&self) -> Result<Snapshot, Unreachable> {
        let dnd = self.get_dnd().ok_or(Unreachable)?;
        let active = self.get_active().ok_or(Unreachable)?;
        if self.get_dnd() != Some(dnd) {
            return Err(Unreachable);
        }
        Ok(Snapshot {
            dnd,
            active,
            hidden: None,
            held: Vec::new(),
        })
    }
}

impl NotifierCommands for NotifierProxy {
    // zbus's #[interface] exposes Rust methods in PascalCase, so the wire
    // members are GetState/GetActive/... .
    //
    // `GetState`, `GetNotification`, `Dismiss` and `HoldExpiry` are newer than
    // the daemon may be: it is long-lived, so after an upgrade the old binary
    // can still own the name. The first three fall back to what such a daemon
    // has. The last has no equivalent there: cards expire by the daemon's
    // clock alone.
    fn get_state(&self) -> Result<Snapshot, Unreachable> {
        match self.link.read(ICEDTEA_IFACE, GET_STATE_MEMBER, &()) {
            Ok((dnd, active, hidden, held)) => Ok(Snapshot {
                dnd,
                active,
                hidden: Some(hidden),
                held,
            }),
            Err(err) if is_unknown_method(&err) => self.state_in_parts(),
            Err(err) => {
                tracing::warn!(?err, "GetState failed");
                Err(Unreachable)
            }
        }
    }
    fn get_active(&self) -> Option<Vec<Notification>> {
        self.read(GET_ACTIVE_MEMBER)
    }
    fn get_history(&self) -> Option<Vec<Notification>> {
        self.read(GET_HISTORY_MEMBER)
    }
    fn invoke_action(&self, id: u32, key: &str) {
        self.fire(INVOKE_ACTION_MEMBER, (id, key.to_owned()));
    }
    // `CloseNotification` lives on the *standard* interface, not the icedtea
    // extension one — same bus name and object path, different interface.
    fn close_notification(&self, id: u32) {
        self.link
            .command(CLOSE_NOTIFICATION_MEMBER, move |daemon| close(daemon, id));
    }
    fn dismiss(&self, id: u32) {
        self.link.command(DISMISS_MEMBER, move |daemon| {
            match daemon.call(ICEDTEA_IFACE, DISMISS_MEMBER, &(id,)) {
                Err(err) if is_unknown_method(&err) => close(daemon, id),
                done => done.map(drop),
            }
        });
    }
    fn get_notification(&self, id: u32) -> Result<Option<Notification>, Unreachable> {
        // One card, never a list's worth.
        let cards: Vec<Notification> =
            match self
                .link
                .read(ICEDTEA_IFACE, GET_NOTIFICATION_MEMBER, &(id,))
            {
                Ok(cards) => cards,
                Err(err) if is_unknown_method(&err) => self.get_active().ok_or(Unreachable)?,
                Err(err) => {
                    tracing::warn!(?err, "GetNotification failed");
                    return Err(Unreachable);
                }
            };
        Ok(cards.into_iter().find(|n| n.id == id))
    }
    fn hold_expiry(&self, id: u32, hold: bool) {
        self.link.command(HOLD_EXPIRY_MEMBER, move |daemon| {
            match daemon.call(ICEDTEA_IFACE, HOLD_EXPIRY_MEMBER, &(id, hold)) {
                Err(err) if is_unknown_method(&err) => Ok(()),
                done => done.map(drop),
            }
        });
    }
    fn get_dnd(&self) -> Option<bool> {
        self.read(GET_DND_MEMBER)
    }
    fn set_dnd(&self, on: bool) {
        self.fire(SET_DND_MEMBER, (on,));
    }
}

/// The standard interface's close, a call's (reason 3).
fn close(daemon: &Line, id: u32) -> zbus::Result<()> {
    daemon
        .call(STANDARD_IFACE, CLOSE_NOTIFICATION_MEMBER, &(id,))
        .map(drop)
}

/// A recording [`NotifierCommands`] for tests: stubbed reads, recorded
/// writes. Lock failures (a poisoned mutex) degrade to defaults/ignored
/// writes — never a panic, even on a foreign thread.
#[derive(Debug, Default)]
pub struct MockNotifier {
    active: Mutex<Vec<Notification>>,
    history: Mutex<Vec<Notification>>,
    dnd: Mutex<bool>,
    invoked: Mutex<Vec<(u32, String)>>,
    closed: Mutex<Vec<u32>>,
    dismissed: Mutex<Vec<u32>>,
    holds: Mutex<Vec<(u32, bool)>>,
    held: Mutex<BTreeSet<u32>>,
    suppressed: Mutex<Option<Vec<(u32, u64)>>>,
    dnd_sets: Mutex<Vec<bool>>,
}

impl MockNotifier {
    pub fn with_active(active: Vec<Notification>) -> Self {
        MockNotifier {
            active: Mutex::new(active),
            ..MockNotifier::default()
        }
    }

    /// Replace what `get_active` answers: the daemon's live set changing
    /// under a running stack.
    pub fn set_active(&self, active: Vec<Notification>) {
        if let Ok(mut guard) = self.active.lock() {
            *guard = active;
        }
    }

    pub fn invoked(&self) -> Vec<(u32, String)> {
        snapshot(&self.invoked)
    }

    pub fn closed(&self) -> Vec<u32> {
        snapshot(&self.closed)
    }

    pub fn dismissed(&self) -> Vec<u32> {
        snapshot(&self.dismissed)
    }

    /// Every `hold_expiry` call, in order.
    pub fn holds(&self) -> Vec<(u32, bool)> {
        snapshot(&self.holds)
    }

    /// Forget every hold, as a daemon that restarted has.
    pub fn forget_holds(&self) {
        if let Ok(mut held) = self.held.lock() {
            held.clear();
        }
    }

    /// The cards `get_state` says DND hides (`None`, an older daemon, by
    /// default).
    pub fn set_suppressed(&self, hidden: Option<Vec<(u32, u64)>>) {
        if let Ok(mut guard) = self.suppressed.lock() {
            *guard = hidden;
        }
    }

    /// Every `set_dnd` argument in order (the last is the current intent).
    pub fn dnd_sets(&self) -> Vec<bool> {
        snapshot(&self.dnd_sets)
    }

    pub fn dnd(&self) -> bool {
        snapshot(&self.dnd)
    }
}

/// Clone a mutex-guarded stub, degrading to `Default` on poisoning — the one
/// place the mock's "never panic, even on a foreign thread" policy lives, so
/// a policy change (e.g. logging poisoning) edits here, not six accessors.
fn snapshot<T: Clone + Default>(m: &Mutex<T>) -> T {
    m.lock().ok().map(|g| g.clone()).unwrap_or_default()
}

/// Record a write, ignoring it on poisoning (same policy as [`snapshot`]).
fn record<T>(m: &Mutex<Vec<T>>, v: T) {
    if let Ok(mut g) = m.lock() {
        g.push(v);
    }
}

impl NotifierCommands for MockNotifier {
    fn get_state(&self) -> Result<Snapshot, Unreachable> {
        Ok(Snapshot {
            dnd: self.dnd(),
            active: snapshot(&self.active),
            hidden: snapshot(&self.suppressed),
            held: snapshot(&self.held).into_iter().collect(),
        })
    }
    fn get_active(&self) -> Option<Vec<Notification>> {
        Some(snapshot(&self.active))
    }
    fn get_history(&self) -> Option<Vec<Notification>> {
        Some(snapshot(&self.history))
    }
    fn invoke_action(&self, id: u32, key: &str) {
        record(&self.invoked, (id, key.to_string()));
    }
    fn close_notification(&self, id: u32) {
        record(&self.closed, id);
    }
    fn dismiss(&self, id: u32) {
        record(&self.dismissed, id);
    }
    fn hold_expiry(&self, id: u32, hold: bool) {
        record(&self.holds, (id, hold));
        if let Ok(mut held) = self.held.lock() {
            if hold {
                held.insert(id);
            } else {
                held.remove(&id);
            }
        }
    }
    fn get_notification(&self, id: u32) -> Result<Option<Notification>, Unreachable> {
        Ok(snapshot(&self.active).into_iter().find(|n| n.id == id))
    }
    fn get_dnd(&self) -> Option<bool> {
        Some(self.dnd())
    }
    fn set_dnd(&self, on: bool) {
        if let Ok(mut g) = self.dnd.lock() {
            *g = on;
        }
        record(&self.dnd_sets, on);
    }
}

/// What a card's popup is doing. A card starts [`Popup::Up`] (or
/// [`Popup::Hidden`], while DND holds it back); the methods of
/// [`NotifModel`] are the only transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Popup {
    /// On the stack. The view shows the newest few; the rest wait their turn
    /// there, unseen and untimed.
    Up,
    /// Off the stack for good: it timed out, was clicked away, or was pushed
    /// off by the per-app cap. Only the app notifying again (or other
    /// content under the same id) brings it back; a reseed does not.
    Away,
    /// DND hides it. `seen` is whether it was [`Popup::Away`] before, which
    /// is where it returns to when DND lifts and the daemon re-announces it.
    Hidden { seen: bool },
}

/// One live card: what it says, and everything the stack knows about its
/// popup.
#[derive(Debug)]
pub(crate) struct Card {
    pub(crate) n: Notification,
    popup: Popup,
    /// The daemon expired it while the pointer was on it: no longer live (nor
    /// in [`NotifModel::history`]), only kept on screen until the pointer
    /// leaves. A hold ([`NotifModel::holds`]) normally prevents that; it is
    /// left for a daemon without holds, and for an expiry already on its way
    /// when the pointer arrived.
    closed: bool,
    pub(crate) hovered: bool,
    /// The leave that is settling, by its generation: `hovered` still holds
    /// until it has (see `LINGER` in `notif_view.rs`).
    pub(crate) leaving: Option<u64>,
    /// The running popup timer's generation; `None` when none runs (hovered,
    /// critical, off screen, or not armed yet).
    pub(crate) timer: Option<u64>,
    /// Its decoded image, kept only while the popup is up.
    pub(crate) image: Option<DecodedPicture>,
}

impl Card {
    fn new(n: Notification, image: Option<DecodedPicture>) -> Self {
        Card {
            n,
            popup: Popup::Up,
            closed: false,
            hovered: false,
            leaving: None,
            timer: None,
            image,
        }
    }

    /// The card `n` makes, given the one its id had before, if any: the one
    /// place that decides what carries over, for a card announced on its own
    /// ([`NotifModel::arrive`]) as for one in a whole set
    /// ([`NotifModel::reseed`]).
    ///
    /// It is the same notification if it was sent at the same time (the
    /// daemon moves `created_at_ms` whenever the app notifies, and only
    /// then) and shows the same: DND lifting announces it again, and an
    /// update can cross the seed that holds it. A popup the user is done with
    /// then stays away, and one still up keeps its clock. Otherwise the app
    /// notified again, or a restarted daemon gave the id to another: it pops
    /// up afresh.
    ///
    /// Daemons before `GetState` moved the time as DND lifted too. With
    /// one of those, a popup seen before DND pops up once more after it: that
    /// cannot be told from its app sending it again, which must not be
    /// missed.
    fn succeed(was: Option<Card>, n: Notification, image: Option<DecodedPicture>) -> (Card, bool) {
        let mut card = Card::new(n, image);
        let Some(was) = was else {
            return (card, false);
        };
        let same = was.n.created_at_ms == card.n.created_at_ms && same_content(&was.n, &card.n);
        // Hover is about the node under the pointer, whatever it now says: no
        // fresh pointer-enter comes while the pointer rests on it, nor a
        // second leave after the one still settling.
        card.hovered = was.hovered;
        card.leaving = was.leaving;
        card.timer = was.timer.filter(|_| same);
        // A decode that failed this time (the file is gone, or a seed's budget
        // was spent) takes nothing from a card already showing its image.
        if same && card.image.is_none() {
            card.image = was.image.clone();
        }
        (card, same && was.seen())
    }

    /// The pointer is not on this card, or can no longer be told to be.
    fn unhover(&mut self) {
        self.hovered = false;
        self.leaving = None;
    }

    pub(crate) fn is_up(&self) -> bool {
        self.popup == Popup::Up
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }

    /// Whether the user is done with this card's popup.
    fn seen(&self) -> bool {
        matches!(self.popup, Popup::Away | Popup::Hidden { seen: true })
    }

    /// Move to `popup`. Hover, timer and image belong to a popup that is up.
    fn go(&mut self, popup: Popup) {
        self.popup = popup;
        if popup != Popup::Up {
            self.unhover();
            self.timer = None;
            self.image = None;
        }
    }
}

/// Whether two cards under one id show the same thing: everything but the
/// daemon's own bookkeeping (when it was created or expires, whether DND
/// hides it), and raw image data that is gone from one of them: the daemon
/// drops it from old cards to make room for new ones.
fn same_content(a: &Notification, b: &Notification) -> bool {
    let same_icon = match (&a.icon, &b.icon) {
        (IconSource::Pixels { .. }, IconSource::None)
        | (IconSource::None, IconSource::Pixels { .. }) => true,
        (a, b) => a == b,
    };
    a.app_name == b.app_name
        && same_icon
        && a.summary == b.summary
        && a.body == b.body
        && a.actions == b.actions
        && a.urgency == b.urgency
        && a.category == b.category
        && a.resident == b.resident
        && a.transient == b.transient
}

/// The popup stack: one [`Card`] per live notification, oldest first,
/// bounded by [`HISTORY_MAX`]. What is on the stack ([`NotifModel::visible`])
/// and what the center lists ([`NotifModel::history`]) are both read off
/// those records, so they cannot disagree.
///
/// At most [`MAX_VISIBLE_PER_APP`] popups per app are up; one pushed off by
/// newer ones stays in the center only. [`Urgency::Critical`] cards are
/// outside the cap (three chatty cards must not take an alert down) and pop
/// up even while DND is on, as in the daemon (`dnd && urgency != Critical` in
/// `store.rs`).
///
/// Closed cards leave the model; the daemon's bounded closed ring is re-read
/// via `GetHistory` by the center itself. No expiry heap anywhere: the daemon
/// owns expiry; a popup's own timeout only puts the popup away. While that
/// timeout is not running, because the card waits off screen or the pointer
/// is on it, the daemon is asked to hold its own ([`NotifModel::holds`]).
#[derive(Debug, Default)]
pub struct NotifModel {
    cards: Vec<Card>,
    dnd: bool,
    /// The ids the daemon was asked to hold. Outlives a surface, as the
    /// cards waiting for the next one stay held.
    held: BTreeSet<u32>,
}

impl NotifModel {
    /// Record an added notification, in place of any card with its id (the
    /// daemon updates in place on `replaces_id` and re-emits `Added` for the
    /// existing id). Its popup goes up, unless DND holds it back, in its
    /// place by the time it was sent: on top, as nothing is newer.
    pub fn apply_added(&mut self, n: Notification) {
        self.arrive(n, None);
    }

    /// [`NotifModel::apply_added`], with the card's decoded image.
    ///
    /// The daemon announces a card as its app sends it, and once more when DND
    /// that hid it lifts; [`Card::succeed`] tells the two apart.
    pub(crate) fn arrive(&mut self, n: Notification, image: Option<DecodedPicture>) {
        let was = self.take(n.id);
        let (mut card, seen) = Card::succeed(was, n, image);
        card.go(self.place(card.n.urgency, seen));
        self.insert(card);
        self.bound();
    }

    /// List `card` in its place: by the time it was sent, whichever way and
    /// in whatever order cards get here. Equal times (only an old daemon has
    /// them) go in order of arrival.
    fn insert(&mut self, card: Card) {
        let at = self
            .cards
            .partition_point(|other| other.n.created_at_ms <= card.n.created_at_ms);
        self.cards.insert(at, card);
    }

    /// Where a listed card's popup belongs, given whether the user is done
    /// with it.
    fn place(&self, urgency: Urgency, seen: bool) -> Popup {
        if self.dnd && urgency != Urgency::Critical {
            Popup::Hidden { seen }
        } else if seen {
            Popup::Away
        } else {
            Popup::Up
        }
    }

    /// The daemon closed a card: it is gone from the stack and the center.
    pub fn apply_closed(&mut self, id: u32) {
        self.take(id);
    }

    /// The daemon closed a card because its deadline passed: gone, as with
    /// [`NotifModel::apply_closed`], but one under the pointer is being read,
    /// and stays on screen until the pointer leaves it.
    pub(crate) fn apply_expired(&mut self, id: u32) {
        // A second announcement of the same close (the daemon sends one per
        // interface) finds the card lingering already, and changes nothing.
        match self.card_mut(id).filter(|card| card.is_up()) {
            Some(card) if card.hovered || card.closed => card.closed = true,
            _ => self.apply_closed(id),
        }
    }

    /// Hide a DND-suppressed card's popup without closing it: the center
    /// entry survives. It rejoins via `Added` when DND lifts.
    pub fn apply_suppressed(&mut self, id: u32) {
        if let Some(card) = self.card_mut(id) {
            let seen = card.seen();
            card.go(Popup::Hidden { seen });
        }
        self.drop_closed();
    }

    /// Take a card's popup off the stack because its time is up (or it was
    /// clicked away), without closing it: the notification stays live, and in
    /// the center.
    pub(crate) fn put_away(&mut self, id: u32) {
        if let Some(card) = self.card_mut(id).filter(|card| card.is_up()) {
            card.go(Popup::Away);
        }
        self.drop_closed();
    }

    /// The pointer has left a card and not come back. One that only the
    /// pointer kept on screen goes: the daemon closed it, or its app has
    /// newer popups enough.
    pub(crate) fn pointer_left(&mut self, id: u32) {
        let past_cap = self.past_cap(id);
        let Some(card) = self.card_mut(id) else {
            return;
        };
        card.unhover();
        if card.closed || past_cap {
            self.put_away(id);
        }
    }

    /// Take over the daemon's state as of one moment, each active card with
    /// its decoded image. All of it at once: DND says what the cards missing
    /// from the active set are (hidden, or gone), and `hidden` which.
    pub(crate) fn seed(
        &mut self,
        dnd: bool,
        active: Vec<(Notification, Option<DecodedPicture>)>,
        hidden: Option<&[(u32, u64)]>,
    ) {
        self.dnd = dnd;
        self.reseed(active);
        if let Some(hidden) = hidden {
            self.still_hidden(hidden);
        }
    }

    /// Replace the active set alone: the cards become what it lists, oldest
    /// first.
    pub fn apply_snapshot(&mut self, active: Vec<Notification>) {
        self.reseed(active.into_iter().map(|n| (n, None)).collect());
    }

    /// [`NotifModel::apply_snapshot`], with each card's decoded image.
    ///
    /// What a card already here carries over is [`Card::succeed`]'s to say. A
    /// card the set lacks is gone, with two exceptions: while DND is on the
    /// set leaves out the cards it hides, so those are kept, hidden; and one
    /// lingering under the pointer stays.
    ///
    /// The set comes in the order its ids were first given out; a card its
    /// app has updated since is as new as the update.
    pub(crate) fn reseed(&mut self, mut active: Vec<(Notification, Option<DecodedPicture>)>) {
        active.sort_by_key(|(n, _)| n.created_at_ms);
        // Bound the daemon-supplied set before anything is built from it.
        let skip = active.len().saturating_sub(HISTORY_MAX);
        let mut before = std::mem::take(&mut self.cards);
        for (n, image) in active.into_iter().skip(skip) {
            let was = before
                .iter()
                .position(|card| card.n.id == n.id)
                .map(|at| before.remove(at));
            // A duplicate id in the set: the later one stands.
            self.take(n.id);
            let (mut card, seen) = Card::succeed(was, n, image);
            card.go(self.place(card.n.urgency, seen));
            self.insert(card);
        }
        for mut card in before {
            if !card.closed {
                if !self.dnd || card.n.urgency == Urgency::Critical {
                    continue;
                }
                let seen = card.seen();
                card.go(Popup::Hidden { seen });
            }
            self.insert(card);
        }
        self.bound();
    }

    /// The daemon's own list of the cards DND hides, as `(id,
    /// created_at_ms)`: a hidden card it lacks was closed (or replaced) while
    /// no one was listening, and goes.
    fn still_hidden(&mut self, hidden: &[(u32, u64)]) {
        self.cards.retain(|card| {
            !matches!(card.popup, Popup::Hidden { .. })
                || hidden.contains(&(card.n.id, card.n.created_at_ms))
        });
    }

    /// What to tell the daemon so that it holds the expiry of exactly the
    /// cards whose popup is up but whose own clock is stopped: those past
    /// the `shown` on screen, not seen yet, and the one under the pointer.
    /// As `(id, hold)`, releases first.
    ///
    /// `confirmed` is, right after a seed, what the daemon said it holds. That
    /// need not be what it was asked to: a call may have been lost, or the
    /// daemon may be another one by now. Nor is it the last word: calls made
    /// since the seed was read are not in it. So only a hold both agree on is
    /// taken as standing, and one either knows of is let go of when it is no
    /// longer wanted. A call too many changes nothing in the daemon.
    pub(crate) fn holds(&mut self, shown: usize, confirmed: Option<&[u32]>) -> Vec<(u32, bool)> {
        let wanted: BTreeSet<u32> = self
            .up()
            .enumerate()
            .filter(|(at, card)| !card.closed && (card.hovered || *at >= shown))
            .map(|(_, card)| card.n.id)
            .collect();
        let asked = std::mem::replace(&mut self.held, wanted.clone());
        let said = confirmed.map_or_else(|| asked.clone(), |ids| ids.iter().copied().collect());
        let releases = asked.union(&said).filter(|id| !wanted.contains(id));
        let holds = wanted
            .iter()
            .filter(|id| !(asked.contains(id) && said.contains(id)));
        releases
            .map(|id| (*id, false))
            .chain(holds.map(|id| (*id, true)))
            .collect()
    }

    /// Whether `id` is up only because the pointer kept [`NotifModel::bound`]
    /// from putting it away: its app has [`MAX_VISIBLE_PER_APP`] newer popups
    /// up.
    pub(crate) fn past_cap(&self, id: u32) -> bool {
        let Some(card) = self.card(id).filter(|card| card.is_up()) else {
            return false;
        };
        card.n.urgency != Urgency::Critical
            && self
                .up()
                .take_while(|newer| newer.n.id != id)
                .filter(|newer| {
                    newer.n.urgency != Urgency::Critical && newer.n.app_name == card.n.app_name
                })
                .count()
                >= MAX_VISIBLE_PER_APP
    }

    /// Mirror the daemon's DND flag (driven by `get_dnd` / `DndChanged`).
    /// Flag-only: removals for newly-suppressed cards arrive as `Suppressed`
    /// updates (→ [`NotifModel::apply_suppressed`]), so clearing here would
    /// double-handle the same transition.
    pub fn set_dnd(&mut self, on: bool) {
        self.dnd = on;
    }

    /// The popups that are up, newest first.
    #[must_use]
    pub fn visible(&self) -> Vec<&Notification> {
        self.up().map(|card| &card.n).collect()
    }

    /// Every live card, oldest first: what the center lists.
    #[must_use]
    pub fn history(&self) -> Vec<&Notification> {
        self.cards
            .iter()
            .filter(|card| !card.closed)
            .map(|card| &card.n)
            .collect()
    }

    #[must_use]
    pub fn dnd(&self) -> bool {
        self.dnd
    }

    /// The cards whose popups are up, newest first.
    pub(crate) fn up(&self) -> impl Iterator<Item = &Card> {
        self.cards.iter().rev().filter(|card| card.is_up())
    }

    pub(crate) fn card(&self, id: u32) -> Option<&Card> {
        self.cards.iter().find(|card| card.n.id == id)
    }

    pub(crate) fn card_mut(&mut self, id: u32) -> Option<&mut Card> {
        self.cards.iter_mut().find(|card| card.n.id == id)
    }

    fn take(&mut self, id: u32) -> Option<Card> {
        let at = self.cards.iter().position(|card| card.n.id == id)?;
        Some(self.cards.remove(at))
    }

    /// Only the newest `shown` popups are on screen. One past them has no
    /// node, so no pointer-leave will ever arrive for it and its clock must
    /// not run unseen: it loses both, and starts afresh when it comes back.
    pub(crate) fn settle(&mut self, shown: usize) {
        let off_screen = self
            .cards
            .iter_mut()
            .rev()
            .filter(|card| card.is_up())
            .skip(shown);
        let mut unhovered = Vec::new();
        for card in off_screen {
            if card.hovered {
                unhovered.push(card.n.id);
            }
            card.unhover();
            card.timer = None;
            if card.closed {
                card.go(Popup::Away);
            }
        }
        // The pointer no longer keeps a card past its app's cap.
        for id in unhovered {
            if self.past_cap(id) {
                self.put_away(id);
            }
        }
        self.drop_closed();
    }

    /// The surface showing this stack ends: no card is under the pointer any
    /// more, so [`NotifModel::holds`] lets go of the ones it held for that.
    /// Those still waiting to show stay held, for the next surface.
    pub(crate) fn pointer_gone(&mut self) {
        for card in &mut self.cards {
            card.unhover();
        }
    }

    /// The surface showing this stack ended; its successor seeds afresh. What
    /// was up pops up again with that seed, and what was put away or hidden
    /// must be remembered, or it would too.
    pub(crate) fn surface_ended(&mut self) {
        self.cards.retain(|card| !card.is_up());
    }

    /// Enforce both bounds: [`HISTORY_MAX`] cards (oldest dropped first,
    /// popup and all) and [`MAX_VISIBLE_PER_APP`] popups per app. A card
    /// under the pointer is being read and stays past its cap; it goes soon
    /// after the pointer does ([`NotifModel::past_cap`]).
    fn bound(&mut self) {
        let over = self.cards.len().saturating_sub(HISTORY_MAX);
        self.cards.drain(..over);
        let mut counts = std::collections::HashMap::<&str, usize>::new();
        let mut pushed_off = Vec::new();
        for (at, card) in self.cards.iter().enumerate().rev() {
            if !card.is_up() || card.n.urgency == Urgency::Critical {
                continue;
            }
            let count = counts.entry(&card.n.app_name).or_default();
            *count += 1;
            if *count > MAX_VISIBLE_PER_APP && !card.hovered {
                pushed_off.push(at);
            }
        }
        for at in pushed_off {
            self.cards[at].go(Popup::Away);
        }
        self.drop_closed();
    }

    /// A closed card exists only as a popup still up.
    fn drop_closed(&mut self) {
        self.cards.retain(|card| !card.closed || card.is_up());
    }
}

/// Build a minimal `Notification` for tests. `pub` (but hidden) rather than
/// `#[cfg(test)]` so integration tests (`shell/tests/notif.rs`) share the
/// single canonical factory instead of duplicating the 13-field literal —
/// `contract::Notification` keeps evolving, and two lockstep literals would
/// silently diverge.
#[doc(hidden)]
pub fn mk_test_notification(app: &str, id: u32) -> Notification {
    Notification {
        id,
        app_name: app.into(),
        icon: IconSource::None,
        summary: format!("summary {id}"),
        body: "body".into(),
        actions: vec![NotificationAction {
            key: "default".into(),
            label: "Open".into(),
        }],
        urgency: Urgency::Normal,
        category: None,
        resident: false,
        transient: false,
        created_at_ms: 0,
        expire_at_ms: None,
        suppressed: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(app: &str, id: u32) -> Notification {
        mk_test_notification(app, id)
    }

    /// The daemon's own store, and a stack fed each change as the daemon
    /// signals it, next to one that is given the whole set after each (as a
    /// reconnect would): whatever happens, both show the same cards.
    ///
    /// Mutation check: have `arrive` push its card on top, or not go through
    /// `Card::succeed`.
    #[test]
    fn a_stack_told_of_each_change_shows_what_a_reseeded_one_does() {
        use icedtea_notifications::store::Store;
        for seed in 1..=300u64 {
            let mut random = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut pick = |below: u64| {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                random % below
            };
            let mut store = Store::new(HISTORY_MAX);
            let (mut told, mut reseeded) = (NotifModel::default(), NotifModel::default());
            let mut now = 1_000;
            let mut log = Vec::new();
            for _ in 0..60 {
                // Often no time at all passes, and now and then the clock is
                // set back.
                now = match pick(10) {
                    0..4 => now,
                    9 => now - 5,
                    _ => now + pick(50),
                };
                let live = store.live_ids();
                let one = (!live.is_empty()).then(|| live[pick(live.len() as u64) as usize]);
                match (pick(10), one) {
                    (0..5, _) => {
                        let replaces = one.filter(|_| pick(2) == 0).unwrap_or(0);
                        let was_visible = store.is_visible(replaces);
                        let urgency = match pick(5) {
                            0 => Urgency::Critical,
                            _ => Urgency::Normal,
                        };
                        let (id, suppressed, _) = store.notify(
                            ["chat", "mail"][pick(2) as usize].into(),
                            replaces,
                            IconSource::None,
                            // Mostly the same words again.
                            ["same", "same", "other"][pick(3) as usize].into(),
                            String::new(),
                            Vec::new(),
                            urgency,
                            None,
                            false,
                            false,
                            0,
                            now,
                        );
                        log.push(format!("notify {id} (for {replaces}) {urgency:?}"));
                        if !suppressed {
                            told.apply_added(store.active_one(id).expect("live"));
                        } else if was_visible {
                            told.apply_suppressed(id);
                        }
                    }
                    (5, Some(id)) => {
                        log.push(format!("close {id}"));
                        store.close(id, CloseReason::Dismissed);
                        told.apply_closed(id);
                    }
                    (6 | 7, _) => {
                        // A popup's own time runs out, on both.
                        let up: Vec<u32> = told.visible().iter().map(|n| n.id).collect();
                        if !up.is_empty() {
                            let id = up[pick(up.len() as u64) as usize];
                            log.push(format!("time out {id}"));
                            told.put_away(id);
                            reseeded.put_away(id);
                        }
                    }
                    _ => {
                        let change = store.set_dnd(!store.dnd(), now).expect("a change");
                        log.push(format!("dnd {}", change.on));
                        told.set_dnd(change.on);
                        for id in change.newly_suppressed {
                            told.apply_suppressed(id);
                        }
                        for (id, _) in change.newly_visible {
                            told.apply_added(store.active_one(id).expect("live"));
                        }
                    }
                }
                let reseed = |model: &mut NotifModel| {
                    let active = store.active().into_iter().map(|n| (n, None)).collect();
                    model.seed(store.dnd(), active, Some(&store.suppressed()));
                };
                reseed(&mut reseeded);
                assert_eq!(
                    ids(&told.visible()),
                    ids(&reseeded.visible()),
                    "seed {seed}: {log:#?}"
                );
                // One that reconnects now and then is no different.
                if pick(8) == 0 {
                    reseed(&mut told);
                }
            }
        }
    }

    #[test]
    fn added_stacks_newest_first_and_caps_per_app() {
        let mut m = NotifModel::default();
        for i in 0..5 {
            m.apply_added(mk("chat", i));
        }
        assert_eq!(m.visible().len(), 3);
        assert_eq!(m.visible()[0].id, 4);
    }

    fn critical(app: &str, id: u32) -> Notification {
        Notification {
            urgency: Urgency::Critical,
            ..mk(app, id)
        }
    }

    fn ids(cards: &[&Notification]) -> Vec<u32> {
        cards.iter().map(|n| n.id).collect()
    }

    /// Mutation check: drop the `Critical` arm of `bound` and the alert goes.
    #[test]
    fn a_critical_card_is_outside_the_per_app_cap() {
        let mut m = NotifModel::default();
        m.apply_added(critical("power", 1));
        for id in 2..=5 {
            m.apply_added(mk("power", id));
        }
        assert_eq!(ids(&m.visible()), vec![5, 4, 3, 1]);
        // Nor does it take a slot from the app's other cards.
        m.apply_snapshot(vec![
            mk("chat", 1),
            mk("chat", 2),
            mk("chat", 3),
            critical("chat", 4),
        ]);
        assert_eq!(ids(&m.visible()), vec![4, 3, 2, 1]);
    }

    /// Mutation check: have `bound` leave a pushed-off card up but unlisted
    /// (or `reseed` ignore `seen`) and 1 and 2 pop up.
    #[test]
    fn a_popup_pushed_off_by_the_cap_does_not_resurface() {
        let mut m = NotifModel::default();
        for id in 1..=5 {
            m.apply_added(mk("chat", id));
        }
        for id in 3..=5 {
            m.put_away(id);
        }
        assert!(m.visible().is_empty(), "a freed slot brings nothing back");
        m.apply_snapshot((1..=5).map(|id| mk("chat", id)).collect());
        assert!(m.visible().is_empty(), "nor does a reseed");
        assert_eq!(m.history().len(), 5, "all five stay in the center");
    }

    #[test]
    fn a_duplicate_id_in_a_snapshot_is_one_card() {
        let mut m = NotifModel::default();
        m.apply_snapshot(vec![mk("chat", 1), mk("chat", 1)]);
        assert_eq!(m.visible().len(), 1);
        m.apply_closed(1);
        assert!(m.history().is_empty());
    }

    #[test]
    fn closed_removes_from_stack_and_center() {
        let mut m = NotifModel::default();
        m.apply_added(mk("mail", 1));
        m.apply_closed(1);
        assert!(m.visible().is_empty());
        assert!(m.history().is_empty());
    }

    #[test]
    fn dnd_suppresses_popups_but_still_records_center() {
        let mut m = NotifModel::default();
        m.set_dnd(true);
        m.apply_added(mk("mail", 2));
        assert!(m.visible().is_empty());
        assert_eq!(m.history().len(), 1);
    }

    #[test]
    fn dnd_enable_keeps_existing_popups_until_suppressed_arrives() {
        let mut m = NotifModel::default();
        m.apply_added(mk("mail", 1));
        m.set_dnd(true);
        // Flag-only: the card stays until the daemon's Suppressed update.
        assert_eq!(m.visible().len(), 1);
        m.apply_suppressed(1);
        assert!(m.visible().is_empty());
        // ...but the center entry survives the suppression.
        assert_eq!(m.history().len(), 1);
    }

    #[test]
    fn critical_pops_even_while_dnd_is_on() {
        let mut m = NotifModel::default();
        m.set_dnd(true);
        let mut n = mk("alert", 9);
        n.urgency = Urgency::Critical;
        m.apply_added(n);
        assert_eq!(m.visible().len(), 1);
        // A critical re-announce after a snapshot under DND stays visible.
        let mut crit = mk("alert", 9);
        crit.urgency = Urgency::Critical;
        m.apply_snapshot(vec![crit, mk("mail", 10)]);
        assert!(m.visible().iter().any(|n| n.id == 9));
        assert!(!m.visible().iter().any(|n| n.id == 10));
    }

    #[test]
    fn re_added_same_id_replaces_in_place_instead_of_duplicating() {
        let mut m = NotifModel::default();
        m.apply_added(mk("dl", 3));
        // The daemon updates in place on `replaces_id` and re-emits Added
        // for the existing id (e.g. download progress): no second card.
        let mut updated = mk("dl", 3);
        updated.summary = "50%".into();
        m.apply_added(updated);
        assert_eq!(m.visible().len(), 1);
        assert_eq!(m.history().len(), 1);
        assert_eq!(m.visible()[0].summary, "50%");
        // A later close removes the single card, not "both at once".
        m.apply_closed(3);
        assert!(m.visible().is_empty() && m.history().is_empty());
    }

    /// The daemon source itself, read at compile time: every wire member the
    /// client uses must appear in `notifications/src/service.rs` (its
    /// `#[interface]` methods for commands, `emit_signal` calls for
    /// signals). A rename on the daemon side breaks this test instead of
    /// silently delivering nothing — the previous literal-equality asserts
    /// compared each constant to the string it was defined with and proved
    /// nothing about the daemon.
    const DAEMON_SERVICE: &str = include_str!("../../notifications/src/service.rs");

    /// Pins the query/command wire members against the daemon's
    /// `IcedteaInterface` (`fn get_active` → `GetActive`, same PascalCase
    /// rule as the compositor's `SpawnApp`): zbus derives the PascalCase
    /// member from the snake_case fn, so the fn's presence IS the pin — the
    /// quoted member string never appears in the daemon source.
    #[test]
    fn method_members_match_the_daemon_interface() {
        // Explicit wire→method table: zbus derives the PascalCase member
        // from the snake_case fn, but the test pins both spellings
        // literally rather than reimplementing the convention.
        for (member, method) in [
            (GET_ACTIVE_MEMBER, "fn get_active"),
            (GET_HISTORY_MEMBER, "fn get_history"),
            (INVOKE_ACTION_MEMBER, "fn invoke_action"),
            (GET_DND_MEMBER, "fn get_do_not_disturb"),
            (GET_NOTIFICATION_MEMBER, "fn get_notification"),
            (GET_STATE_MEMBER, "fn get_state"),
            (DISMISS_MEMBER, "fn dismiss"),
            (HOLD_EXPIRY_MEMBER, "fn hold_expiry"),
            (SET_DND_MEMBER, "fn set_do_not_disturb"),
        ] {
            assert!(
                DAEMON_SERVICE.contains(method),
                "{member} has no matching {method} in notifications/src/service.rs"
            );
        }
    }

    /// `CloseNotification` is the odd one out: it lives on the *standard*
    /// interface (`StdInterface::close_notification`), not the icedtea
    /// extension one.
    #[test]
    fn close_member_matches_the_standard_interface() {
        assert_eq!(CLOSE_NOTIFICATION_MEMBER, "CloseNotification");
        assert!(
            DAEMON_SERVICE.contains("fn close_notification"),
            "daemon lost StdInterface::close_notification"
        );
    }

    /// Pins the signal members against `service.rs`'s `emit`: the shorthand
    /// `Added`/`Closed`/`DndChanged` from the plan is NOT what crosses the
    /// bus.
    #[test]
    fn signal_members_match_the_daemon_emitter() {
        for member in [
            NOTIFICATION_ADDED_MEMBER,
            NOTIFICATION_CLOSED_MEMBER,
            NOTIFICATION_REMOVED_MEMBER,
            ACTION_INVOKED_MEMBER,
            DND_CHANGED_MEMBER,
        ] {
            assert!(
                DAEMON_SERVICE.contains(&format!("\"{member}\"")),
                "{member} is never emitted in notifications/src/service.rs"
            );
        }
    }

    #[test]
    fn overflow_beyond_the_cap_stays_in_history() {
        let mut m = NotifModel::default();
        for i in 0..5 {
            m.apply_added(mk("chat", i));
        }
        assert_eq!(m.history().len(), 5);
        assert!(m.visible().iter().all(|n| n.app_name == "chat"));
        // Newest three survive, oldest two are center-only.
        let ids: Vec<u32> = m.visible().iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![4, 3, 2]);
    }

    #[test]
    fn cap_is_per_app_not_global() {
        let mut m = NotifModel::default();
        for i in 0..3 {
            m.apply_added(mk("chat", i));
        }
        m.apply_added(mk("mail", 10));
        assert_eq!(m.visible().len(), 4);
        assert_eq!(m.visible()[0].id, 10);
    }

    #[test]
    fn snapshot_seeds_newest_first_and_respects_dnd() {
        let mut m = NotifModel::default();
        m.apply_snapshot(vec![mk("mail", 1), mk("mail", 2)]);
        assert_eq!(m.visible()[0].id, 2);

        let mut d = NotifModel::default();
        d.set_dnd(true);
        d.apply_snapshot(vec![mk("mail", 1)]);
        assert!(d.visible().is_empty());
        assert_eq!(d.history().len(), 1);
    }

    #[test]
    fn snapshot_caps_per_app_but_keeps_full_history() {
        let mut m = NotifModel::default();
        let seed: Vec<Notification> = (0..5).map(|i| mk("chat", i)).collect();
        m.apply_snapshot(seed);
        // The popup-storm guard holds on the re-seed path too: deleting
        // `enforce_cap()` from `apply_snapshot` must break this test.
        assert_eq!(m.visible().len(), 3);
        let ids: Vec<u32> = m.visible().iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![4, 3, 2]);
        assert_eq!(m.history().len(), 5);
    }

    #[test]
    fn history_never_exceeds_the_daemon_ring_bound() {
        let mut m = NotifModel::default();
        for i in 0..(HISTORY_MAX + 50) {
            m.apply_added(mk("spam", i as u32));
        }
        assert_eq!(m.history().len(), HISTORY_MAX);
        // Oldest evicted first: the survivors are the newest cards.
        assert_eq!(m.history()[0].id, 50);
    }

    #[test]
    fn history_eviction_retires_orphaned_popups() {
        let mut m = NotifModel::default();
        for i in 0..3 {
            m.apply_added(mk("chat", i));
        }
        assert_eq!(m.visible().len(), 3);
        // A cross-app flood ages the `chat` cards out of history: their
        // popups must retire too, keeping visible a subset of history.
        for i in 0..HISTORY_MAX {
            m.apply_added(mk("mail", 1000 + i as u32));
        }
        assert_eq!(m.history().len(), HISTORY_MAX);
        assert!(!m.visible().iter().any(|n| n.app_name == "chat"));
        let live: std::collections::HashSet<u32> = m.history().iter().map(|n| n.id).collect();
        assert!(m.visible().iter().all(|n| live.contains(&n.id)));
    }

    #[test]
    fn snapshot_truncates_history_to_the_daemon_ring_bound() {
        let mut m = NotifModel::default();
        let seed: Vec<Notification> = (0..HISTORY_MAX + 50)
            .map(|i| mk("chat", i as u32))
            .collect();
        m.apply_snapshot(seed);
        // Deleting the `drain(..drop)` block (or draining the newest end)
        // must break this test: a reconnect re-seed is the balloon path.
        assert_eq!(m.history().len(), HISTORY_MAX);
        assert_eq!(m.history()[0].id, 50);

        // The oldest are those sent longest ago, wherever the set has them.
        let mut seed: Vec<Notification> = (0..=HISTORY_MAX as u32).map(|i| mk("chat", i)).collect();
        seed[0].created_at_ms = 1;
        m.apply_snapshot(seed);
        assert_eq!(m.visible()[0].id, 0);
        assert_eq!(m.history()[0].id, 2);
    }

    /// `HISTORY_MAX` mirrors the daemon's closed-ring bound by value — the
    /// coupling is deliberate (the shell's live-set history never needs more
    /// than the daemon remembers), and this pin breaks the moment the daemon
    /// bumps its ring without updating the client.
    #[test]
    fn history_bound_matches_the_daemon_ring() {
        const DAEMON_STORE: &str = include_str!("../../notifications/src/store.rs");
        assert!(
            DAEMON_STORE.contains(&format!("pub const HISTORY_MAX: usize = {HISTORY_MAX};")),
            "daemon HISTORY_MAX drifted from the client's {HISTORY_MAX}"
        );
    }

    /// The signal decoders, driven with real `Message::signal` bodies (no
    /// bus needed): the 1-tuple struct form the daemon emits, the bare-value
    /// fallback, and a malformed body that must degrade to `None` — never a
    /// panic on the worker thread. Every decoder test builds through this
    /// one helper so a bus-shape or assertion-style change edits one place.
    fn signal_msg<T>(iface: &str, member: &str, body: &T) -> zbus::message::Message
    where
        T: serde::Serialize + zbus::zvariant::Type,
    {
        zbus::message::Message::signal(NOTIF_PATH, iface, member)
            .expect("test signal builds")
            .build(body)
            .expect("test body serializes")
    }

    fn signal_body<T>(iface: &str, member: &str, body: &T) -> zbus::message::Body
    where
        T: serde::Serialize + zbus::zvariant::Type,
    {
        signal_msg(iface, member, body).body()
    }

    #[test]
    fn decode_accepts_tuple_and_bare_id_forms() {
        assert_eq!(
            decode_id(&signal_body(
                ICEDTEA_IFACE,
                NOTIFICATION_ADDED_MEMBER,
                &(7u32,)
            )),
            Some(7)
        );
        let bare = signal_body(ICEDTEA_IFACE, NOTIFICATION_ADDED_MEMBER, &7u32);
        assert_eq!(decode_id(&bare), Some(7));
        // The bare-value fallback is per-decoder: prove it for `bool` too,
        // not just `u32`.
        let bare_bool = signal_body(ICEDTEA_IFACE, DND_CHANGED_MEMBER, &true);
        assert_eq!(decode_bool(&bare_bool), Some(true));
    }

    #[test]
    fn decode_drops_malformed_bodies_without_panic() {
        let wrong_shape = signal_body(ICEDTEA_IFACE, NOTIFICATION_ADDED_MEMBER, &("not-an-id",));
        assert_eq!(decode_id(&wrong_shape), None);
        assert_eq!(decode_bool(&wrong_shape), None);
        assert_eq!(decode_closed(&wrong_shape), None);
        assert_eq!(decode_removed(&wrong_shape), None);
        assert_eq!(decode_action(&wrong_shape), None);
        // A reasoned close still decodes; an Undefined reason is suppression.
        let closed = signal_body(STANDARD_IFACE, NOTIFICATION_CLOSED_MEMBER, &(4u32, 1u32));
        assert_eq!(decode_closed(&closed), Some(NotifUpdate::Expired(4)));
        for reason in [2u32, 3, 4, 99] {
            let closed = signal_body(STANDARD_IFACE, NOTIFICATION_CLOSED_MEMBER, &(4u32, reason));
            assert_eq!(
                decode_closed(&closed),
                Some(NotifUpdate::Removed(4)),
                "reason {reason}"
            );
        }
        let suppressed = signal_body(
            ICEDTEA_IFACE,
            NOTIFICATION_REMOVED_MEMBER,
            &(5u32, CloseReason::Undefined),
        );
        assert_eq!(
            decode_removed(&suppressed),
            Some(NotifUpdate::Suppressed(5))
        );
        let really_closed = signal_body(
            ICEDTEA_IFACE,
            NOTIFICATION_REMOVED_MEMBER,
            &(6u32, CloseReason::Expired),
        );
        assert_eq!(
            decode_removed(&really_closed),
            Some(NotifUpdate::Expired(6))
        );
        let dismissed = signal_body(
            ICEDTEA_IFACE,
            NOTIFICATION_REMOVED_MEMBER,
            &(6u32, CloseReason::Dismissed),
        );
        assert_eq!(decode_removed(&dismissed), Some(NotifUpdate::Removed(6)));
        // Actions decode id+key together; a dropped key kills the click.
        let action = signal_body(
            STANDARD_IFACE,
            ACTION_INVOKED_MEMBER,
            &(7u32, "default".to_string()),
        );
        assert_eq!(decode_action(&action), Some((7, "default".to_string())));
    }

    /// What becomes of each signal, pure: every arm below drives it with
    /// `Message::signal` messages and no bus.
    /// Gutting any arm (the plan's deletion gate) must break its test.
    #[test]
    fn classify_forwards_daemon_signals() {
        let added = signal_msg(ICEDTEA_IFACE, NOTIFICATION_ADDED_MEMBER, &(7u32,));
        assert_eq!(classify(&added), Some(NotifUpdate::Added(7)));

        let suppressed = signal_msg(
            ICEDTEA_IFACE,
            NOTIFICATION_REMOVED_MEMBER,
            &(5u32, CloseReason::Undefined),
        );
        assert_eq!(classify(&suppressed), Some(NotifUpdate::Suppressed(5)));

        let closed = signal_msg(STANDARD_IFACE, NOTIFICATION_CLOSED_MEMBER, &(4u32, 2u32));
        assert_eq!(classify(&closed), Some(NotifUpdate::Removed(4)));

        // A reasoned close on the icedtea interface is a real close, not a
        // suppression: gutting the `else` arm must break this test.
        let reasoned = signal_msg(
            ICEDTEA_IFACE,
            NOTIFICATION_REMOVED_MEMBER,
            &(6u32, CloseReason::Dismissed),
        );
        assert_eq!(classify(&reasoned), Some(NotifUpdate::Removed(6)));

        let action = signal_msg(
            STANDARD_IFACE,
            ACTION_INVOKED_MEMBER,
            &(7u32, "default".to_string()),
        );
        assert_eq!(
            classify(&action),
            Some(NotifUpdate::ActionInvoked {
                id: 7,
                key: "default".to_string()
            })
        );

        let dnd = signal_msg(ICEDTEA_IFACE, DND_CHANGED_MEMBER, &(true,));
        assert_eq!(classify(&dnd), Some(NotifUpdate::DndChanged(true)));
    }

    #[test]
    fn classify_drops_what_it_does_not_know() {
        // The daemon speaks on two interfaces at this path, and no other.
        let wrong_iface = signal_msg("org.example.Evil", NOTIFICATION_ADDED_MEMBER, &(7u32,));
        assert_eq!(classify(&wrong_iface), None);
        // Unknown member from the real daemon: visible drop, not silent.
        let unknown = signal_msg(ICEDTEA_IFACE, "SomethingNew", &(7u32,));
        assert_eq!(classify(&unknown), None);
        // Malformed body on a known member: drop, never panic.
        let malformed = signal_msg(ICEDTEA_IFACE, NOTIFICATION_ADDED_MEMBER, &("x",));
        assert_eq!(classify(&malformed), None);
    }

    #[test]
    fn mock_records_writes_and_stubs_reads() {
        let mock = MockNotifier::with_active(vec![mk("mail", 7)]);
        assert_eq!(mock.get_active().expect("stubbed").len(), 1);
        mock.invoke_action(7, "default");
        mock.close_notification(7);
        mock.set_dnd(true);
        assert_eq!(mock.invoked(), vec![(7, "default".to_string())]);
        assert_eq!(mock.closed(), vec![7]);
        assert_eq!(mock.get_dnd(), Some(true));
        assert_eq!(mock.dnd_sets(), vec![true]);
    }
}
