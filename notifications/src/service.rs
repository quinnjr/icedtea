//! The two D-Bus interfaces registered at [`NOTIF_PATH`]: the standard
//! `org.freedesktop.Notifications` (what every sender talks to) and the
//! icedtea extension `org.icedtea.Notifications` (what the shell's popup
//! stack talks to). zbus's `#[interface]` macro implements the `Interface`
//! trait once per macro invocation, and a type can't implement the same
//! trait twice — so this is two thin wrapper structs sharing one
//! `Shared` core via `Arc`, both registered at the same object path,
//! rather than two `#[interface]` blocks on one struct (which wouldn't
//! compile).
//!
//! Unlike the clipboard service (which forwards every call onto a
//! non-`Send` Wayland-owning thread via a command channel), `Store` is
//! plain data any thread can lock directly — see the design spec's framing
//! of why this daemon's concurrency shape is simpler. Method impls change it
//! through [`Shared::change`], which passes what came of it on to the emitter
//! thread below, to turn into signals, and wakes the expiry thread.
//!
//! The standard interface knows a notification by its id alone. The first
//! thing done with one is to look up the [`NotificationKey`] that has it now;
//! everything else here, the icedtea interface included, goes by that.

use std::sync::{Arc, Mutex, MutexGuard};

use crossbeam_channel::{Receiver, Sender};
use icedtea_contract::{
    CloseReason, Icon, NOTIF_BUS_NAME, NOTIF_PATH, Notification, NotificationAction,
    NotificationKey,
};
use zbus::blocking::Connection;
use zbus::interface;
use zbus::message::Header;

use crate::hints::Hints;
use crate::store::{Change, Now, Refused, Request, Store, parse_urgency};

/// Well-known bus name for the icedtea extension interface. The standard
/// interface is served at the same object path under [`NOTIF_BUS_NAME`]
/// (the freedesktop name, which *is* the well-known name the whole object
/// is registered under) — there is no separate bus name for
/// `org.icedtea.Notifications`; it rides the same connection/name, the same
/// way `org.icedtea.WM`'s and `org.icedtea.Clipboard`'s own interfaces each
/// get their own bus name, but here the icedtea interface deliberately
/// shares the standard one's name and object path rather than claiming a
/// second bus name, since a client that already knows the notifications
/// object (every sender does) can introspect it for the extension
/// interface without a second connection.
const ICEDTEA_INTERFACE: &str = "org.icedtea.Notifications";

/// Standard freedesktop close-reason wire codes — fixed by the spec, not the
/// same as [`CloseReason`]'s Rust enum discriminant order.
fn reason_code(reason: CloseReason) -> u32 {
    match reason {
        CloseReason::Expired => 1,
        CloseReason::Dismissed => 2,
        CloseReason::ClosedByRequest => 3,
        CloseReason::Undefined => 4,
    }
}

/// The standard `Notify` call's `actions` argument is a flat
/// `[key1, label1, key2, label2, ...]` list; an odd trailing entry (a
/// malformed/adversarial sender) is dropped rather than causing an error —
/// the spec doesn't define one, and dropping is strictly safer than a panic
/// that would break notifications for every other app.
fn pair_actions(flat: Vec<String>) -> Vec<NotificationAction> {
    let mut actions = Vec::with_capacity(flat.len() / 2);
    let mut it = flat.into_iter();
    while let (Some(key), Some(label)) = (it.next(), it.next()) {
        actions.push(NotificationAction { key, label });
    }
    actions
}

/// Every source of a picture the app gave, in the spec's order of preference:
/// `image-data`, `image-path`, `app_icon`, and last, for compatibility,
/// `icon_data`. Pixels that can be read can be shown, so nothing is kept
/// behind those; whether a name is any good only the shell can tell.
fn icon(hints: &mut Hints, app_icon: String) -> Icon {
    if let Some(image) = hints.image_data.take() {
        return Icon {
            names: Vec::new(),
            pixels: Some(image),
        };
    }
    let paths = hints.image_paths.iter_mut().filter_map(Option::take);
    Icon {
        names: paths.chain([app_icon]).collect(),
        pixels: hints.icon_data.take(),
    }
}

