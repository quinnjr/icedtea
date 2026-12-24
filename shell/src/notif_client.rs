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
//! `GetNotification`, `GetHistory`, `Dismiss`, `HoldExpiry`, `InvokeAction`,
//! `SetDoNotDisturb` and more; its signals are `NotificationAdded`,
//! `NotificationRemoved` and `DoNotDisturbChanged`. The constants below pin
//! the names, so a rename on the daemon side breaks the pin tests here
//! instead of silently delivering nothing. What the standard interface
//! signals on the same path (`NotificationClosed`, `ActionInvoked`) is for
//! the apps, and passed over.
//!
//! A notification is known by its [`NotificationKey`] in everything said to
//! the daemon and heard from it. A bare id names a card's place on the
//! surface (its node, the pointer over it), of which there is one per id.
//!
//! Keys and action names cross the bus only as method/signal arguments, never
//! via argv (B1 hardening rationale applies: neither ever touches a
//! command line).

use std::collections::BTreeSet;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use icedtea_contract::{
    CloseReason, Icon, MAX_NOTIFICATIONS, NOTIF_BUS_NAME, NOTIF_PATH, Notification,
    NotificationAction, NotificationKey, Urgency,
};
use icedtea_ui::icons::Palette;
use icedtea_ui::widgets::picture::DecodedPicture;

use crate::bus_link::{Bus, BusLink, LinkEvent, Service};
use crate::notif_icons::LATE_PAUSES;

/// The icedtea extension interface the commands, reads and signals live on
/// (see `notifications/src/service.rs`'s `ICEDTEA_INTERFACE`).
const ICEDTEA_IFACE: &str = "org.icedtea.Notifications";

/// Wire members for [`NotifierCommands`], kept as named constants (rather
/// than inline literals at the calls) so the unit tests below can pin them
/// against `notifications/src/service.rs`'s `#[interface]` methods.
///
/// A reminder, not a guard — the real pin is the daemon's own introspection
/// coverage: if the literals disagree, the proxy call reaches no method and
/// every command silently does nothing.
const GET_HISTORY_MEMBER: &str = "GetHistory";
const INVOKE_ACTION_MEMBER: &str = "InvokeAction";
const GET_NOTIFICATION_MEMBER: &str = "GetNotification";
const GET_STATE_MEMBER: &str = "GetState";
const DISMISS_MEMBER: &str = "Dismiss";
const HOLD_EXPIRY_MEMBER: &str = "HoldExpiry";
const SET_DND_MEMBER: &str = "SetDoNotDisturb";

/// Wire signal members, pinned for the same reason: [`classify`] goes by
/// these, so a rename on the daemon side must break a test here, not just
/// stop delivering popups.
const NOTIFICATION_ADDED_MEMBER: &str = "NotificationAdded";
const NOTIFICATION_REMOVED_MEMBER: &str = "NotificationRemoved";
const DND_CHANGED_MEMBER: &str = "DoNotDisturbChanged";

/// Max visible popups per app. Overflow never reaches the stack — it stays in
/// the daemon's history (the center's `GetHistory` view), which is the v1
/// answer to popup storms (see the design spec's risks).
pub const MAX_VISIBLE_PER_APP: usize = 3;

/// What the link to the daemon has to say. Payloads are keys only: a card's
/// contents are fetched from the daemon (`GetNotification`, off the UI
/// thread — see `notif_view::Forwarder`), so the daemon stays the source of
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
    /// `NotificationAdded(key)`: fetch the card via
    /// [`NotifierCommands::get_notification`], then
    /// [`NotifModel::apply_added`].
    Added(NotificationKey),
    /// `NotificationRemoved(key, reason)` with a real reason: the card is
    /// gone — drop it from the stack and the center list.
    Removed(NotificationKey),
    /// The same, because its deadline passed ([`CloseReason::Expired`]): it
    /// goes as with [`NotifUpdate::Removed`], except that a card under the
    /// pointer stays on screen until the pointer leaves it.
    Expired(NotificationKey),
    /// `NotificationRemoved(key, Undefined)`: DND hid the card without
    /// closing it — drop it from the stack but keep it in the center list.
    /// The card rejoins via `Added` when DND lifts (the daemon re-announces
    /// newly-visible cards), and the center re-reads `GetHistory` directly.
    Suppressed(NotificationKey),
    /// `DoNotDisturbChanged(on)`.
    DndChanged(bool),
    /// An action of this card's was not carried out, or may not have been: the
    /// daemon was not there to be told, gave no answer, or said that the card is
    /// still there. (So it is after an action of a resident one, too.) The key
    /// is the one that was clicked.
    ActionLost(NotificationKey),
    /// The daemon's answer to a click: the card is gone, by this or before it,
    /// and this is the last version there was of it. As [`NotifUpdate::Removed`],
    /// which need not come: the card can have ended while no one listened.
    Ended(NotificationKey),
}

/// The daemon's state as of one moment: what the popup stack is seeded from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub dnd: bool,
    /// What `GetActive` lists: live, and not hidden by DND.
    pub active: Vec<Notification>,
    /// The live cards DND hides.
    pub hidden: Vec<NotificationKey>,
    /// The cards whose expiry this client holds.
    pub held: Vec<NotificationKey>,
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

/// What one of the daemon's signals says; `None` for one that is not on its
/// icedtea interface, is unknown, or is malformed (logged). The link has
/// checked who sent it.
fn classify(msg: &zbus::message::Message) -> Option<NotifUpdate> {
    let header = msg.header();
    if header.interface().map(|i| i.as_str()) != Some(ICEDTEA_IFACE) {
        return None;
    }
    let body = msg.body();
    let update = match header.member().map(|m| m.as_str()) {
        Some(NOTIFICATION_ADDED_MEMBER) => body.deserialize().map(|(key,)| NotifUpdate::Added(key)),
        // DND hiding a card and a real close differ in the reason alone (see
        // `service.rs`'s `Change::Suppressed`).
        Some(NOTIFICATION_REMOVED_MEMBER) => body.deserialize().map(|(key, reason)| match reason {
            CloseReason::Undefined => NotifUpdate::Suppressed(key),
            CloseReason::Expired => NotifUpdate::Expired(key),
            _ => NotifUpdate::Removed(key),
        }),
        Some(DND_CHANGED_MEMBER) => body.deserialize().map(|(on,)| NotifUpdate::DndChanged(on)),
        // Either a daemon addition we should handle or a mis-pinned constant:
        // visible, never silently discarded.
        member => {
            tracing::warn!(?member, "unknown notification signal; dropping");
            return None;
        }
    };
    // So is a payload change, through which the name pins stay green.
    update
        .map_err(|err| tracing::warn!(?err, "signal body decode failed; dropping"))
        .ok()
}

/// Why the notification daemon could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadError {
    /// No (usable) answer; worth another try. Already logged.
    Unreachable,
    /// Whoever owns the name does not have what was asked for: another
    /// notification daemon. Asking it again gets the same answer.
    Unsupported,
}

