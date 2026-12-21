//! The `org.icedtea.Notifications` client. A worker thread seeds from
//! `GetActive` and forwards the daemon's signals as [`NotifUpdate`]s onto the
//! shell's loop thread through its inbox; [`NotifierProxy`] issues commands
//! (`InvokeAction`/`Dismiss`/`HoldExpiry`/DND) and reads single cards over a
//! blocking connection of its own. [`NotifModel`] is the pure popup-stack both sides feed.
//!
//! Wire-member source of truth: `notifications/src/service.rs`. The icedtea
//! extension interface (`org.icedtea.Notifications`) serves `GetActive`,
//! `GetNotification`, `GetSuppressed`, `GetHistory`, `Dismiss`, `DismissAll`,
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

use std::sync::{Arc, Mutex};

use async_channel::Sender;
use futures_util::StreamExt as _;
use icedtea_contract::{
    CloseReason, IconSource, NOTIF_BUS_NAME, NOTIF_PATH, Notification, NotificationAction, Urgency,
};
use icedtea_ui::widgets::picture::DecodedPicture;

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
const GET_SUPPRESSED_MEMBER: &str = "GetSuppressed";
const DISMISS_MEMBER: &str = "Dismiss";
const HOLD_EXPIRY_MEMBER: &str = "HoldExpiry";
const SET_DND_MEMBER: &str = "SetDoNotDisturb";

/// Wire signal members, pinned for the same reason: the worker dispatches on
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
/// or hostile app balloon the shell process via `Snapshot` clones.
pub const HISTORY_MAX: usize = 200;

/// Deltas the signal worker forwards. Payloads are ids/keys only: a card's
/// contents are fetched from the daemon (`GetNotification`, off the UI
/// thread — see `notif_view::Resolver`), so the daemon stays the source of
/// truth. The shell keeps no expiry heap: the daemon expires and closes
/// notifications; a popup's own timeout only retires the popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifUpdate {
    /// Full seed from `GetActive` (cold start; also re-read on reconnect).
    Snapshot(Vec<Notification>),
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

/// Spawn the signal worker. It seeds with `GetActive`, then forwards every
/// matching signal as a [`NotifUpdate`] until the bus drops — and then
/// reconnects with capped backoff, re-seeding on every reconnect (the design
/// spec's stated mitigation for a daemon restart; `run` re-sends `Snapshot`
/// each time it starts).
///
/// Unlike `compositor_client::spawn` this never exits the process on error:
/// notifications are non-critical (a dead popup worker must not take the
/// panel down the way a stale taskbar would). `run` returning `Ok` means the
/// shell exited (inbox closed) and the thread ends; `Err` means the bus is
/// down and the loop retries.
pub fn spawn(tx: Sender<NotifUpdate>) {
    let spawned = std::thread::Builder::new().name("notif-worker".into()).spawn(move || {
        let mut backoff = std::time::Duration::from_secs(1);
        loop {
            let started = std::time::Instant::now();
            match zbus::block_on(run(tx.clone())) {
                Ok(()) => break, // The shell exited before the next signal.
                Err(err) => {
                    backoff = next_backoff(started.elapsed(), backoff);
                    tracing::warn!(%err, ?backoff, "notification worker lost the bus; retrying");
                    // Sleep interruptibly: a shell exit during backoff must
                    // end the thread within ~1s, not after the full delay.
                    let mut slept = std::time::Duration::ZERO;
                    while slept < backoff {
                        std::thread::sleep(std::time::Duration::from_secs(1).min(backoff - slept));
                        slept += std::time::Duration::from_secs(1);
                        if tx.is_closed() {
                            return; // The shell exited during the backoff sleep.
                        }
                    }
                }
            }
        }
    });
    if let Err(err) = spawned {
        tracing::error!(%err, "the notification worker could not start; popups disabled");
    }
}

/// Pure backoff policy, extracted so tests can pin it: a run that lived a
/// healthy life resets to 1s (a fresh failure after hours of stability must
/// not wait out a delay earned by an old flap sequence), otherwise double
/// capped at 30s.
fn next_backoff(
    healthy_for: std::time::Duration,
    current: std::time::Duration,
) -> std::time::Duration {
    if healthy_for > std::time::Duration::from_secs(60) {
        std::time::Duration::from_secs(1)
    } else {
        (current * 2).min(std::time::Duration::from_secs(30))
    }
}