/// State shared by both interface wrappers.
struct Shared {
    store: Arc<Mutex<Store>>,
    changes: Sender<Change>,
    /// To the expiry thread; holds one wake-up.
    wake: Sender<()>,
}

impl Shared {
    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap()
    }

    /// Change the store, announce what came of it, and have the expiry thread
    /// look at the deadlines again. The store stays locked until the changes
    /// are in the queue, so that signals go out in the order things happened:
    /// a notification is never closed before it is added.
    fn change<T, C: IntoIterator<Item = Change>>(
        &self,
        change: impl FnOnce(&mut Store) -> (T, C),
    ) -> T {
        let mut store = self.store();
        let (result, changes) = change(&mut store);
        for change in changes {
            let _ = self.changes.send(change);
        }
        // One waiting already does as well.
        let _ = self.wake.try_send(());
        result
    }

    /// `holder` left the bus: end its holds, so a client that crashed keeps
    /// nothing alive.
    fn release_all(&self, holder: &str) {
        self.change(|store| (store.release_all(holder, Now::read()), None));
    }
}

pub struct StdInterface(Arc<Shared>);
pub struct IcedteaInterface(Arc<Shared>);

#[interface(name = "org.freedesktop.Notifications")]
impl StdInterface {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        mut hints: Hints,
        expire_timeout: i32,
        #[zbus(header)] header: Header<'_>,
    ) -> u32 {
        let request = Request {
            app_name,
            icon: icon(&mut hints, app_icon),
            summary,
            body,
            actions: pair_actions(actions),
            urgency: parse_urgency(hints.urgency),
            category: hints.category,
            resident: hints.resident,
            transient: hints.transient,
            expire_timeout,
            sender: header.sender().map(ToString::to_string),
        };
        self.0
            .change(|store| store.notify(request, replaces_id, Now::read()))
            .id
    }

    /// The spec has an id that is not (or no longer) there answered with "an
    /// empty D-Bus Error message".
    fn close_notification(&self, id: u32) -> zbus::fdo::Result<()> {
        self.0.change(|store| {
            let key = store.key_of(id);
            let closed = key.and_then(|key| store.close(key, CloseReason::ClosedByRequest));
            let there = match closed {
                Some(_) => Ok(()),
                None => Err(zbus::fdo::Error::Failed(String::new())),
            };
            (there, closed)
        })
    }

    fn get_capabilities(&self) -> Vec<String> {
        vec![
            "actions".into(),
            "body".into(),
            "body-markup".into(),
            "icon-static".into(),
            "persistence".into(),
        ]
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        (
            "icedtea-notifications".into(),
            "icedtea".into(),
            env!("CARGO_PKG_VERSION").into(),
            "1.2".into(),
        )
    }
}

#[interface(name = "org.icedtea.Notifications")]
impl IcedteaInterface {
    fn get_active(&self) -> Vec<Notification> {
        self.0.store().active()
    }

    fn get_history(&self) -> Vec<Notification> {
        self.0.store().history()
    }

    /// One active notification, as a zero- or one-element list (D-Bus has no
    /// optional type): what a popup fetches on `NotificationAdded` instead
    /// of the whole active set. None once it has been replaced: that was
    /// announced too.
    fn get_notification(&self, key: NotificationKey) -> Vec<Notification> {
        self.0.store().active_one(key).into_iter().collect()
    }

    /// Everything a popup UI's picture of the daemon is made of, as of one
    /// moment: whether do-not-disturb is on; what `GetActive` lists; the keys
    /// of the live notifications DND hides from that; and of those whose
    /// expiry the caller holds (`HoldExpiry`). A client reads this whenever it
    /// may have missed something: read one by one, the parts can disagree
    /// (DND toggled in between).
    fn get_state(&self, #[zbus(header)] header: Header<'_>) -> State {
        let store = self.0.store();
        let held = header
            .sender()
            .map_or_else(Vec::new, |caller| store.held_by(caller));
        (store.dnd(), store.active(), store.suppressed(), held)
    }