impl From<&zbus::Error> for ReadError {
    fn from(err: &zbus::Error) -> Self {
        const UNSUPPORTED: [&str; 3] = [
            "org.freedesktop.DBus.Error.UnknownInterface",
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.UnknownObject",
        ];
        match err {
            // (Our own daemon is all there before it takes the name.)
            zbus::Error::MethodError(name, ..) if UNSUPPORTED.contains(&name.as_str()) => {
                ReadError::Unsupported
            }
            _ => ReadError::Unreachable,
        }
    }
}

/// The notification command surface — abstracted so a test can inject a
/// recording mock in place of the real D-Bus proxy.
///
/// Every method takes its arguments as plain arguments crossing D-Bus directly;
/// nothing here ever builds an argv (B1 hardening rationale applies).
///
/// A read that failed is deliberately distinct from an empty answer, so the
/// caller keeps its last-known model instead of reconciling against a phantom
/// empty set (a transient bus error must not wipe the stack or flip DND off).
/// It is a [`ReadError`], which says whether asking again can help;
/// `get_history` has only `None` for it.
pub trait NotifierCommands {
    /// Everything the stack is seeded from, as of one moment.
    ///
    /// # Errors
    /// When it could not be read.
    fn get_state(&self) -> Result<Snapshot, ReadError>;
    fn get_history(&self) -> Option<Vec<Notification>>;
    /// Invoke an action of `key`'s, for the user. One that may have come to
    /// nothing is a [`NotifUpdate::ActionLost`], one that ended the card a
    /// [`NotifUpdate::Ended`].
    fn invoke_action(&self, key: NotificationKey, action: &NotificationAction);
    /// Close `key` as the user's dismissal (reason 2), not a call's (3). The
    /// answer is a [`NotifUpdate::Ended`].
    fn dismiss(&self, key: NotificationKey);
    /// Ask the daemon not to expire `key` (`hold`), or to start its timeout
    /// afresh.
    fn hold_expiry(&self, key: NotificationKey, hold: bool);
    /// One active notification; `Ok(None)` when it is gone, replaced or
    /// suppressed.
    ///
    /// # Errors
    /// When the daemon could not be read, which says nothing about the card.
    fn get_notification(&self, key: NotificationKey) -> Result<Option<Notification>, ReadError>;
    fn set_dnd(&self, on: bool);
}

/// A shared handle commands through to what it shares: lets one recorder
/// (a test's [`MockNotifier`]) serve the stack and the thread that resolves
/// its cards at once.
impl<T: NotifierCommands + ?Sized> NotifierCommands for Arc<T> {
    fn get_state(&self) -> Result<Snapshot, ReadError> {
        (**self).get_state()
    }
    fn get_history(&self) -> Option<Vec<Notification>> {
        (**self).get_history()
    }
    fn invoke_action(&self, key: NotificationKey, action: &NotificationAction) {
        (**self).invoke_action(key, action);
    }
    fn dismiss(&self, key: NotificationKey) {
        (**self).dismiss(key);
    }
    fn hold_expiry(&self, key: NotificationKey, hold: bool) {
        (**self).hold_expiry(key, hold);
    }
    fn get_notification(&self, key: NotificationKey) -> Result<Option<Notification>, ReadError> {
        (**self).get_notification(key)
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
    updates: Sender<NotifUpdate>,
}

impl NotifierProxy {
    /// A proxy for the daemon on `bus`, which sends every [`NotifUpdate`] to
    /// `tx` once connected ([`NotifierProxy::connect`]), and connects again
    /// until the receiver has gone.
    ///
    /// # Errors
    /// As [`BusLink::new`].
    pub fn new(bus: Bus, tx: Sender<NotifUpdate>) -> std::io::Result<Self> {
        let service = Service {
            name: NOTIF_BUS_NAME,
            path: NOTIF_PATH,
        };
        let updates = tx.clone();
        let sink = move |event| match update_for(&event) {
            Some(update) => tx.send(update).is_ok(),
            None => true,
        };
        BusLink::new(bus, service, sink).map(|link| NotifierProxy { link, updates })
    }

    /// Start connecting; see [`BusLink::connect`].
    ///
    /// # Errors
    /// When the link's thread cannot be started.
    pub fn connect(&self) -> std::io::Result<()> {
        self.link.connect()
    }

    /// The one read behind them all, and its log line.
    fn read<A, T>(&self, member: &str, args: &A) -> Result<T, ReadError>
    where
        A: serde::Serialize + zbus::zvariant::DynamicType,
        T: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
    {
        self.link.read(ICEDTEA_IFACE, member, args).map_err(|err| {
            let why = ReadError::from(&err);
            if why == ReadError::Unreachable {
                tracing::warn!(?err, member, "a read failed");
            }
            why
        })
    }

    /// Call one method of the extension interface, without waiting for it.
    fn fire<B>(&self, member: &'static str, body: B)
    where
        B: serde::Serialize + zbus::zvariant::DynamicType + Send + 'static,
    {
        self.link.command(member, move |daemon| {
            daemon.call(ICEDTEA_IFACE, member, &body).map(drop)
        });
    }
}

impl NotifierCommands for NotifierProxy {
    // zbus's #[interface] exposes Rust methods in PascalCase, so the wire
    // members are GetState/GetHistory/... .
    fn get_state(&self) -> Result<Snapshot, ReadError> {
        let (dnd, active, hidden, held) = self.read(GET_STATE_MEMBER, &())?;
        Ok(Snapshot {
            dnd,
            active,
            hidden,
            held,
        })
    }
    fn get_history(&self) -> Option<Vec<Notification>> {
        self.read(GET_HISTORY_MEMBER, &()).ok()
    }
    fn invoke_action(&self, key: NotificationKey, action: &NotificationAction) {
        let (updates, body) = (self.updates.clone(), (key, action.clone()));
        let queued = self.link.command(INVOKE_ACTION_MEMBER, move |daemon| {
            let gone = daemon
                .call(ICEDTEA_IFACE, INVOKE_ACTION_MEMBER, &body)
                .and_then(|reply| reply.body().deserialize::<Vec<NotificationKey>>());
            let last = gone.as_ref().ok().and_then(|gone| gone.first().copied());
            let word = last.map_or(NotifUpdate::ActionLost(key), NotifUpdate::Ended);
            let _ = updates.send(word);
            gone.map(drop)
        });
        if !queued {
            let _ = self.updates.send(NotifUpdate::ActionLost(key));
        }
    }
    fn dismiss(&self, key: NotificationKey) {
        let updates = self.updates.clone();
        self.link.command(DISMISS_MEMBER, move |daemon| {
            let reply = daemon.call(ICEDTEA_IFACE, DISMISS_MEMBER, &(key,))?;
            let _ = updates.send(NotifUpdate::Ended(reply.body().deserialize()?));
            Ok(())
        });
    }
    fn get_notification(&self, key: NotificationKey) -> Result<Option<Notification>, ReadError> {
        let cards: Vec<Notification> = self.read(GET_NOTIFICATION_MEMBER, &(key,))?;
        Ok(cards.into_iter().next())
    }
    fn hold_expiry(&self, key: NotificationKey, hold: bool) {
        self.fire(HOLD_EXPIRY_MEMBER, (key, hold));
    }
    fn set_dnd(&self, on: bool) {
        self.fire(SET_DND_MEMBER, (on,));
    }
}

/// A recording [`NotifierCommands`] for tests: stubbed reads, recorded
/// writes. Lock failures (a poisoned mutex) degrade to defaults/ignored
/// writes — never a panic, even on a foreign thread. What was asked about a
/// card is recorded by its id alone.
#[derive(Debug, Default)]
pub struct MockNotifier {
    active: Mutex<Vec<Notification>>,
    history: Mutex<Vec<Notification>>,
    dnd: Mutex<bool>,
    invoked: Mutex<Vec<(u32, String)>>,
    dismissed: Mutex<Vec<u32>>,
    clicked: Mutex<Vec<NotificationKey>>,
    holds: Mutex<Vec<(u32, bool)>>,
    held: Mutex<BTreeSet<NotificationKey>>,
    suppressed: Mutex<Vec<NotificationKey>>,
    dnd_sets: Mutex<Vec<bool>>,
}

impl MockNotifier {
    pub fn with_active(active: Vec<Notification>) -> Self {
        MockNotifier {
            active: Mutex::new(active),
            ..MockNotifier::default()
        }
    }