async fn run(tx: Sender<NotifUpdate>) -> zbus::Result<()> {
    let conn = zbus::Connection::session().await?;
    let proxy = zbus::Proxy::new(&conn, NOTIF_BUS_NAME, NOTIF_PATH, ICEDTEA_IFACE).await?;

    // Trust note: whoever owns the well-known name is trusted as the daemon
    // (first-come ownership, the freedesktop convention mako/dunst share).
    // A squatter racing the real daemon at login would be pinned instead —
    // confining name ownership (bus policy / systemd activation) is system
    // integration outside this client; the sender pin below at least forces
    // an attacker to win the name openly rather than spoof signals quietly.
    let owner = resolve_owner(&conn).await?;
    let mut merged = subscribe(&conn, &owner).await?;

    // Subscribe BEFORE seeding: any signal emitted between the `GetActive`
    // read and the rule install would otherwise be lost with no resync until
    // the next reconnect. Snapshot-then-delta stays safe because every delta
    // handler is idempotent (`apply_added` dedups by id, closes/suppressions
    // are retains).
    let seed: Vec<Notification> = proxy.call(GET_ACTIVE_MEMBER, &()).await?;
    if tx.send(NotifUpdate::Snapshot(seed)).await.is_err() {
        return Ok(()); // The shell exited before the first signal.
    }

    loop {
        match merged.next().await {
            Some(Ok(msg)) => match classify(&msg, &owner) {
                SignalAction::Forward(update) => {
                    if tx.send(update).await.is_err() {
                        break; // The shell exited.
                    }
                }
                SignalAction::Drop => {}
                SignalAction::Reconnect => {
                    return Err(zbus::Error::Failure(
                        "notification daemon owner changed; re-resolving".to_string(),
                    ));
                }
            },
            Some(Err(err)) => {
                // A mid-stream transport error kills delivery for the rest of
                // the process unless someone retries — log loudly and return
                // `Err` so `spawn`'s reconnect loop picks it up.
                tracing::error!(?err, "notification signal stream failed");
                return Err(err);
            }
            None => {
                return Err(zbus::Error::Failure(
                    "notification signal stream ended unexpectedly".to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// Resolve the unique name currently owning the notification bus name.
/// Called on every (re)connect so a daemon restart re-pins cleanly.
async fn resolve_owner(conn: &zbus::Connection) -> zbus::Result<zbus::names::OwnedUniqueName> {
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetNameOwner",
        &(NOTIF_BUS_NAME,),
    )
    .await?
    .body()
    .deserialize()
}

/// Install the sender-pinned notification rule plus the bus-daemon
/// `NameOwnerChanged` watch, merged into one stream. The pin goes stale if
/// the daemon restarts under a new unique name — the bus stays up, so no
/// transport error would ever fire and the worker would idle forever on a
/// dead pin; the owner watch lets `classify` bail to `spawn`'s reconnect
/// path (fresh owner + fresh seed) instead.
async fn subscribe(
    conn: &zbus::Connection,
    owner: &zbus::names::OwnedUniqueName,
) -> zbus::Result<impl futures_util::Stream<Item = zbus::Result<zbus::message::Message>>> {
    // Signals span both interfaces at this path (standard:
    // `NotificationClosed`/`ActionInvoked`; icedtea: the rest), so one
    // sender-pinned rule covers the path and `classify` checks the interface.
    // Pinning the sender rejects impostors: any session-bus peer can emit a
    // signal with our path and member, so a path-only rule would let a
    // hostile app spoof `DoNotDisturbChanged` (silently suppressing popups)
    // or `NotificationRemoved` (hiding a live alert).
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .path(NOTIF_PATH)?
        .sender(owner.clone())?
        .build();
    let stream = zbus::MessageStream::for_match_rule(rule, conn, None).await?;
    let owner_rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")?
        .path("/org/freedesktop/DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .build();
    let owner_stream = zbus::MessageStream::for_match_rule(owner_rule, conn, None).await?;
    Ok(futures_util::stream::select(stream, owner_stream))
}

/// What `run` should do with one incoming signal. Pure — every sender,
/// interface, member, and body decision lives here so unit tests can drive
/// it with `Message::signal` bodies and no bus.
#[derive(Debug, PartialEq, Eq)]
enum SignalAction {
    /// Forward to the shell loop thread.
    Forward(NotifUpdate),
    /// Drop (impostor, unknown member, malformed body) — already logged.
    Drop,
    /// The daemon owner changed: bail to `spawn`'s reconnect path.
    Reconnect,
}

fn classify(msg: &zbus::message::Message, owner: &zbus::names::OwnedUniqueName) -> SignalAction {
    let header = msg.header();
    let sender = header.sender().map(|s| s.as_str().to_string());
    let iface = header.interface().map(|i| i.as_str().to_string());
    let member = header.member().map(|m| m.as_str().to_string());
    // Owner changes come from the bus daemon itself, never from the pinned
    // notification daemon — authenticate the sender BEFORE honoring them, so
    // a same-named signal from anyone else can only be dropped, never obeyed.
    if member.as_deref() == Some("NameOwnerChanged") {
        if sender.as_deref() != Some("org.freedesktop.DBus") {
            tracing::warn!(?sender, "NameOwnerChanged from non-bus sender; dropping");
            return SignalAction::Drop;
        }
        match msg.body().deserialize::<(String, String, String)>() {
            Ok((name, _, _)) if name == NOTIF_BUS_NAME => return SignalAction::Reconnect,
            Ok(_) => return SignalAction::Drop,
            // Fail closed: an undecodable owner-change from the bus itself
            // may mean our pin just died — re-resolve rather than idle on a
            // possibly-stale pin with nothing in the logs.
            Err(err) => {
                tracing::warn!(?err, "NameOwnerChanged body decode failed; reconnecting");
                return SignalAction::Reconnect;
            }
        }
    }
    // Belt and suspenders: the match rule already pins the sender, but a
    // rule is only as trustworthy as the bus that enforces it — drop
    // anything that is not from the daemon owner or not on one of the two
    // notification interfaces.
    let from_daemon = sender.as_deref() == Some(owner.as_str());
    let known_iface = matches!(iface.as_deref(), Some(STANDARD_IFACE) | Some(ICEDTEA_IFACE));
    if !from_daemon || !known_iface {
        tracing::warn!(
            ?sender,
            ?iface,
            "dropping signal from unexpected sender/interface"
        );
        return SignalAction::Drop;
    }
    let body = msg.body();
    let update = match member.as_deref() {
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
    };
    match update {
        Some(update) => SignalAction::Forward(update),
        None => SignalAction::Drop,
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
    /// The live cards DND hides, as `(id, created_at_ms)`; `None` when the
    /// daemon could not be read, or cannot say (an older one).
    fn get_suppressed(&self) -> Option<Vec<(u32, u64)>>;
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
    fn get_suppressed(&self) -> Option<Vec<(u32, u64)>> {
        (**self).get_suppressed()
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

/// Talks to the daemon over one blocking connection.
///
/// Commands (`invoke_action`, `dismiss`, `hold_expiry`, …) never block their
/// caller, the shell's loop thread: they are queued, and a thread of the
/// proxy's own sends each and waits for its reply, in order.
///
/// Reads (`get_active`, `get_notification`, …) do block: first for the
/// commands queued before them (at most [`COMMAND_DRAIN_TIMEOUT`]), then for
/// the reply (at most [`CALL_TIMEOUT`]), so up to 40 s against a daemon that
/// answers nothing. They belong on a worker thread, never the loop thread.
///
/// Every failure collapses to a default (logged), never a panic on a foreign
/// thread.
pub struct NotifierProxy {
    conn: zbus::blocking::Connection,
    /// The command queue (see [`NotifierProxy::fire`]); `None` when its
    /// thread could not start, and commands then run on the caller.
    commands: Option<CommandQueue>,
}

/// One command for the queue's thread.
type Command = Box<dyn FnOnce(&zbus::blocking::Connection) + Send>;

/// Commands run one at a time, in order, on a thread of their own, with a
/// count of those not yet done (so a read can wait for them first).
struct CommandQueue {
    tx: std::sync::mpsc::Sender<Command>,
    pending: Pending,
}

/// How many queued commands have not finished, and a signal when one does.
type Pending = Arc<(Mutex<usize>, std::sync::Condvar)>;

/// Run one queued command: whatever happens in it, a panic included, it is
/// counted done and the thread lives on to run the next one (a panicking
/// command must not leave every later read waiting out its timeout, nor end
/// every later command).
fn run_command<C: ?Sized>(pending: &Pending, command: impl FnOnce(&C), conn: &C) {
    /// Counts the command done when dropped, unwinding or not.
    struct Done<'a>(&'a Pending);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            let (count, changed) = &**self.0;
            if let Ok(mut count) = count.lock() {
                *count = count.saturating_sub(1);
            }
            changed.notify_all();
        }
    }
    let _done = Done(pending);
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| command(conn)));
    if ran.is_err() {
        tracing::error!("a notification command panicked; the queue carries on");
    }
}

/// How long one call waits for the daemon's reply. zbus waits forever unless
/// told otherwise, and a name owner that never replies would then hold the
/// forward thread, or the command queue, for the rest of the session.
pub const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a read waits for the commands queued before it. A daemon that
/// never answers holds the queue at most [`CALL_TIMEOUT`] per command; past
/// this the read goes ahead, unordered, rather than hang.
const COMMAND_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

impl CommandQueue {
    fn spawn(conn: zbus::blocking::Connection) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<Command>();
        let pending: Pending = Arc::default();
        let done = Arc::clone(&pending);
        let spawned = std::thread::Builder::new()
            .name("notif-commands".into())
            .spawn(move || {
                // Ends when the proxy (the only sender) is dropped.
                while let Ok(command) = rx.recv() {
                    run_command(&done, command, &conn);
                }
            });
        match spawned {
            Ok(_) => Some(CommandQueue { tx, pending }),
            Err(err) => {
                tracing::warn!(%err, "no notification command thread; commands will block");
                None
            }
        }
    }

    /// Queue `command`; `Err` gives it back when the thread has gone.
    fn push(&self, command: Command) -> Result<(), Command> {
        let (count, _) = &*self.pending;
        if let Ok(mut count) = count.lock() {
            *count += 1;
        }
        self.tx.send(command).map_err(|err| {
            if let Ok(mut count) = count.lock() {
                *count = count.saturating_sub(1);
            }
            err.0
        })
    }

    /// Wait until every command queued so far has run.
    fn drain(&self) {
        drain(&self.pending, COMMAND_DRAIN_TIMEOUT);
    }
}

/// Wait, at most `limit`, until no command is pending.
fn drain(pending: &Pending, limit: std::time::Duration) {
    let (count, changed) = &**pending;
    if let Ok(count) = count.lock() {
        let _ = changed.wait_timeout_while(count, limit, |n| *n > 0);
    }
}

impl NotifierProxy {
    pub fn new() -> zbus::Result<Self> {
        Self::from_builder(zbus::blocking::connection::Builder::session()?)
    }

    /// Connect with `builder`, every call bounded by [`CALL_TIMEOUT`].
    ///
    /// # Errors
    /// When the connection cannot be made.
    pub fn from_builder(builder: zbus::blocking::connection::Builder<'_>) -> zbus::Result<Self> {
        Ok(Self::from_connection(
            builder.method_timeout(CALL_TIMEOUT).build()?,
        ))
    }

    /// Inject a connection (tests, or a Task 4 harness stub bus) instead of
    /// grabbing the session bus — the seam that keeps this proxy testable.
    pub fn from_connection(conn: zbus::blocking::Connection) -> Self {
        let commands = CommandQueue::spawn(conn.clone());
        NotifierProxy { conn, commands }
    }

    /// One call-warn-`None` helper behind every read, so the
    /// "unreachable, retain last-known" policy lives in exactly one place.
    fn call<T>(&self, iface: &str, member: &str) -> Option<T>
    where
        T: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
    {
        self.call_with(iface, member, &())
    }

    /// [`NotifierProxy::call`] with arguments.
    fn call_with<A, T>(&self, iface: &str, member: &str, args: &A) -> Option<T>
    where
        A: serde::Serialize + zbus::zvariant::DynamicType,
        T: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
    {
        match self.try_call_with(iface, member, args) {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(?err, member, "call failed; treating as unreachable");
                None
            }
        }
    }

    /// [`NotifierProxy::call_with`], handing back a failed call's error so
    /// the caller can tell a missing method (an older daemon) from an
    /// unreachable one. A reply that does not decode is `Ok(None)`.
    fn try_call_with<A, T>(&self, iface: &str, member: &str, args: &A) -> zbus::Result<Option<T>>
    where
        A: serde::Serialize + zbus::zvariant::DynamicType,
        T: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
    {
        // A read sees every command issued before it.
        if let Some(commands) = &self.commands {
            commands.drain();
        }
        let msg =
            self.conn
                .call_method(Some(NOTIF_BUS_NAME), NOTIF_PATH, Some(iface), member, args)?;
        Ok(match msg.body().deserialize::<T>() {
            Ok(v) => Some(v),
            Err(err) => {
                tracing::warn!(?err, member, "reply decode failed; treating as unreachable");
                None
            }
        })
    }

    /// Call a command without waiting for it: the call, and the wait for
    /// its reply, run on the command thread, in the order issued, and a
    /// failure is logged there.
    fn fire<B>(&self, iface: &'static str, member: &'static str, body: B, what: &'static str)
    where
        B: serde::Serialize + zbus::zvariant::DynamicType + Send + 'static,
    {
        let command: Command = Box::new(move |conn: &zbus::blocking::Connection| {
            if let Err(err) =
                conn.call_method(Some(NOTIF_BUS_NAME), NOTIF_PATH, Some(iface), member, &body)
            {
                tracing::warn!(?err, what, "a notification command failed");
            }
        });
        self.queue(command);
    }

    /// Run `command` on the command thread, or here when there is none.
    fn queue(&self, command: Command) {
        let unqueued = match &self.commands {
            Some(commands) => commands.push(command).err(),
            None => Some(command),
        };
        // No command thread: run it here, blocking, rather than drop it.
        if let Some(command) = unqueued {
            command(&self.conn);
        }
    }

    fn get_vec(&self, iface: &str, member: &str) -> Option<Vec<Notification>> {
        self.call(iface, member)
    }
}

/// Whether a call failed because the daemon has no such method (or
/// interface): an older daemon, not an unreachable one.
fn is_unknown_method(err: &zbus::Error) -> bool {
    matches!(
        err,
        zbus::Error::MethodError(name, _, _)
            if name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod"
                || name.as_str() == "org.freedesktop.DBus.Error.UnknownInterface"
    )
}

impl NotifierCommands for NotifierProxy {
    // zbus's #[interface] exposes Rust methods in PascalCase, so the wire
    // members are GetActive/GetHistory/... (matching GetState's rule).
    fn get_active(&self) -> Option<Vec<Notification>> {
        self.get_vec(ICEDTEA_IFACE, GET_ACTIVE_MEMBER)
    }
    fn get_history(&self) -> Option<Vec<Notification>> {
        self.get_vec(ICEDTEA_IFACE, GET_HISTORY_MEMBER)
    }
    // The commands below run on the proxy's command thread, in order,
    // so the UI thread that issues them never waits on the bus (a stalled
    // daemon, or a name owner that never replies, must not freeze a click),
    // while the daemon's answer is still read: a failure (no such method on
    // an older daemon, an unknown id, a dead bus) is logged, a lie the UI
    // would otherwise tell silently.
    fn invoke_action(&self, id: u32, key: &str) {
        self.fire(
            ICEDTEA_IFACE,
            INVOKE_ACTION_MEMBER,
            (id, key.to_owned()),
            "InvokeAction",
        );
    }
    // `CloseNotification` lives on the *standard* interface, not the icedtea
    // extension one — same bus name and object path, different interface.
    fn close_notification(&self, id: u32) {
        self.fire(
            STANDARD_IFACE,
            CLOSE_NOTIFICATION_MEMBER,
            (id,),
            "CloseNotification",
        );
    }
    // `Dismiss`, `GetNotification`, `HoldExpiry` and `GetSuppressed` are
    // newer than the daemon may be: it is bus-activated and long-lived, so
    // after an upgrade the old binary can still own the name. The first two
    // fall back to what such a daemon has: a call's close, and the active
    // set filtered by id. The other two have no equivalent there: cards
    // expire by the daemon's clock alone, and the hidden ones are not known.
    fn dismiss(&self, id: u32) {
        let command: Command = Box::new(move |conn: &zbus::blocking::Connection| {
            let call = |iface: &str, member: &str| {
                conn.call_method(
                    Some(NOTIF_BUS_NAME),
                    NOTIF_PATH,
                    Some(iface),
                    member,
                    &(id,),
                )
            };
            let result = match call(ICEDTEA_IFACE, DISMISS_MEMBER) {
                Err(err) if is_unknown_method(&err) => {
                    call(STANDARD_IFACE, CLOSE_NOTIFICATION_MEMBER)
                }
                other => other,
            };
            if let Err(err) = result {
                tracing::warn!(?err, what = "Dismiss", "a notification command failed");
            }
        });
        self.queue(command);
    }
    fn get_notification(&self, id: u32) -> Result<Option<Notification>, Unreachable> {
        // Bounded like every other read: one card, never a list's worth.
        let cards = match self.try_call_with::<_, Vec<Notification>>(
            ICEDTEA_IFACE,
            GET_NOTIFICATION_MEMBER,
            &(id,),
        ) {
            Ok(cards) => cards.ok_or(Unreachable)?,
            Err(err) if is_unknown_method(&err) => self.get_active().ok_or(Unreachable)?,
            Err(err) => {
                tracing::warn!(?err, "GetNotification failed; treating as unreachable");
                return Err(Unreachable);
            }
        };
        Ok(cards.into_iter().find(|n| n.id == id))
    }
    fn hold_expiry(&self, id: u32, hold: bool) {
        self.queue(Box::new(move |conn: &zbus::blocking::Connection| {
            let result = conn.call_method(
                Some(NOTIF_BUS_NAME),
                NOTIF_PATH,
                Some(ICEDTEA_IFACE),
                HOLD_EXPIRY_MEMBER,
                &(id, hold),
            );
            match result {
                Ok(_) => {}
                Err(err) if is_unknown_method(&err) => {
                    tracing::debug!("the notification daemon has no HoldExpiry");
                }
                Err(err) => {
                    tracing::warn!(?err, what = "HoldExpiry", "a notification command failed");
                }
            }
        }));
    }
    fn get_suppressed(&self) -> Option<Vec<(u32, u64)>> {
        match self.try_call_with(ICEDTEA_IFACE, GET_SUPPRESSED_MEMBER, &()) {
            Ok(hidden) => hidden,
            Err(err) if is_unknown_method(&err) => None,
            Err(err) => {
                tracing::warn!(?err, "GetSuppressed failed; treating as unreachable");
                None
            }
        }
    }
    fn get_dnd(&self) -> Option<bool> {
        self.call(ICEDTEA_IFACE, GET_DND_MEMBER)
    }
    fn set_dnd(&self, on: bool) {
        self.fire(ICEDTEA_IFACE, SET_DND_MEMBER, (on,), "SetDoNotDisturb");
    }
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

    /// What `get_suppressed` answers (`None`, an older daemon, by default).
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
    }
    fn get_suppressed(&self) -> Option<Vec<(u32, u64)>> {
        snapshot(&self.suppressed)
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
    /// Daemons before `GetSuppressed` moved the time as DND lifted too. With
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
/// hides it).
fn same_content(a: &Notification, b: &Notification) -> bool {
    a.app_name == b.app_name
        && a.icon == b.icon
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
    held: std::collections::BTreeSet<u32>,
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

    /// Seed (or re-seed after a reconnect) from `GetActive`: the cards become
    /// what it lists, oldest first.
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
    pub(crate) fn still_hidden(&mut self, hidden: &[(u32, u64)]) {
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
    /// `afresh` repeats the holds already asked for: the daemon may be
    /// another one by now, which knows of none.
    pub(crate) fn holds(&mut self, shown: usize, afresh: bool) -> Vec<(u32, bool)> {
        let wanted: std::collections::BTreeSet<u32> = self
            .up()
            .enumerate()
            .filter(|(at, card)| !card.closed && (card.hovered || *at >= shown))
            .map(|(_, card)| card.n.id)
            .collect();
        let calls = self
            .held
            .difference(&wanted)
            .map(|id| (*id, false))
            .chain(
                wanted
                    .iter()
                    .filter(|id| afresh || !self.held.contains(id))
                    .map(|id| (*id, true)),
            )
            .collect();
        self.held = wanted;
        calls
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
                reseeded.set_dnd(store.dnd());
                reseeded.apply_snapshot(store.active());
                reseeded.still_hidden(&store.suppressed());
                assert_eq!(
                    ids(&told.visible()),
                    ids(&reseeded.visible()),
                    "seed {seed}: {log:#?}"
                );
                // One that reconnects now and then is no different.
                if pick(8) == 0 {
                    told.apply_snapshot(store.active());
                    told.still_hidden(&store.suppressed());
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
            (GET_SUPPRESSED_MEMBER, "fn get_suppressed"),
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

    /// A classified message stamped with a sender, like the bus would stamp
    /// it: `classify` authenticates the sender, so tests must set one.
    fn signal_from<T>(sender: &str, iface: &str, member: &str, body: &T) -> zbus::message::Message
    where
        T: serde::Serialize + zbus::zvariant::Type,
    {
        zbus::message::Message::signal(NOTIF_PATH, iface, member)
            .expect("test signal builds")
            .sender(sender)
            .expect("test sender sets")
            .build(body)
            .expect("test body serializes")
    }

    fn owner() -> zbus::names::OwnedUniqueName {
        ":1.42".try_into().expect("test owner parses")
    }

    const BUS_DAEMON: &str = "org.freedesktop.DBus";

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

    /// `classify` is the worker's whole dispatch decision, pure: every arm
    /// below drives it with stamped `Message::signal` messages and no bus.
    /// Gutting any arm (the plan's deletion gate) must break its test.
    #[test]
    fn classify_forwards_daemon_signals() {
        let o = owner();
        let added = signal_from(":1.42", ICEDTEA_IFACE, NOTIFICATION_ADDED_MEMBER, &(7u32,));
        assert_eq!(
            classify(&added, &o),
            SignalAction::Forward(NotifUpdate::Added(7))
        );

        let suppressed = signal_from(
            ":1.42",
            ICEDTEA_IFACE,
            NOTIFICATION_REMOVED_MEMBER,
            &(5u32, CloseReason::Undefined),
        );
        assert_eq!(
            classify(&suppressed, &o),
            SignalAction::Forward(NotifUpdate::Suppressed(5))
        );

        let closed = signal_from(
            ":1.42",
            STANDARD_IFACE,
            NOTIFICATION_CLOSED_MEMBER,
            &(4u32, 2u32),
        );
        assert_eq!(
            classify(&closed, &o),
            SignalAction::Forward(NotifUpdate::Removed(4))
        );

        // A reasoned close on the icedtea interface is a real close, not a
        // suppression: gutting the `else` arm must break this test.
        let reasoned = signal_from(
            ":1.42",
            ICEDTEA_IFACE,
            NOTIFICATION_REMOVED_MEMBER,
            &(6u32, CloseReason::Dismissed),
        );
        assert_eq!(
            classify(&reasoned, &o),
            SignalAction::Forward(NotifUpdate::Removed(6))
        );

        let action = signal_from(
            ":1.42",
            STANDARD_IFACE,
            ACTION_INVOKED_MEMBER,
            &(7u32, "default".to_string()),
        );
        assert_eq!(
            classify(&action, &o),
            SignalAction::Forward(NotifUpdate::ActionInvoked {
                id: 7,
                key: "default".to_string()
            })
        );

        let dnd = signal_from(":1.42", ICEDTEA_IFACE, DND_CHANGED_MEMBER, &(true,));
        assert_eq!(
            classify(&dnd, &o),
            SignalAction::Forward(NotifUpdate::DndChanged(true))
        );
    }

    #[test]
    fn classify_drops_impostors_and_unknown_members() {
        let o = owner();
        // Same path and member, wrong sender: a hostile peer's spoof.
        let spoof = signal_from(":9.99", ICEDTEA_IFACE, NOTIFICATION_ADDED_MEMBER, &(7u32,));
        assert_eq!(classify(&spoof, &o), SignalAction::Drop);
        // Right sender, wrong interface.
        let wrong_iface = signal_from(
            ":1.42",
            "org.example.Evil",
            NOTIFICATION_ADDED_MEMBER,
            &(7u32,),
        );
        assert_eq!(classify(&wrong_iface, &o), SignalAction::Drop);
        // No sender at all (never happens on a real bus, must still drop).
        let nosender = signal_msg(ICEDTEA_IFACE, NOTIFICATION_ADDED_MEMBER, &(7u32,));
        assert_eq!(classify(&nosender, &o), SignalAction::Drop);
        // Unknown member from the real daemon: visible drop, not silent.
        let unknown = signal_from(":1.42", ICEDTEA_IFACE, "SomethingNew", &(7u32,));
        assert_eq!(classify(&unknown, &o), SignalAction::Drop);
        // Malformed body on a known member: drop, never panic.
        let malformed = signal_from(":1.42", ICEDTEA_IFACE, NOTIFICATION_ADDED_MEMBER, &("x",));
        assert_eq!(classify(&malformed, &o), SignalAction::Drop);
    }

    #[test]
    fn classify_reconnects_only_on_bus_authenticated_owner_change() {
        let o = owner();
        // Genuine restart: bus daemon reports our name moved owners.
        let changed = signal_from(
            BUS_DAEMON,
            "org.freedesktop.DBus",
            "NameOwnerChanged",
            &(
                NOTIF_BUS_NAME.to_string(),
                ":1.10".to_string(),
                ":1.11".to_string(),
            ),
        );
        assert_eq!(classify(&changed, &o), SignalAction::Reconnect);
        // Someone else's name churn is none of our business.
        let other = signal_from(
            BUS_DAEMON,
            "org.freedesktop.DBus",
            "NameOwnerChanged",
            &(
                "org.example.Other".to_string(),
                ":1.10".to_string(),
                ":1.11".to_string(),
            ),
        );
        assert_eq!(classify(&other, &o), SignalAction::Drop);
        // Same-named signal from a non-bus sender: dropped, never obeyed.
        let forged = signal_from(
            ":9.99",
            "org.freedesktop.DBus",
            "NameOwnerChanged",
            &(
                NOTIF_BUS_NAME.to_string(),
                ":1.10".to_string(),
                ":1.11".to_string(),
            ),
        );
        assert_eq!(classify(&forged, &o), SignalAction::Drop);
        // Undecodable body from the bus itself: fail closed (reconnect and
        // re-resolve) rather than idle on a possibly-stale pin.
        let garbled = signal_from(
            BUS_DAEMON,
            "org.freedesktop.DBus",
            "NameOwnerChanged",
            &("x",),
        );
        assert_eq!(classify(&garbled, &o), SignalAction::Reconnect);
    }

    #[test]
    fn backoff_resets_after_a_healthy_run_and_caps_at_30s() {
        use std::time::Duration;
        assert_eq!(
            next_backoff(Duration::from_secs(61), Duration::from_secs(16)),
            Duration::from_secs(1)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(0), Duration::from_secs(16)),
            Duration::from_secs(30)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(0), Duration::from_secs(1)),
            Duration::from_secs(2)
        );
        // Exactly 60s is not "healthy": strict `>` keeps the backoff.
        assert_eq!(
            next_backoff(Duration::from_secs(60), Duration::from_secs(8)),
            Duration::from_secs(16)
        );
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

    #[test]
    fn a_panicking_command_is_counted_done_and_the_queue_lives_on() {
        let pending: Pending = Arc::default();
        *pending.0.lock().expect("count") = 2;
        let (tx, rx) = std::sync::mpsc::channel::<Box<dyn FnOnce(&()) + Send>>();
        let worker = Arc::clone(&pending);
        let thread = std::thread::spawn(move || {
            while let Ok(command) = rx.recv() {
                run_command(&worker, command, &());
            }
        });
        let ran = Arc::new(Mutex::new(false));
        let later = Arc::clone(&ran);
        tx.send(Box::new(|_: &()| panic!("a zbus bug")))
            .expect("queued");
        tx.send(Box::new(move |_: &()| *later.lock().expect("flag") = true))
            .expect("queued");
        let started = std::time::Instant::now();
        drain(&pending, std::time::Duration::from_secs(5));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(*pending.0.lock().expect("count"), 0);
        assert!(
            *ran.lock().expect("flag"),
            "the command after the panic ran"
        );
        drop(tx);
        thread.join().expect("the queue thread survived the panic");
    }
}