    /// Hold `key`'s expiry (`hold`), or let it go again: what a popup calls
    /// while the user cannot see the card yet, or has the pointer on it. A
    /// held notification does not expire; with its last hold gone, its
    /// timeout starts afresh. Closing it is unaffected.
    ///
    /// A hold belongs to the caller's connection and ends with it, so a
    /// client that crashed keeps nothing alive; and it is of this one
    /// notification, not of one that replaces it. A notification's own sender
    /// is refused: how long it lives is `expire_timeout`'s to say.
    ///
    /// Async, because it asks the bus a question: a blocking call would stall
    /// the thread that reads the answer.
    async fn hold_expiry(
        &self,
        key: NotificationKey,
        hold: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        let Some(holder) = header.sender().map(ToOwned::to_owned) else {
            return Err(zbus::fdo::Error::AccessDenied("no sender".into()));
        };
        let held = self.0.change(|store| {
            let held = if hold {
                store.hold(key, &holder)
            } else {
                store.release(key, &holder, Now::read());
                Ok(())
            };
            (held, None)
        });
        if held == Err(Refused) {
            return Err(zbus::fdo::Error::AccessDenied(
                "its sender cannot hold a notification, nor can so many".into(),
            ));
        }
        // The caller may have left the bus before its hold was recorded, and
        // the watch for that (`watch_holders`) found nothing to end. Asked
        // after recording it, one of the two always sees it. No answer says
        // nothing about the caller: its holds stand, and are still watched.
        if hold {
            let there = match zbus::fdo::DBusProxy::new(conn).await {
                Ok(bus) => bus.name_has_owner(holder.clone().into()).await,
                Err(err) => Err(err.into()),
            };
            if has_left(&there) {
                self.0.release_all(&holder);
            }
        }
        Ok(())
    }

    /// Close `key` because the user dismissed it — `NotificationClosed`
    /// reason 2, where the standard `CloseNotification` reports 3 ("closed
    /// by a call"), which an app reads as its own doing. One that its app has
    /// updated since is closed as it is now. Answers with the last version
    /// there was of it ([`Store::dismiss`]).
    fn dismiss(&self, key: NotificationKey) -> NotificationKey {
        self.0.change(|store| store.dismiss(key))
    }

    fn dismiss_all(&self) {
        self.0.change(|store| ((), store.dismiss_all()));
    }

    /// The user chose `action` of `key`, or of what its app has updated that
    /// to. Answers with the last version there was of a card that is gone; with
    /// none if it is still there ([`Store::invoke_action`]).
    fn invoke_action(
        &self,
        key: NotificationKey,
        action: NotificationAction,
    ) -> Vec<NotificationKey> {
        let gone = self.0.change(|store| store.invoke_action(key, &action));
        gone.into_iter().collect()
    }

    fn set_do_not_disturb(&self, on: bool) {
        self.0.change(|store| ((), store.set_dnd(on, Now::read())));
    }

    fn get_do_not_disturb(&self) -> bool {
        self.0.store().dnd()
    }
}

/// `GetState`'s reply: DND, the active notifications, the suppressed ones and
/// those the caller holds.
type State = (
    bool,
    Vec<Notification>,
    Vec<NotificationKey>,
    Vec<NotificationKey>,
);

/// Whether the bus said that a client has left, given its answer to
/// `NameHasOwner`. A failed question is not an answer.
fn has_left(there: &zbus::fdo::Result<bool>) -> bool {
    matches!(there, Ok(false))
}