    pub fn active(&self) -> Vec<Notification> {
        snapshot(&self.active)
    }

    /// Replace what the reads answer: the daemon's live set changing
    /// under a running stack.
    pub fn set_active(&self, active: Vec<Notification>) {
        if let Ok(mut guard) = self.active.lock() {
            *guard = active;
        }
    }

    pub fn invoked(&self) -> Vec<(u32, String)> {
        snapshot(&self.invoked)
    }

    pub fn dismissed(&self) -> Vec<u32> {
        snapshot(&self.dismissed)
    }

    /// The key of every `invoke_action` and `dismiss` call, in order.
    pub fn clicked(&self) -> Vec<NotificationKey> {
        snapshot(&self.clicked)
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

    /// The cards `get_state` says DND hides.
    pub fn set_suppressed(&self, hidden: Vec<NotificationKey>) {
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
    fn get_state(&self) -> Result<Snapshot, ReadError> {
        Ok(Snapshot {
            dnd: self.dnd(),
            active: snapshot(&self.active),
            hidden: snapshot(&self.suppressed),
            held: snapshot(&self.held).into_iter().collect(),
        })
    }
    fn get_history(&self) -> Option<Vec<Notification>> {
        Some(snapshot(&self.history))
    }
    fn invoke_action(&self, key: NotificationKey, action: &NotificationAction) {
        record(&self.invoked, (key.id, action.key.clone()));
        record(&self.clicked, key);
    }
    fn dismiss(&self, key: NotificationKey) {
        record(&self.dismissed, key.id);
        record(&self.clicked, key);
    }
    fn hold_expiry(&self, key: NotificationKey, hold: bool) {
        record(&self.holds, (key.id, hold));
        if let Ok(mut held) = self.held.lock() {
            if hold {
                held.insert(key);
            } else {
                held.remove(&key);
            }
        }
    }
    fn get_notification(&self, key: NotificationKey) -> Result<Option<Notification>, ReadError> {
        Ok(self.active().into_iter().find(|n| n.key == key))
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
    /// off by the per-app cap. Only the app notifying again brings it back; a
    /// reseed does not.
    Away,
    /// DND hides it. `seen` is whether it was [`Popup::Away`] before, which
    /// is where it returns to when DND lifts and the daemon re-announces it.
    Hidden { seen: bool },
    /// The user closed it, or chose an action that does (`acted`), and the
    /// daemon has yet to say so: it shows nowhere, and neither what was read of
    /// the daemon before it heard nor an update by the app brings it back. It
    /// goes with the daemon's word, or a snapshot without it. An action that
    /// was lost brings it back ([`NotifModel::action_lost`]); so does the
    /// daemon's word that the card ended with a version before this one, which
    /// is news then ([`NotifModel::apply_closed`]).
    ///
    /// `asked` is the version that was clicked, by which the daemon was asked.
    Dismissed { acted: bool, asked: NotificationKey },
}

/// One live card: what it says, and everything the stack knows about its
/// popup.
#[derive(Debug)]
pub(crate) struct Card {
    pub(crate) n: Notification,
    popup: Popup,
    /// The daemon expired it, or a snapshot lacks it, while the pointer was on
    /// it: no longer live (nor in [`NotifModel::history`]), only kept on screen
    /// until the pointer leaves. A hold ([`NotifModel::holds`]) normally keeps
    /// it from expiring, but the expiry may be on its way already when the
    /// pointer arrives.
    closed: bool,
    /// The user closed it, and DND hides a later version of it that has not been
    /// read: it cannot come back as it is here.
    outdated: bool,
    pub(crate) hovered: bool,
    /// The leave that is settling, by its generation: `hovered` still holds
    /// until it has (see `LINGER` in `notif_view.rs`).
    pub(crate) leaving: Option<u64>,
    /// The running popup timer's generation; `None` when none runs (hovered,
    /// critical, off screen, or not armed yet).
    pub(crate) timer: Option<u64>,
    /// The picture it shows, or its app's initial. Kept, as `n.icon` is, only
    /// while there is a popup to show it on.
    pub(crate) image: Option<DecodedPicture>,
    /// The output scale `n.icon` was last drawn for, whatever came of it. Until
    /// then `image` is what there was in its stead, or what the card had before
    /// its app updated it.
    drawn_for: Option<u32>,
    /// How often its icon was late, and whether it is not to be asked for again
    /// yet: that is what the pause after each time is for.
    late: usize,
    resting: bool,
    /// The number of the first version in this card's unbroken run of them: a
    /// press on any is on this card ([`NotifModel::find`]).
    since: u64,
    /// And of the first whose icon was the same as it is now, so that what comes
    /// of asking for it once does for them all ([`Card::icon_key`]).
    icon_since: u64,
}

impl Card {
    fn new(n: Notification) -> Self {
        Card {
            since: n.key.seq,
            icon_since: n.key.seq,
            n,
            popup: Popup::Up,
            closed: false,
            outdated: false,
            hovered: false,
            leaving: None,
            timer: None,
            image: None,
            drawn_for: None,
            late: 0,
            resting: false,
        }
    }

    /// The card `n` makes, given the one its id had before, if any: the one
    /// place that decides what carries over, for a card announced on its own
    /// ([`NotifModel::apply_added`]) as for one in a whole set
    /// ([`NotifModel::apply_snapshot`]).
    ///
    /// It is the same notification if it has the same key: DND lifting
    /// announces it again, and an update can cross the seed that holds it. A
    /// popup the user is done with then stays away, and one still up keeps
    /// its clock. Otherwise the app notified again, or another daemon gave
    /// the id to another app: it pops up afresh.
    fn succeed(was: Option<Card>, n: Notification) -> (Card, bool) {
        let mut card = Card::new(n);
        let Some(was) = was else {
            return (card, false);
        };
        let same = was.n.key == card.n.key;
        // Hover is about the node under the pointer, whatever it now says: no
        // fresh pointer-enter comes while the pointer rests on it, nor a
        // second leave after the one still settling.
        card.hovered = was.hovered;
        card.leaving = was.leaving;
        card.timer = was.timer.filter(|_| same);
        let seen = same && was.seen();
        // Any app may name any id: only its own update carries on. And one the
        // user closed stays closed, whatever its app does until the daemon has
        // heard. If this is not an update but another in the place of one that
        // ended, the daemon's answer says so.
        let update = card.n.key.covers(was.n.key) && was.n.app_name == card.n.app_name;
        if update && !was.closed {
            card.since = was.since;
            if was.is_dismissed() {
                card.popup = was.popup;
            }
        }
        // The same picture need not be drawn again. An update with the same one
        // keeps it until it is: else each step of a progress bar would blink.
        // Any other may be about somebody else, and starts with the initial. So
        // may one with the same file, which can have been written anew, if the
        // summary is another.
        // (One that is off the stack no longer knows its icon.)
        let file = card.n.icon.names.iter().any(|name| name.contains('/'));
        let same_icon = was.has_icon()
            && was.n.icon == card.n.icon
            && (!file || was.n.summary == card.n.summary);
        if same || (update && same_icon) {
            card.image = was.image;
            card.icon_since = was.icon_since;
            (card.late, card.resting) = (was.late, was.resting);
        }
        if same {
            card.drawn_for = was.drawn_for;
        }
        (card, seen)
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

    fn is_dismissed(&self) -> bool {
        matches!(self.popup, Popup::Dismissed { .. })
    }

    /// Whether `n.icon` is what its app sent: see [`Card::go`].
    fn has_icon(&self) -> bool {
        !matches!(self.popup, Popup::Away | Popup::Hidden { .. })
    }

    /// What its icon is asked for by: the first version that had it, so that an
    /// update with the same one does not ask anew while that is on its way.
    pub(crate) fn icon_key(&self) -> NotificationKey {
        NotificationKey {
            seq: self.icon_since,
            ..self.n.key
        }
    }

    /// Whether what was asked for by `key` is this card's icon.
    pub(crate) fn has_icon_of(&self, key: NotificationKey) -> bool {
        key.is_version_of(self.icon_since, self.n.key)
    }

    /// Whether its icon has yet to be drawn for an output of this `scale`.
    pub(crate) fn wants_icon(&self, scale: u32) -> bool {
        self.drawn_for != Some(scale) && !self.resting
    }

    /// Its icon, drawn for `scale`. If that failed where it had worked before,
    /// the picture there was stays: the file may be gone by now.
    pub(crate) fn draw(&mut self, scale: u32, image: Option<DecodedPicture>) {
        let first = self.drawn_for.replace(scale).is_none();
        if first || image.is_some() {
            self.image = image;
        }
        self.late = 0;
    }

    /// Its icon was late, and `image` is what there was in its stead. That will
    /// do where there is no picture yet, but it takes the place of none until
    /// asking has come to nothing [`LATE_PAUSES`] and once more. Then the card
    /// shows what there is, or its initial: what it had before the update was
    /// only to bridge the wait. Returns how long to wait before the card may ask
    /// again ([`Card::rested`]).
    pub(crate) fn draw_late(
        &mut self,
        scale: u32,
        image: Option<DecodedPicture>,
    ) -> Option<Duration> {
        let pause = LATE_PAUSES.get(self.late).copied();
        self.late += 1;
        self.resting = pause.is_some();
        if pause.is_none() {
            self.draw(scale, image);
        } else if self.image.is_none() {
            self.image = image;
        }
        pause
    }

    /// The pause that [`Card::draw_late`] asked for is over.
    pub(crate) fn rested(&mut self) {
        self.resting = false;
    }

    /// Whether, for all the user knows, there still is such a notification.
    pub(crate) fn is_live(&self) -> bool {
        !self.closed && !self.is_dismissed()
    }

    /// Whether the user is done with this card's popup.
    fn seen(&self) -> bool {
        matches!(self.popup, Popup::Away | Popup::Hidden { seen: true })
    }

    /// Move to `popup`. Hover and timer belong to a popup that is up, the icon
    /// to one that may be again as it is: any other comes back only as the
    /// daemon sends it anew.
    fn go(&mut self, popup: Popup) {
        self.popup = popup;
        if popup != Popup::Up {
            self.unhover();
            self.timer = None;
        }
        if !self.has_icon() {
            self.n.icon = Icon::default();
            self.image = None;
            self.drawn_for = None;
            (self.late, self.resting) = (0, false);
        }
    }
}

/// The popup stack: one [`Card`] per live notification (so one per id),
/// oldest first, bounded by [`MAX_NOTIFICATIONS`]. What is on the stack ([`NotifModel::visible`])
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
    /// The daemon the newest card is from.
    instance: u64,
    dnd: bool,
    /// What the daemon was asked to hold. Outlives a surface, as the
    /// cards waiting for the next one stay held.
    held: BTreeSet<NotificationKey>,
}

impl NotifModel {
    /// Record an added notification, in place of any card with its id (the
    /// daemon updates in place on `replaces_id` and re-emits `Added` for the
    /// existing id). Its popup goes up, unless DND holds it back, in its
    /// place by the time it was sent: on top, as nothing is newer.
    ///
    /// The daemon announces a card as its app sends it, and once more when DND
    /// that hid it lifts; [`Card::succeed`] tells the two apart.
    pub fn apply_added(&mut self, n: Notification) {
        self.instance = n.key.instance;
        let was = self.take(n.key.id);
        let (mut card, seen) = Card::succeed(was, n);
        card.go(self.place(&card, seen));
        self.insert(card);
        self.bound();
    }

    /// List `card` in its place: in the order they were sent, whichever way
    /// and in whatever order cards get here. What is left of a daemon that is
    /// gone is older than all that the one there now has sent.
    fn insert(&mut self, card: Card) {
        let sent = |card: &Card| (card.n.key.instance == self.instance, card.n.key);
        let at = self
            .cards
            .partition_point(|other| sent(other) <= sent(&card));
        self.cards.insert(at, card);
    }

    /// Where a listed card's popup belongs, given whether the user is done
    /// with it.
    fn place(&self, card: &Card, seen: bool) -> Popup {
        if card.is_dismissed() {
            card.popup
        } else if self.dnd && card.n.urgency != Urgency::Critical {
            Popup::Hidden { seen }
        } else if seen {
            Popup::Away
        } else {
            Popup::Up
        }
    }

    /// The user closed a card, which the daemon is being told: it is off the
    /// stack and out of the center at once ([`Popup::Dismissed`]).
    pub(crate) fn dismiss(&mut self, key: NotificationKey) {
        if let Some(card) = self.find(key) {
            let (acted, asked) = (false, key);
            card.go(Popup::Dismissed { acted, asked });
        }
    }

    /// The user chose an action of a card that closes with it, likewise.
    pub(crate) fn acted(&mut self, key: NotificationKey) {
        if let Some(card) = self.find(key) {
            let (acted, asked) = (true, key);
            card.go(Popup::Dismissed { acted, asked });
        }
    }

    /// The action chosen of `key` may have come to nothing, or its card is still
    /// there after it: so that is back where it was, as it is by now, for the
    /// user to see and choose again.
    pub(crate) fn action_lost(&mut self, key: NotificationKey) {
        let (acted, asked) = (true, key);
        let lost = Popup::Dismissed { acted, asked };
        if self.card(key.id).is_some_and(|card| card.popup == lost) {
            self.bring_back(key.id);
        }
    }

    /// The card `id` was not what the user closed, or is not closed. (One that
    /// is out of date comes back when DND lifts, which announces it.)
    fn bring_back(&mut self, id: u32) {
        let dnd = self.dnd;
        if self.card(id).is_some_and(|card| card.outdated) {
            self.take(id);
        }
        let Some(card) = self.card_mut(id) else {
            return;
        };
        card.popup = Popup::Up;
        if dnd && card.n.urgency != Urgency::Critical {
            card.go(Popup::Hidden { seen: false });
        }
        self.bound();
    }

    /// The cards the user closed that the daemon has not said it closed, by the
    /// version that was closed: what is under the id by now need not be the same
    /// card, which the daemon can tell. (Not
    /// those with an action: to dismiss one would tell its app that the user
    /// wanted nothing of it.)
    pub(crate) fn dismissed(&self) -> Vec<NotificationKey> {
        let asked = |card: &Card| match card.popup {
            Popup::Dismissed {
                acted: false,
                asked,
            } => Some(asked),
            _ => None,
        };
        self.cards.iter().filter_map(asked).collect()
    }

    /// The daemon closed a card, `key` being its last version: it is gone from
    /// the stack and the center.
    ///
    /// If what is here is later than that, it is another card. One taken for an
    /// update of a card the user closed was none, then, and shows.
    pub fn apply_closed(&mut self, key: NotificationKey) {
        if self.outdated_by(key).is_some() {
            self.take(key.id);
            return;
        }
        let popup = self.card(key.id).map(|card| card.popup);
        if let Some(Popup::Dismissed { asked, .. }) = popup
            && key.covers(asked)
        {
            if let Some(card) = self.card_mut(key.id) {
                card.since = key.seq + 1;
            }
            self.bring_back(key.id);
        }
    }

    /// The daemon closed a card because its deadline passed: gone, as with
    /// [`NotifModel::apply_closed`], but one under the pointer is being read,
    /// and stays on screen until the pointer leaves it.
    pub(crate) fn apply_expired(&mut self, key: NotificationKey) {
        match self.outdated_by(key) {
            Some(card) if card.is_up() && card.hovered => card.closed = true,
            _ => self.apply_closed(key),
        }
    }

    /// Hide a DND-suppressed card's popup without closing it: the center
    /// entry survives. It rejoins via `Added` when DND lifts.
    pub fn apply_suppressed(&mut self, key: NotificationKey) {
        if let Some(card) = self.outdated_by(key) {
            if card.is_dismissed() {
                // DND hides no critical card, so this is about a later version.
                card.outdated |= card.n.urgency == Urgency::Critical;
            } else {
                let seen = card.seen();
                card.go(Popup::Hidden { seen });
            }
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

    /// Take over the daemon's state as of one moment. All of it at once: DND
    /// says what the cards missing from the active set are (hidden, or gone),
    /// and `hidden` which.
    pub(crate) fn seed(
        &mut self,
        dnd: bool,
        active: Vec<Notification>,
        hidden: &[NotificationKey],
    ) {
        self.dnd = dnd;
        let listed: Vec<NotificationKey> = active.iter().map(|n| n.key).collect();
        self.apply_snapshot(active);
        // A hidden card the daemon does not list was closed, or replaced,
        // while no one was listening. One the user closed stays closed though
        // its app has updated it: that shows with the daemon's answer, or once
        // DND no longer hides it.
        self.cards.retain_mut(|card| match card.popup {
            Popup::Hidden { .. } => hidden.contains(&card.n.key),
            Popup::Dismissed { .. } => {
                let there = listed.iter().chain(hidden);
                let last = there.copied().find(|key| key.covers(card.n.key));
                card.outdated = last.is_some_and(|last| last != card.n.key);
                last.is_some()
            }
            Popup::Up | Popup::Away => true,
        });
    }

    /// Replace the active set alone: the cards become what it lists, oldest
    /// first.
    ///
    /// What a card already here carries over is [`Card::succeed`]'s to say. A
    /// card the set lacks is gone, with two exceptions: while DND is on the
    /// set leaves out the cards it hides, so those are kept, hidden; and one
    /// under the pointer stays until that leaves
    /// ([`NotifModel::apply_expired`]).
    ///
    /// The set comes in the order its ids were first given out; a card its
    /// app has updated since is as new as the update.
    pub fn apply_snapshot(&mut self, mut active: Vec<Notification>) {
        active.sort_by_key(|n| n.key);
        if let Some(newest) = active.last() {
            self.instance = newest.key.instance;
        }
        // Bound the daemon-supplied set before anything is built from it.
        let skip = active.len().saturating_sub(MAX_NOTIFICATIONS);
        let mut before = std::mem::take(&mut self.cards);
        for n in active.into_iter().skip(skip) {
            let was = before
                .iter()
                .position(|card| card.n.key.id == n.key.id)
                .map(|at| before.remove(at));
            // A duplicate id in the set: the later one stands.
            self.take(n.key.id);
            let (mut card, seen) = Card::succeed(was, n);
            card.go(self.place(&card, seen));
            self.insert(card);
        }
        for mut card in before {
            if !card.closed {
                // (An update of one the user closed can be less urgent.)
                let critical = card.n.urgency == Urgency::Critical;
                if !self.dnd || (critical && !card.is_dismissed()) {
                    if !(card.is_up() && card.hovered) {
                        continue;
                    }
                    card.closed = true;
                } else if !card.is_dismissed() {
                    let seen = card.seen();
                    card.go(Popup::Hidden { seen });
                }
            }
            self.insert(card);
        }
        self.bound();
    }

    /// What to tell the daemon so that it holds the expiry of exactly the
    /// cards whose popup is up but whose own clock is stopped: those past
    /// the `shown` on screen, not seen yet, and the one under the pointer.
    /// As `(key, hold)`, releases first.
    ///
    /// `confirmed` is, right after a seed, what the daemon said it holds. That
    /// need not be what it was asked to: a call may have been lost, or the
    /// daemon may be another one by now. Nor is it the last word: calls made
    /// since the seed was read are not in it. So only a hold both agree on is
    /// taken as standing, and one either knows of is let go of when it is no
    /// longer wanted. A call too many changes nothing in the daemon.
    pub(crate) fn holds(
        &mut self,
        shown: usize,
        confirmed: Option<&[NotificationKey]>,
    ) -> Vec<(NotificationKey, bool)> {
        let wanted: BTreeSet<NotificationKey> = self
            .up()
            .enumerate()
            .filter(|(at, card)| !card.closed && (card.hovered || *at >= shown))
            .map(|(_, card)| card.n.key)
            .collect();
        let asked = std::mem::replace(&mut self.held, wanted.clone());
        let said = confirmed.map_or_else(|| asked.clone(), |keys| keys.iter().copied().collect());
        let releases = asked.union(&said).filter(|key| !wanted.contains(key));
        let holds = wanted
            .iter()
            .filter(|key| !(asked.contains(key) && said.contains(key)));
        releases
            .map(|key| (*key, false))
            .chain(holds.map(|key| (*key, true)))
            .collect()
    }

    /// Whether `id` is up only because the pointer kept [`NotifModel::bound`]
    /// from putting it away: its app has [`MAX_VISIBLE_PER_APP`] newer popups
    /// up.
    pub(crate) fn past_cap(&self, id: u32) -> bool {
        let Some(card) = self.card(id).filter(|card| card.is_up()) else {
            return false;
        };
        let newer = self.up().take_while(|newer| newer.n.key.id != id);
        card.n.urgency != Urgency::Critical
            && Self::places(newer.filter(|newer| {
                newer.n.urgency != Urgency::Critical && newer.n.app_name == card.n.app_name
            })) >= MAX_VISIBLE_PER_APP
    }

    /// How many places `cards` take up of a limit: a closed one, which only
    /// the pointer keeps on screen, takes none.
    fn places<'a>(cards: impl Iterator<Item = &'a Card>) -> usize {
        cards.filter(|card| !card.closed).count()
    }

    /// Mirror the daemon's DND flag (driven by [`Snapshot`] and `DndChanged`).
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
            .filter(|card| card.is_live())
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

    /// The first `shown` of them, to change.
    pub(crate) fn shown_mut(&mut self, shown: usize) -> impl Iterator<Item = &mut Card> {
        let up = self.cards.iter_mut().rev().filter(|card| card.is_up());
        up.take(shown)
    }

    /// The card on the node `id`, whichever notification that shows by now.
    pub(crate) fn card(&self, id: u32) -> Option<&Card> {
        self.cards.iter().find(|card| card.n.key.id == id)
    }

    /// Have every symbolic icon in the colours of `palette`.
    pub(crate) fn recolour(&mut self, palette: &Palette) {
        for image in self.cards.iter_mut().filter_map(|card| card.image.as_mut()) {
            *image = image.in_colours(palette);
        }
    }

    pub(crate) fn card_mut(&mut self, id: u32) -> Option<&mut Card> {
        self.cards.iter_mut().find(|card| card.n.key.id == id)
    }

    /// The card `key` is a version of, as it is by now. `None` once it is gone,
    /// or its id is another's.
    pub(crate) fn find(&mut self, key: NotificationKey) -> Option<&mut Card> {
        self.card_mut(key.id)
            .filter(|card| key.is_version_of(card.since, card.n.key))
    }

    /// The card that word of `key`'s end is about: its own, or that of the
    /// notification it replaced. The latter is still here if the end came
    /// before the replacement could be read.
    fn outdated_by(&mut self, key: NotificationKey) -> Option<&mut Card> {
        self.card_mut(key.id).filter(|card| key.covers(card.n.key))
    }

    fn take(&mut self, id: u32) -> Option<Card> {
        let at = self.cards.iter().position(|card| card.n.key.id == id)?;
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
                unhovered.push(card.n.key.id);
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
    /// must be remembered, or it would too. So does what was acted on, if it is
    /// still there: word of a lost action no longer finds its card.
    pub(crate) fn surface_ended(&mut self) {
        let acted = |popup| matches!(popup, Popup::Dismissed { acted: true, .. });
        self.cards
            .retain(|card| !card.is_up() && !acted(card.popup));
        // Nor will the end of its pause reach a card that comes back.
        for card in &mut self.cards {
            card.rested();
        }
    }

    /// Enforce both bounds: [`MAX_NOTIFICATIONS`] cards (oldest dropped first,
    /// popup and all) and [`MAX_VISIBLE_PER_APP`] popups per app. A card
    /// under the pointer is being read and stays past its cap; it goes soon
    /// after the pointer does ([`NotifModel::past_cap`]).
    fn bound(&mut self) {
        let mut over = Self::places(self.cards.iter()).saturating_sub(MAX_NOTIFICATIONS);
        self.cards.retain(|card| {
            let dropped = over > 0 && !card.closed;
            over -= usize::from(dropped);
            !dropped
        });
        let pushed_off: Vec<u32> = self
            .up()
            .filter(|card| !card.hovered && self.past_cap(card.n.key.id))
            .map(|card| card.n.key.id)
            .collect();
        for id in pushed_off {
            self.put_away(id);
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
        key: test_key(id),
        app_name: app.into(),
        icon: Icon::default(),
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

/// The key of [`mk_test_notification`]'s card `id`. One "sent again" has a
/// later `seq`.
#[doc(hidden)]
#[must_use]
pub fn test_key(id: u32) -> NotificationKey {
    NotificationKey {
        id,
        ..NotificationKey::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(app: &str, id: u32) -> Notification {
        mk_test_notification(app, id)
    }

    fn k(id: u32) -> NotificationKey {
        test_key(id)
    }

    /// The daemon's own store, and a stack fed each change as the daemon
    /// signals it, next to one that is given the whole set after each (as a
    /// reconnect would): whatever happens, both show the same cards.
    ///
    /// Mutation checks: have `apply_added` push its card on top, or not go through
    /// `Card::succeed`; forget there that a card was dismissed.
    #[test]
    fn a_stack_told_of_each_change_shows_what_a_reseeded_one_does() {
        use icedtea_notifications::store::{Change, Request, Store};
        fn hear(told: &mut NotifModel, store: &Store, change: Change) {
            match change {
                Change::Added(key) => told.apply_added(store.active_one(key).expect("live")),
                Change::Closed(key, _) => told.apply_closed(key),
                Change::Suppressed(key) => told.apply_suppressed(key),
                Change::DndChanged(on) => told.set_dnd(on),
                Change::ActionInvoked(..) => {}
            }
        }
        for seed in 1..=300u64 {
            let mut random = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut pick = |below: u64| {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                random % below
            };
            let mut store = Store::with_instance(MAX_NOTIFICATIONS, 1);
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
                let live = store.live();
                let one = (!live.is_empty()).then(|| live[pick(live.len() as u64) as usize]);
                let changes = match (pick(10), one) {
                    (0..5, _) => {
                        let replaces = one.filter(|_| pick(2) == 0).map_or(0, |key| key.id);
                        let request = Request {
                            app_name: ["chat", "mail"][pick(2) as usize].into(),
                            // Mostly the same words again.
                            summary: ["same", "same", "other"][pick(3) as usize].into(),
                            urgency: match pick(5) {
                                0 => Urgency::Critical,
                                _ => Urgency::Normal,
                            },
                            ..Request::default()
                        };
                        store.notify(request, replaces, now).1
                    }
                    (5, Some(key)) => {
                        // By its app; or by the user, while what was read of
                        // the daemon before that is still on its way, or what
                        // its app or another one put there before the daemon
                        // heard.
                        let card = told.card(key.id).filter(|card| card.is_up());
                        if let Some(n) = card.map(|card| card.n.clone()) {
                            log.push(format!("dismiss {key:?}"));
                            told.dismiss(key);
                            for _ in 0..pick(3) {
                                if pick(2) == 0 {
                                    let active = store.active();
                                    told.seed(store.dnd(), active, &store.suppressed());
                                } else {
                                    told.apply_added(n.clone());
                                }
                                let shows = |cards: Vec<&Notification>| {
                                    cards.iter().any(|card| card.key == key)
                                };
                                let back = shows(told.visible()) || shows(told.history());
                                assert!(!back, "seed {seed}: {log:#?}");
                            }
                            for _ in 0..pick(3) {
                                let same = pick(3) > 0;
                                let request = Request {
                                    app_name: if same { &n.app_name } else { "bank" }.into(),
                                    ..Request::default()
                                };
                                let (_, changes) = store.notify(request, key.id, now);
                                log.push(format!("updated: {changes:?}"));
                                for change in changes {
                                    hear(&mut told, &store, change);
                                }
                            }
                            let (last, closed) = store.dismiss(key);
                            // Word of it may come before the answer, or after.
                            let answer = |told: &mut NotifModel| told.apply_closed(last);
                            if pick(2) == 0 {
                                answer(&mut told);
                            }
                            if let Some(change) = closed {
                                hear(&mut told, &store, change);
                            }
                            answer(&mut told);
                            Vec::new()
                        } else {
                            let closed = store.close(key, CloseReason::Dismissed);
                            closed.into_iter().collect()
                        }
                    }
                    (6 | 7, _) => {
                        // A popup's own time runs out, on both.
                        let up = ids(&told.visible());
                        if !up.is_empty() {
                            let id = up[pick(up.len() as u64) as usize];
                            log.push(format!("time out {id}"));
                            told.put_away(id);
                            reseeded.put_away(id);
                        }
                        Vec::new()
                    }
                    _ => store.set_dnd(!store.dnd(), now),
                };
                log.push(format!("{changes:?}"));
                for change in changes {
                    hear(&mut told, &store, change);
                }
                let reseed = |model: &mut NotifModel| {
                    model.seed(store.dnd(), store.active(), &store.suppressed());
                };
                reseed(&mut reseeded);
                assert_eq!(told.visible(), reseeded.visible(), "seed {seed}: {log:#?}");
                assert_eq!(told.dismissed(), [], "all confirmed; seed {seed}: {log:#?}");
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
        assert_eq!(m.visible()[0].key.id, 4);
    }

    fn critical(app: &str, id: u32) -> Notification {
        Notification {
            urgency: Urgency::Critical,
            ..mk(app, id)
        }
    }

    fn ids(cards: &[&Notification]) -> Vec<u32> {
        cards.iter().map(|n| n.key.id).collect()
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
        let mut m = NotifModel::default();
        m.apply_snapshot(vec![
            mk("chat", 1),
            mk("chat", 2),
            mk("chat", 3),
            critical("chat", 4),
        ]);
        assert_eq!(ids(&m.visible()), vec![4, 3, 2, 1]);
    }

    /// Mutation check: have `bound` leave a pushed-off card up but unlisted
    /// (or `apply_snapshot` ignore `seen`) and 1 and 2 pop up.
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
        m.apply_closed(k(1));
        assert!(m.history().is_empty());
    }

    #[test]
    fn closed_removes_from_stack_and_center() {
        let mut m = NotifModel::default();
        m.apply_added(mk("mail", 1));
        m.apply_closed(k(1));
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
        m.apply_suppressed(k(1));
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
        assert!(m.visible().iter().any(|n| n.key.id == 9));
        assert!(!m.visible().iter().any(|n| n.key.id == 10));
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
        m.apply_closed(k(3));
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
            (GET_HISTORY_MEMBER, "fn get_history"),
            (INVOKE_ACTION_MEMBER, "fn invoke_action"),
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

    /// Pins the signal members against `service.rs`'s `emit`: the shorthand
    /// `Added`/`Closed`/`DndChanged` from the plan is NOT what crosses the
    /// bus.
    #[test]
    fn signal_members_match_the_daemon_emitter() {
        for member in [
            NOTIFICATION_ADDED_MEMBER,
            NOTIFICATION_REMOVED_MEMBER,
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
        let ids: Vec<u32> = m.visible().iter().map(|n| n.key.id).collect();
        assert_eq!(ids, vec![4, 3, 2]);
    }

    /// What the pointer or DND keeps of a daemon that is gone is older than
    /// all that the next one sends, however far the old one had counted.
    ///
    /// Mutation check: have `insert` compare `seq` alone, or drop either
    /// place that sets `instance`.
    #[test]
    fn a_restarted_daemons_cards_are_newer_than_the_old_ones() {
        let sent = |instance, seq, id| {
            let mut n = mk(&format!("app{id}"), id);
            n.key = NotificationKey { instance, seq, id };
            n
        };
        let ids = |m: &NotifModel| -> Vec<u32> { m.visible().iter().map(|n| n.key.id).collect() };
        for restarted in [9, 1] {
            let mut m = NotifModel::default();
            m.apply_added(sent(5, 900, 1));
            m.card_mut(1).expect("up").hovered = true;
            m.apply_expired(sent(5, 900, 1).key);
            m.apply_snapshot(vec![sent(restarted, 1, 2), sent(restarted, 2, 3)]);
            assert_eq!(ids(&m), [3, 2, 1]);
            m.apply_added(sent(restarted, 3, 4));
            assert_eq!(ids(&m), [4, 3, 2, 1]);
            // With nothing there at first.
            let mut m = NotifModel::default();
            m.apply_added(sent(5, 900, 1));
            m.card_mut(1).expect("up").hovered = true;
            m.apply_expired(sent(5, 900, 1).key);
            m.apply_snapshot(Vec::new());
            m.apply_added(sent(restarted, 1, 2));
            assert_eq!(ids(&m), [2, 1]);
        }
    }

    #[test]
    fn cap_is_per_app_not_global() {
        let mut m = NotifModel::default();
        for i in 0..3 {
            m.apply_added(mk("chat", i));
        }
        m.apply_added(mk("mail", 10));
        assert_eq!(m.visible().len(), 4);
        assert_eq!(m.visible()[0].key.id, 10);
    }

    #[test]
    fn snapshot_seeds_newest_first_and_respects_dnd() {
        let mut m = NotifModel::default();
        m.apply_snapshot(vec![mk("mail", 1), mk("mail", 2)]);
        assert_eq!(m.visible()[0].key.id, 2);

        let mut d = NotifModel::default();
        d.set_dnd(true);
        d.apply_snapshot(vec![mk("mail", 1)]);
        assert!(d.visible().is_empty());
        assert_eq!(d.history().len(), 1);
    }

    /// Mutation check: have `apply_snapshot` not look at `hovered`.
    #[test]
    fn a_card_the_snapshot_lacks_stays_under_the_pointer() {
        let mut critical = mk("power", 2);
        critical.urgency = Urgency::Critical;
        for dnd in [false, true] {
            let mut m = NotifModel::default();
            m.apply_snapshot(vec![mk("mail", 1), critical.clone(), mk("chat", 3)]);
            m.set_dnd(dnd);
            m.card_mut(2).expect("up").hovered = true;
            m.apply_snapshot(Vec::new());
            let up: Vec<u32> = m.visible().iter().map(|n| n.key.id).collect();
            assert_eq!(up, [2], "dnd: {dnd}");
            assert!(m.card(2).expect("lingers").is_closed());
            m.pointer_left(2);
            assert!(m.visible().is_empty() && m.card(2).is_none());
        }
    }

    /// Mutation check: have `places` count every card.
    #[test]
    fn a_closed_card_under_the_pointer_takes_no_place() {
        let up = |m: &NotifModel| -> Vec<u32> { m.visible().iter().map(|n| n.key.id).collect() };
        let mut m = NotifModel::default();
        m.apply_snapshot((1..=3).map(|id| mk("chat", id)).collect());
        for id in [1, 3] {
            m.card_mut(id).expect("up").hovered = true;
        }
        m.apply_snapshot([1, 2, 4].map(|id| mk("chat", id)).to_vec());
        assert_eq!(up(&m), [4, 3, 2, 1]);
        m.pointer_left(1);
        assert_eq!(up(&m), [4, 3, 2, 1], "nor once the pointer has left");
        m.pointer_left(3);
        assert_eq!(up(&m), [4, 2, 1]);

        let last = MAX_NOTIFICATIONS as u32;
        let mut m = NotifModel::default();
        m.apply_snapshot(vec![mk("mail", last + 1)]);
        m.card_mut(last + 1).expect("up").hovered = true;
        m.apply_snapshot((1..=last).map(|id| mk("chat", id)).collect());
        assert!(m.card(last + 1).expect("lingers").is_closed());
        assert_eq!(m.history().len(), MAX_NOTIFICATIONS);
    }

    #[test]
    fn snapshot_caps_per_app_but_keeps_full_history() {
        let mut m = NotifModel::default();
        let seed: Vec<Notification> = (0..5).map(|i| mk("chat", i)).collect();
        m.apply_snapshot(seed);
        // The popup-storm guard holds on the re-seed path too: deleting
        // `enforce_cap()` from `apply_snapshot` must break this test.
        assert_eq!(m.visible().len(), 3);
        let ids: Vec<u32> = m.visible().iter().map(|n| n.key.id).collect();
        assert_eq!(ids, vec![4, 3, 2]);
        assert_eq!(m.history().len(), 5);
    }

    #[test]
    fn history_never_exceeds_the_daemon_ring_bound() {
        let mut m = NotifModel::default();
        for i in 0..(MAX_NOTIFICATIONS + 50) {
            m.apply_added(mk("spam", i as u32));
        }
        assert_eq!(m.history().len(), MAX_NOTIFICATIONS);
        // Oldest evicted first: the survivors are the newest cards.
        assert_eq!(m.history()[0].key.id, 50);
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
        for i in 0..MAX_NOTIFICATIONS {
            m.apply_added(mk("mail", 1000 + i as u32));
        }
        assert_eq!(m.history().len(), MAX_NOTIFICATIONS);
        assert!(!m.visible().iter().any(|n| n.app_name == "chat"));
        let live: std::collections::HashSet<u32> = m.history().iter().map(|n| n.key.id).collect();
        assert!(m.visible().iter().all(|n| live.contains(&n.key.id)));
    }

    #[test]
    fn snapshot_truncates_history_to_the_daemon_ring_bound() {
        let mut m = NotifModel::default();
        let seed: Vec<Notification> = (0..MAX_NOTIFICATIONS + 50)
            .map(|i| mk("chat", i as u32))
            .collect();
        m.apply_snapshot(seed);
        // Deleting the `drain(..drop)` block (or draining the newest end)
        // must break this test: a reconnect re-seed is the balloon path.
        assert_eq!(m.history().len(), MAX_NOTIFICATIONS);
        assert_eq!(m.history()[0].key.id, 50);

        // The oldest are those sent longest ago, wherever the set has them.
        let mut seed: Vec<Notification> = (0..=MAX_NOTIFICATIONS as u32)
            .map(|i| mk("chat", i))
            .collect();
        seed[0].key.seq = 1;
        m.apply_snapshot(seed);
        assert_eq!(m.visible()[0].key.id, 0);
        assert_eq!(m.history()[0].key.id, 2);
    }

    fn heard<T>(iface: &str, member: &str, body: &T) -> Option<NotifUpdate>
    where
        T: serde::Serialize + zbus::zvariant::Type,
    {
        let signal = zbus::message::Message::signal(NOTIF_PATH, iface, member);
        let signal = signal.expect("test signal builds").build(body);
        classify(&signal.expect("test body serializes"))
    }

    /// What becomes of each signal. Gutting any arm must break this.
    #[test]
    fn classify_forwards_daemon_signals() {
        let key = NotificationKey {
            instance: 1,
            seq: 2,
            id: 3,
        };
        assert_eq!(
            heard(ICEDTEA_IFACE, NOTIFICATION_ADDED_MEMBER, &(key,)),
            Some(NotifUpdate::Added(key))
        );
        for (reason, update) in [
            (CloseReason::Undefined, NotifUpdate::Suppressed(key)),
            (CloseReason::Expired, NotifUpdate::Expired(key)),
            (CloseReason::Dismissed, NotifUpdate::Removed(key)),
            (CloseReason::ClosedByRequest, NotifUpdate::Removed(key)),
        ] {
            assert_eq!(
                heard(ICEDTEA_IFACE, NOTIFICATION_REMOVED_MEMBER, &(key, reason)),
                Some(update)
            );
        }
        assert_eq!(
            heard(ICEDTEA_IFACE, DND_CHANGED_MEMBER, &(true,)),
            Some(NotifUpdate::DndChanged(true))
        );
    }

    #[test]
    fn classify_drops_what_it_does_not_know() {
        // What the standard interface says is for the apps.
        let standard = "org.freedesktop.Notifications";
        assert_eq!(heard(standard, "NotificationClosed", &(4u32, 2u32)), None);
        assert_eq!(heard(standard, NOTIFICATION_ADDED_MEMBER, &(k(7),)), None);
        assert_eq!(heard(ICEDTEA_IFACE, "SomethingNew", &(k(7),)), None);
        // Malformed body on a known member: drop, never panic.
        assert_eq!(
            heard(ICEDTEA_IFACE, NOTIFICATION_ADDED_MEMBER, &("x",)),
            None
        );
        assert_eq!(
            heard(ICEDTEA_IFACE, NOTIFICATION_REMOVED_MEMBER, &(k(7),)),
            None
        );
    }

    /// Mutation check: have `outdated_by` go by the id alone, or by the whole
    /// key (and what a replacement that came and went replaced stays up).
    #[test]
    fn word_of_a_cards_end_is_about_it_or_the_one_it_replaced_and_no_other() {
        let at = |instance, seq| NotificationKey {
            instance,
            seq,
            id: 7,
        };
        let ends: [fn(&mut NotifModel, NotificationKey); 3] = [
            NotifModel::apply_closed,
            NotifModel::apply_expired,
            NotifModel::apply_suppressed,
        ];
        for end in ends {
            for (key, over) in [
                (at(0, 4), false),
                (at(1, 5), false),
                (at(0, 5), true),
                (at(0, 6), true),
            ] {
                let mut m = NotifModel::default();
                let mut card = mk("mail", 7);
                card.key = at(0, 5);
                m.apply_added(card);
                end(&mut m, key);
                assert_eq!(m.visible().is_empty(), over, "{key:?}");
            }
        }
    }
}