/// Why [`spawn`] failed. Distinguished so `main` can exit *cleanly* (never
/// restarted by systemd) on a bus-name conflict — the expected "another
/// daemon is running" case — while a genuine D-Bus fault still exits with a
/// failure code so systemd's `Restart=on-failure` can retry.
#[derive(Debug)]
pub enum SpawnError {
    /// Another daemon already owns `org.freedesktop.Notifications`. Fatal but
    /// expected: log loudly and exit cleanly, never steal the name.
    NameTaken(String),
    /// A genuine D-Bus error (no session bus, registration failure, ...).
    Bus(zbus::Error),
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpawnError::NameTaken(msg) => write!(f, "{msg}"),
            SpawnError::Bus(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for SpawnError {}

impl From<zbus::Error> for SpawnError {
    fn from(err: zbus::Error) -> Self {
        SpawnError::Bus(err)
    }
}

/// Register both interfaces at [`NOTIF_PATH`], claim [`NOTIF_BUS_NAME`], and
/// start the emitter thread that drains `changes_rx` and turns each `Change`
/// into the right signal(s). `changes_tx` is the send half the interface
/// methods push onto; the expiry worker holds a clone of the *same* sender,
/// so every `Change` — whether produced synchronously by a method call or
/// asynchronously by an expiry — flows through one ordered channel (no
/// `Select` racing two channels, which could otherwise emit a Closed before
/// its own Added; see #7). Requests the name with `DoNotQueue` only (no
/// `AllowReplacement`/`ReplaceExisting`): if another daemon already owns the
/// name, this returns [`SpawnError::NameTaken`] and the caller (`main`)
/// treats that as fatal-but-clean; this daemon itself is never replaceable,
/// so it can't silently lose the name to a later process either — see the
/// design spec's Decision 6.
pub fn spawn(
    store: Arc<Mutex<Store>>,
    changes_tx: Sender<Change>,
    changes_rx: Receiver<Change>,
    wake: Sender<()>,
) -> Result<Connection, SpawnError> {
    let shared = Arc::new(Shared {
        store,
        changes: changes_tx,
        wake,
    });

    // `serve_at`, not `object_server().at()`: calls that came right after the name
    // was claimed could get lost with that, and their callers wait for ever.
    let conn = zbus::blocking::connection::Builder::session()?
        .serve_at(NOTIF_PATH, StdInterface(shared.clone()))?
        .serve_at(NOTIF_PATH, IcedteaInterface(shared.clone()))?
        .build()?;
    watch_holders(&conn, shared)?;
    // `request_name`'s default flags are `AllowReplacement | ReplaceExisting
    // | DoNotQueue` (see zbus's own fdo/dbus.rs test), which would let us
    // steal the name from a replacement-allowing owner and would mark
    // *this* daemon replaceable so a later process could silently steal it
    // back — the opposite of "fatal+loud" on name conflict. `DoNotQueue`
    // alone (no `AllowReplacement`/`ReplaceExisting`) is what the design
    // spec's Decision 6 actually calls for: fail loudly if anyone else owns
    // the name, and never let anyone take it from us.
    let name_taken = || {
        SpawnError::NameTaken(format!(
            "another notification daemon already owns {NOTIF_BUS_NAME}"
        ))
    };
    // A conflict surfaces two ways depending on the bus: as `Err(NameTaken)`
    // from `request_name_with_flags` itself, or as an `Ok(_)` reply that
    // isn't `PrimaryOwner` (`DoNotQueue` yields `Exists` rather than queuing).
    // Both mean "someone else owns it" and both must exit cleanly (Decision 6:
    // fatal + loud, never steal the name), so map both to `NameTaken` — never
    // the generic `Bus` variant that `main` would treat as a restartable
    // failure and crash-loop on.
    match conn.request_name_with_flags(
        NOTIF_BUS_NAME,
        zbus::fdo::RequestNameFlags::DoNotQueue.into(),
    ) {
        Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => {}
        Ok(_) => return Err(name_taken()),
        Err(zbus::Error::NameTaken) => return Err(name_taken()),
        Err(err) => return Err(SpawnError::Bus(err)),
    }

    let emitter = conn.clone();
    std::thread::spawn(move || {
        let dest: Option<&str> = None;
        // One ordered change stream feeds the emitter: interface methods and
        // the expiry worker both send on clones of `changes_tx`, so ordering
        // between an Added and a later Closed for the same id is preserved by
        // the channel's FIFO (no `Select` to reorder them).
        while let Ok(change) = changes_rx.recv() {
            emit(&emitter, dest, change);
        }
    });

    Ok(conn)
}

/// End a client's holds when it leaves the bus, on a thread of its own for
/// the life of the connection. Subscribed before the name is claimed, so no
/// hold can be recorded unwatched.
fn watch_holders(conn: &Connection, shared: Arc<Shared>) -> zbus::Result<()> {
    // An empty new owner: a name that went, not one that came.
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")?
        .path("/org/freedesktop/DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .arg(2, "")?
        .build();
    let gone = zbus::blocking::MessageIterator::for_match_rule(rule, conn, None)?;
    std::thread::spawn(move || {
        for msg in gone.flatten() {
            if let Ok((name, _, _)) = msg.body().deserialize::<(String, String, String)>() {
                shared.release_all(&name);
            }
        }
    });
    Ok(())
}

fn emit(conn: &Connection, dest: Option<&str>, change: Change) {
    let result = match change {
        Change::Added(key) => conn.emit_signal(
            dest,
            NOTIF_PATH,
            ICEDTEA_INTERFACE,
            "NotificationAdded",
            &(key,),
        ),
        Change::Closed(key, reason) => {
            let std_result = conn.emit_signal(
                dest,
                NOTIF_PATH,
                NOTIF_BUS_NAME,
                "NotificationClosed",
                &(key.id, reason_code(reason)),
            );
            let icedtea_result = conn.emit_signal(
                dest,
                NOTIF_PATH,
                ICEDTEA_INTERFACE,
                "NotificationRemoved",
                &(key, reason),
            );
            std_result.and(icedtea_result)
        }
        Change::ActionInvoked(key, action) => conn.emit_signal(
            dest,
            NOTIF_PATH,
            NOTIF_BUS_NAME,
            "ActionInvoked",
            &(key.id, action),
        ),
        Change::DndChanged(on) => conn.emit_signal(
            dest,
            NOTIF_PATH,
            ICEDTEA_INTERFACE,
            "DoNotDisturbChanged",
            &(on,),
        ),
        // A DND-suppressed notification is *hidden*, not closed: emit only the
        // icedtea `NotificationRemoved` (so a popup UI drops the card and
        // stays consistent with GetActive), never the standard
        // `NotificationClosed` (the sender must not think its notification
        // went away). `Undefined` marks "removed from the active view without
        // a real close reason".
        Change::Suppressed(key) => conn.emit_signal(
            dest,
            NOTIF_PATH,
            ICEDTEA_INTERFACE,
            "NotificationRemoved",
            &(key, CloseReason::Undefined),
        ),
    };
    if let Err(err) = result {
        tracing::warn!(error = %err, "failed to emit D-Bus signal");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mutation check: have `has_left` take an error for a departure, and a
    /// bus too busy to answer ends every hold of a client that is still there.
    #[test]
    fn only_the_buss_word_counts_as_a_client_leaving() {
        assert!(has_left(&Ok(false)));
        assert!(!has_left(&Ok(true)));
        assert!(!has_left(&Err(zbus::fdo::Error::NoReply("busy".into()))));
    }

    /// Mutation check: put any source elsewhere in the order.
    #[test]
    fn every_icon_source_stands_behind_the_ones_before_it() {
        let grey = |level: u8| icedtea_contract::Pixels::new(1, 1, vec![level; 4]);
        let hints = |image_data| Hints {
            image_data,
            icon_data: grey(2),
            image_paths: [Some("new".into()), Some("old".into())],
            ..Hints::default()
        };
        let all = icon(&mut hints(None), "app".into());
        assert_eq!(all.names, ["new", "old", "app"]);
        assert_eq!(all.pixels, grey(2));
        let image = icon(&mut hints(grey(1)), "app".into());
        assert_eq!((image.names, image.pixels), (Vec::new(), grey(1)));
    }
}
