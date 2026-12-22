//! The pure notification store: live notifications plus a bounded
//! closed-history ring, do-not-disturb suppression, and the id-allocation and
//! expiry-deadline rules the D-Bus layer (`service.rs`, `expiry.rs`) drives.
//! No I/O — mirrors `clipboard/src/history.rs`'s split. What a call changed it
//! returns as [`Change`]s, in the order to announce them.

use std::collections::{BTreeSet, VecDeque};
use std::hash::{BuildHasher as _, RandomState};
use std::sync::LazyLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use icedtea_contract::{
    CloseReason, Icon, MAX_NOTIFICATIONS, Notification, NotificationAction, NotificationKey,
    Urgency,
};

/// The most clients that may hold one notification at once: a session has one
/// popup UI, or two while one replaces another.
const MAX_HOLDERS: usize = 8;

/// `expire_timeout == -1` (the D-Bus spec's "use the server default") resolves
/// to this many milliseconds: how long the shell keeps a normal popup up
/// (`timeout_for` in `shell/src/notif_view.rs`), so that a card is not closed
/// from under a popup still showing it.
pub const SERVER_DEFAULT_EXPIRE_MS: u64 = 8000;

/// One moment, on the two clocks the store needs, in ms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    /// The unix epoch time: what a notification says of when it was sent and
    /// when it expires, for clients to read.
    pub wall_ms: u64,
    /// Time since this process first asked, which nothing sets: what
    /// deadlines are kept in and checked against, here and in the expiry
    /// worker. The wall clock may be set back or forward at any moment, and
    /// a deadline read off it would then never come, or come at once.
    pub mono_ms: u64,
}

impl Now {
    /// The current time.
    #[must_use]
    pub fn read() -> Self {
        static START: LazyLock<Instant> = LazyLock::new(Instant::now);
        let ms = |d: std::time::Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        Now {
            wall_ms: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, ms),
            mono_ms: ms(START.elapsed()),
        }
    }
}

/// Both clocks reading the same: what a test that does not care which is
/// which passes.
impl From<u64> for Now {
    fn from(ms: u64) -> Self {
        Now {
            wall_ms: ms,
            mono_ms: ms,
        }
    }
}

/// What a mutation produced, for the service layer to announce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Now in the active list: sent (or sent again), or DND lifted.
    Added(NotificationKey),
    Closed(NotificationKey, CloseReason),
    ActionInvoked(NotificationKey, String),
    DndChanged(bool),
    /// A live notification became DND-suppressed (hidden from the active
    /// list) without being closed — the service turns this into an
    /// `org.icedtea.Notifications` `NotificationRemoved` only (no standard
    /// `NotificationClosed`, since the notification is not actually closed),
    /// so a popup UI tracking add/remove stays consistent with `GetActive`.
    Suppressed(NotificationKey),
}

/// What one `Notify` call asks for, but for the id it replaces.
#[derive(Debug, Clone, Default)]
pub struct Request {
    pub app_name: String,
    pub icon: Icon,
    pub summary: String,
    pub body: String,
    pub actions: Vec<NotificationAction>,
    pub urgency: Urgency,
    pub category: Option<String>,
    pub resident: bool,
    pub transient: bool,
    pub expire_timeout: i32,
    /// The bus name of the caller, which may not hold it.
    pub sender: Option<String>,
}

/// Resolve the freedesktop `expire_timeout` argument (`-1`/`0`/`>0`) to a
/// relative duration in ms, or `None` for "never expire". Any other negative
/// value (a malformed/adversarial sender) degrades to the same behavior as
/// `-1` rather than under/overflowing on the `as u64` cast.
pub fn resolve_expire_timeout(expire_timeout: i32) -> Option<u64> {
    match expire_timeout {
        0 => None,
        n if n > 0 => Some(n as u64),
        _ => Some(SERVER_DEFAULT_EXPIRE_MS), // -1, or any other negative value
    }
}

/// The absolute deadline (on `now_ms`'s clock) a fresh or replaced notification
/// should expire at, or `None` if it never auto-expires. Critical urgency
/// always overrides the argument and never expires, per the universal
/// convention every reference daemon follows.
pub fn compute_expire_at(urgency: Urgency, expire_timeout: i32, now_ms: u64) -> Option<u64> {
    if urgency == Urgency::Critical {
        return None;
    }
    resolve_expire_timeout(expire_timeout).map(|delta| now_ms.saturating_add(delta))
}

/// Parse the `hints["urgency"]` byte per spec: `0` Low, `1` Normal, `2`
/// Critical, anything else (including absent) defaults to Normal.
pub fn parse_urgency(byte: Option<u8>) -> Urgency {
    match byte {
        Some(0) => Urgency::Low,
        Some(2) => Urgency::Critical,
        _ => Urgency::Normal,
    }
}

/// A live notification and what the store needs to expire it.
struct Live {
    n: Notification,
    /// How long it lives once shown: `expire_timeout`, resolved. `None`
    /// never expires.
    timeout_ms: Option<u64>,
    /// When it expires, as [`Now::mono_ms`]; `None` while nothing counts
    /// down. `n.expire_at_ms` says the same in wall-clock time, for clients.
    deadline_ms: Option<u64>,
    /// The bus name of whoever last notified it, which may not hold it.
    sender: Option<String>,
    /// The bus names holding its expiry ([`Store::hold`]).
    holders: BTreeSet<String>,
    /// The number of the first of the unbroken run of versions by one app that
    /// this is the last of ([`NotificationKey::is_version_of`]).
    since: u64,
}

impl Live {
    /// Start its countdown afresh from `now`, unless it is held or hidden:
    /// then it has no deadline until the last hold goes and DND lifts.
    fn arm(&mut self, now: Now) {
        let counts = self.holders.is_empty() && !self.n.suppressed;
        let timeout = self.timeout_ms.filter(|_| counts);
        self.n.expire_at_ms = timeout.map(|t| now.wall_ms.saturating_add(t));
        self.deadline_ms = timeout.map(|t| now.mono_ms.saturating_add(t));
    }
}

/// A notification's own sender may not hold it, nor may too many at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused;

/// Live notifications (insertion order) plus a bounded closed-history ring,
/// and the session's do-not-disturb toggle.
pub struct Store {
    /// At most [`MAX_NOTIFICATIONS`].
    items: Vec<Live>,
    closed_history: VecDeque<Notification>,
    history_max: usize,
    /// Of every key given out: which store it was, and the last one's number.
    instance: u64,
    last_seq: u64,
    next_id: u32,
    dnd: bool,
}

impl Store {
    /// A store whose keys are its own: `instance` is random.
    pub fn new(history_max: usize) -> Self {
        Store::with_instance(history_max, RandomState::new().hash_one(0))
    }

    /// [`Store::new`], for a test that says which instance it is.
    pub fn with_instance(history_max: usize, instance: u64) -> Self {
        Store {
            items: Vec::new(),
            closed_history: VecDeque::new(),
            history_max,
            instance,
            last_seq: 0,
            // Not from 1 each time: an app that outlives this daemon goes on
            // naming ids it had from it (`replaces_id`, `CloseNotification`),
            // which must not be another app's from the next.
            next_id: (instance as u32 >> 1).max(1),
            dnd: false,
        }
    }

    fn alloc_id(&mut self) -> u32 {
        loop {
            let id = self.next_id;
            self.next_id = if self.next_id == u32::MAX {
                1
            } else {
                self.next_id + 1
            };
            // Not 0 (the spec's "none"), nor one that is live. One in the
            // history is avoided too, but that is a courtesy to whoever reads
            // a log: an app can name a closed id in `replaces_id` and get it
            // again, so only the whole key tells two notifications apart.
            if id != 0
                && !self.items.iter().any(|live| live.n.key.id == id)
                && !self.closed_history.iter().any(|n| n.key.id == id)
            {
                return id;
            }
        }
    }

    /// Take in what an app sent ([`Notification::bound`] cuts it to size).
    ///
    /// `replaces_id != 0` replaces the notification with that id where it
    /// stands. If there is none (any more), this is a new one under that id,
    /// as the spec has it: a script that always passes the same one gets one
    /// card, not one more each time.
    ///
    /// Either way it is another notification than before, with a key of its
    /// own, and no one holds it: a popup UI that has the old card up hears of
    /// the new one, and holds that if it wants to.
    ///
    /// Returns its key and what to announce. One that DND hides is not
    /// [`Change::Added`], and does not count down; nor is it when it took the
    /// place of one that showed, which is then [`Change::Suppressed`], as when
    /// DND comes on. With [`MAX_NOTIFICATIONS`] live already the oldest that
    /// is not critical (or just the oldest) expires early to make room.
    pub fn notify(
        &mut self,
        request: Request,
        replaces_id: u32,
        now: impl Into<Now>,
    ) -> (NotificationKey, Vec<Change>) {
        let now = now.into();
        let mut changes = Vec::new();
        let replaced = self.key_of(replaces_id);
        let id = match replaces_id {
            0 => self.alloc_id(),
            id => id,
        };
        if replaced.is_none() && self.items.len() >= MAX_NOTIFICATIONS {
            let oldest = self
                .items
                .iter()
                .map(|live| (live.n.urgency == Urgency::Critical, live.n.key))
                .min();
            changes.extend(oldest.and_then(|(_, key)| self.close(key, CloseReason::Expired)));
        }
        self.last_seq += 1;
        let key = NotificationKey {
            instance: self.instance,
            seq: self.last_seq,
            id,
        };
        let Request {
            app_name,
            icon,
            summary,
            body,
            actions,
            urgency,
            category,
            resident,
            transient,
            expire_timeout,
            sender,
        } = request;
        let mut n = Notification {
            key,
            app_name,
            icon,
            summary,
            body,
            actions,
            urgency,
            category,
            resident,
            transient,
            created_at_ms: now.wall_ms,
            expire_at_ms: None,
            suppressed: self.dnd && urgency != Urgency::Critical,
        };
        n.bound();
        let suppressed = n.suppressed;
        let mut live = Live {
            n,
            // Relative to an epoch of 0, a deadline is the timeout itself.
            timeout_ms: compute_expire_at(urgency, expire_timeout, 0),
            deadline_ms: None,
            sender,
            holders: BTreeSet::new(),
            since: key.seq,
        };
        live.arm(now);
        let old = match replaced.and_then(|key| self.find_mut(key)) {
            Some(old) => {
                if old.n.app_name == live.n.app_name {
                    live.since = old.since;
                }
                Some(std::mem::replace(old, live))
            }
            None => {
                self.items.push(live);
                None
            }
        };
        if !suppressed {
            changes.push(Change::Added(key));
        } else if let Some(old) = old.filter(|old| !old.n.suppressed) {
            changes.push(Change::Suppressed(old.n.key));
        }
        (key, changes)
    }

    /// The key of the live notification with this id: where the standard
    /// interface, which knows only ids, meets the rest.
    #[must_use]
    pub fn key_of(&self, id: u32) -> Option<NotificationKey> {
        let mut keys = self.items.iter().map(|live| live.n.key);
        keys.find(|key| key.id == id)
    }

    fn find(&self, key: NotificationKey) -> Option<&Live> {
        self.items.iter().find(|live| live.n.key == key)
    }

    /// The card `key` is a version of, as it is now.
    fn card(&self, key: NotificationKey) -> Option<&Live> {
        let mut items = self.items.iter();
        items.find(|live| key.is_version_of(live.since, live.n.key))
    }

    /// The last version there can have been of the card of `key`, which is not
    /// there any more. Whatever has its id now, or gets it later, came after
    /// that.
    fn last_of(&self, key: NotificationKey) -> NotificationKey {
        let next = self.items.iter().find(|live| live.n.key.id == key.id);
        let seq = if key.instance == self.instance {
            next.map_or(self.last_seq, |live| live.since - 1)
        } else {
            // Another daemon's: that one will send no more.
            u64::MAX
        };
        NotificationKey { seq, ..key }
    }

    fn find_mut(&mut self, key: NotificationKey) -> Option<&mut Live> {
        self.items.iter_mut().find(|live| live.n.key == key)
    }

    /// `holder` stops `key` from expiring until it [`Store::release`]s it (or
    /// leaves the bus, see [`Store::release_all`]). Holds only stop the
    /// clock: anything may still close the notification, or replace it.
    ///
    /// # Errors
    /// [`Refused`]; that `key` is not live is not an error.
    pub fn hold(&mut self, key: NotificationKey, holder: &str) -> Result<(), Refused> {
        let Some(live) = self.find_mut(key) else {
            return Ok(());
        };
        if live.sender.as_deref() == Some(holder) {
            return Err(Refused);
        }
        if live.holders.len() >= MAX_HOLDERS && !live.holders.contains(holder) {
            return Err(Refused);
        }
        live.holders.insert(holder.to_owned());
        live.n.expire_at_ms = None;
        live.deadline_ms = None;
        Ok(())
    }

    /// Drop `holder`'s hold on `key`, if it has one. With the last one the
    /// countdown starts afresh: what was held had not been seen, or was being
    /// read.
    pub fn release(&mut self, key: NotificationKey, holder: &str, now: impl Into<Now>) {
        if let Some(live) = self.find_mut(key)
            && live.holders.remove(holder)
        {
            live.arm(now.into());
        }
    }

    /// `holder` left the bus: drop every hold it had.
    pub fn release_all(&mut self, holder: &str, now: impl Into<Now>) {
        let now = now.into();
        for key in self.held_by(holder) {
            self.release(key, holder, now);
        }
    }

    /// What `holder` holds.
    #[must_use]
    pub fn held_by(&self, holder: &str) -> Vec<NotificationKey> {
        self.items
            .iter()
            .filter(|live| live.holders.contains(holder))
            .map(|live| live.n.key)
            .collect()
    }

    /// Close a live notification. A no-op (`None`) if `key` isn't live —
    /// already closed or replaced, or never existed.
    pub fn close(&mut self, key: NotificationKey, reason: CloseReason) -> Option<Change> {
        let pos = self.items.iter().position(|live| live.n.key == key)?;
        let mut notification = self.items.remove(pos).n;
        // `transient` hints "skip history, popup-only" — it never enters the
        // closed-history ring.
        if !notification.transient {
            notification.suppressed = false;
            self.closed_history.push_back(notification);
            while self.closed_history.len() > self.history_max {
                self.closed_history.pop_front();
            }
        }
        Some(Change::Closed(key, reason))
    }

    /// Close the card of `key` for the user, whatever its app has made of it
    /// since: an app may update it faster than a click gets here, and one that
    /// did nothing would have the card come back. Another one in its place
    /// stays, be it the same app's.
    ///
    /// Returns the last version of the card there was: it is gone, by this or
    /// already, and anything later under its id is another.
    pub fn dismiss(&mut self, key: NotificationKey) -> (NotificationKey, Option<Change>) {
        match self.card(key).map(|live| live.n.key) {
            Some(now) => (now, self.close(now, CloseReason::Dismissed)),
            None => (self.last_of(key), None),
        }
    }

    /// When the next one expires ([`Now::mono_ms`]), if any does.
    #[must_use]
    pub fn next_deadline(&self) -> Option<u64> {
        self.items.iter().filter_map(|live| live.deadline_ms).min()
    }

    /// Close every notification whose deadline has come at `mono_ms`, in the
    /// order they came.
    pub fn expire(&mut self, mono_ms: u64) -> Vec<Change> {
        let mut due: Vec<(u64, NotificationKey)> = self
            .items
            .iter()
            .filter_map(|live| Some((live.deadline_ms?, live.n.key)))
            .filter(|(deadline, _)| *deadline <= mono_ms)
            .collect();
        due.sort_unstable();
        due.into_iter()
            .filter_map(|(_, key)| self.close(key, CloseReason::Expired))
            .collect()
    }

    /// The user chose `action` of the card of `key`. If that still has it, the
    /// same key under the same label, its app is told; and unless the app said
    /// that the notification is `resident`, that ends it.
    ///
    /// Returns the last version there was of a card that is gone now, as
    /// [`Store::dismiss`] does; `None` if it is still there, because it is
    /// resident or no longer has that action.
    pub fn invoke_action(
        &mut self,
        key: NotificationKey,
        action: &NotificationAction,
    ) -> (Option<NotificationKey>, Vec<Change>) {
        let Some(n) = self.card(key).map(|live| &live.n) else {
            return (Some(self.last_of(key)), Vec::new());
        };
        if !n.actions.contains(action) {
            return (None, Vec::new());
        }
        let (now, resident) = (n.key, n.resident);
        let mut changes = vec![Change::ActionInvoked(now, action.key.clone())];
        if resident {
            return (None, changes);
        }
        changes.extend(self.close(now, CloseReason::Dismissed));
        (Some(now), changes)
    }

    /// Dismiss every live notification, **DND-suppressed ones included**:
    /// "clear everything" also clears what is hidden.
    pub fn dismiss_all(&mut self) -> Vec<Change> {
        self.live()
            .into_iter()
            .filter_map(|key| self.close(key, CloseReason::Dismissed))
            .collect()
    }

    /// Every live notification, DND-suppressed ones included.
    #[must_use]
    pub fn live(&self) -> Vec<NotificationKey> {
        self.items.iter().map(|live| live.n.key).collect()
    }

    /// Toggle do-not-disturb and recompute every live notification's
    /// `suppressed` flag. Nothing changes, and nothing is announced, if `on`
    /// is the current state.
    ///
    /// A hidden notification does not count down. One that *becomes visible*
    /// gets a **fresh countdown**, so one posted under DND with a short
    /// timeout isn't instantly expired the moment it surfaces: it counts down
    /// from when the user could first see it. It is announced under the key it
    /// always had, which is how a client tells it from one sent again.
    pub fn set_dnd(&mut self, on: bool, now: impl Into<Now>) -> Vec<Change> {
        let now = now.into();
        if self.dnd == on {
            return Vec::new();
        }
        self.dnd = on;
        let mut changes = vec![Change::DndChanged(on)];
        for live in &mut self.items {
            let suppressed = on && live.n.urgency != Urgency::Critical;
            if suppressed == live.n.suppressed {
                continue;
            }
            live.n.suppressed = suppressed;
            live.arm(now);
            changes.push(if suppressed {
                Change::Suppressed(live.n.key)
            } else {
                Change::Added(live.n.key)
            });
        }
        changes
    }

    pub fn dnd(&self) -> bool {
        self.dnd
    }

    /// Live, not DND-suppressed — what the popup UI should currently show.
    pub fn active(&self) -> Vec<Notification> {
        self.items
            .iter()
            .filter(|live| !live.n.suppressed)
            .map(|live| live.n.clone())
            .collect()
    }

    /// One live, not DND-suppressed notification: what [`Store::active`]
    /// would list for `key`, without cloning the rest.
    pub fn active_one(&self, key: NotificationKey) -> Option<Notification> {
        self.find(key)
            .filter(|live| !live.n.suppressed)
            .map(|live| live.n.clone())
    }

    /// The live notifications DND hides: what [`Store::active`] leaves out, for
    /// a client to tell a hidden card from a closed one.
    pub fn suppressed(&self) -> Vec<NotificationKey> {
        self.items
            .iter()
            .filter(|live| live.n.suppressed)
            .map(|live| live.n.key)
            .collect()
    }

    /// The full "what did I miss" timeline: the bounded closed-history ring
    /// (oldest first) followed by everything still live.
    pub fn history(&self) -> Vec<Notification> {
        self.closed_history
            .iter()
            .cloned()
            .chain(self.items.iter().map(|live| live.n.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHELL: &str = ":1.shell";

    fn store() -> Store {
        Store::new(3)
    }

    /// A request with an action, `timeout` ms long.
    fn timed(timeout: i32) -> Request {
        Request {
            app_name: "app".into(),
            summary: "summary".into(),
            actions: vec![NotificationAction {
                key: "key1".into(),
                label: "Label".into(),
            }],
            expire_timeout: timeout,
            sender: Some(":1.app".into()),
            ..Request::default()
        }
    }

    fn urgent(urgency: Urgency) -> Request {
        Request {
            urgency,
            ..timed(-1)
        }
    }

    fn push(store: &mut Store, request: Request, now: impl Into<Now>) -> NotificationKey {
        store.notify(request, 0, now).0
    }

    fn normal(store: &mut Store) -> NotificationKey {
        push(store, timed(-1), 0)
    }

    fn active(store: &Store) -> Vec<NotificationKey> {
        store.active().iter().map(|n| n.key).collect()
    }

    /// Mutation check: leave `last_seq` alone in `notify`, or have
    /// `created_at_ms` count on from the last one.
    #[test]
    fn every_notify_has_a_later_key_and_the_clocks_own_time() {
        let mut s = store();
        let first = push(&mut s, timed(-1), 1_000);
        let second = push(&mut s, timed(-1), 1_000);
        // The clock was ahead, and is set right.
        let third = push(&mut s, timed(-1), 10);
        let (again, _) = s.notify(timed(-1), first.id, 20);
        assert!(first < second && second < third && third < again);
        assert_eq!(again.id, first.id);
        let times: Vec<u64> = s.active().iter().map(|n| n.created_at_ms).collect();
        assert_eq!(times, [20, 1_000, 10]);
        // Another daemon's keys and ids are none of this one's.
        let mut other = store();
        let theirs = normal(&mut other);
        assert_ne!((theirs.instance, theirs.id), (first.instance, first.id));
    }

    // --- pure functions ---

    #[test]
    fn parse_urgency_defaults_to_normal() {
        assert_eq!(parse_urgency(Some(0)), Urgency::Low);
        assert_eq!(parse_urgency(Some(1)), Urgency::Normal);
        assert_eq!(parse_urgency(Some(2)), Urgency::Critical);
        assert_eq!(parse_urgency(None), Urgency::Normal);
        assert_eq!(
            parse_urgency(Some(200)),
            Urgency::Normal,
            "out-of-range degrades to default"
        );
    }

    #[test]
    fn compute_expire_at_follows_minus_one_zero_positive_semantics() {
        let now = 1_000_000;
        assert_eq!(
            compute_expire_at(Urgency::Normal, -1, now),
            Some(now + SERVER_DEFAULT_EXPIRE_MS),
            "-1 uses the server default"
        );
        assert_eq!(
            compute_expire_at(Urgency::Normal, 0, now),
            None,
            "0 never expires"
        );
        assert_eq!(
            compute_expire_at(Urgency::Normal, 2500, now),
            Some(now + 2500),
            ">0 is a relative ms timeout"
        );
    }

    #[test]
    fn compute_expire_at_critical_never_expires_regardless_of_timeout() {
        let now = 1_000_000;
        for timeout in [-1, 0, 1, 50_000, i32::MIN, i32::MAX] {
            assert_eq!(
                compute_expire_at(Urgency::Critical, timeout, now),
                None,
                "critical ignores expire_timeout={timeout}"
            );
        }
    }

    #[test]
    fn resolve_expire_timeout_handles_adversarial_negatives() {
        // Not just -1: any other negative value degrades to the same
        // server-default behavior instead of wrapping through `as u64`.
        assert_eq!(
            resolve_expire_timeout(i32::MIN),
            Some(SERVER_DEFAULT_EXPIRE_MS)
        );
        assert_eq!(resolve_expire_timeout(-2), Some(SERVER_DEFAULT_EXPIRE_MS));
    }

    // --- expiry ---

    /// Mutation check: have `expire` go by `n.expire_at_ms`, or `arm` count
    /// either deadline from the other clock.
    #[test]
    fn setting_the_clock_neither_hastens_nor_stops_an_expiry() {
        const HOUR: u64 = 3_600_000;
        for stepped in [9 * HOUR, 10 * HOUR, 11 * HOUR] {
            let mut s = store();
            let at = |wall_ms, mono_ms| Now { wall_ms, mono_ms };
            let key = push(&mut s, timed(100), at(10 * HOUR, 1_000));
            assert_eq!(s.active()[0].expire_at_ms, Some(10 * HOUR + 100));
            assert!(s.expire(1_099).is_empty());
            // The clock is set; the pointer passes over the card.
            assert_eq!(s.hold(key, SHELL), Ok(()));
            assert!(s.expire(1_200).is_empty());
            s.release(key, SHELL, at(stepped, 1_200));
            assert_eq!(s.next_deadline(), Some(1_300));
            assert_eq!(s.active()[0].expire_at_ms, Some(stepped + 100));
            assert!(s.expire(1_299).is_empty());
            assert_eq!(s.expire(1_300).len(), 1);
        }
    }

    #[test]
    fn what_is_due_expires_in_order_and_nothing_else_does() {
        let mut s = store();
        let late = push(&mut s, timed(200), 0);
        let early = push(&mut s, timed(100), 0);
        push(&mut s, timed(0), 0);
        push(&mut s, urgent(Urgency::Critical), 0);
        let extended = push(&mut s, timed(100), 0);
        let (extended, _) = s.notify(timed(60_000), extended.id, 10);
        assert_eq!(s.next_deadline(), Some(100));
        let expired = |key| Change::Closed(key, CloseReason::Expired);
        assert_eq!(s.expire(5_000), [expired(early), expired(late)]);
        assert_eq!(s.next_deadline(), Some(60_010));
        assert_eq!(s.expire(60_010), [expired(extended)]);
        assert_eq!((s.next_deadline(), s.live().len()), (None, 2));
    }

    // --- replacing ---

    #[test]
    fn a_replacement_takes_the_place_and_the_id() {
        let mut s = store();
        let (first, other) = (normal(&mut s), normal(&mut s));
        let request = Request {
            summary: "updated".into(),
            ..timed(-1)
        };
        let (key, changes) = s.notify(request, first.id, 10);
        assert_eq!(changes, [Change::Added(key)]);
        assert_eq!(active(&s), [key, other]);
        assert_eq!(s.active()[0].summary, "updated");
        // That version is gone, for all that goes by the version.
        assert_eq!(s.close(first, CloseReason::Dismissed), None);
        assert_eq!(s.active_one(first), None);
        s.hold(first, SHELL).expect("nothing to hold");
        assert!(s.held_by(SHELL).is_empty());
        assert_eq!(s.key_of(first.id), Some(key));
    }

    /// Mutation check: allocate an id whenever nothing is replaced.
    #[test]
    fn a_replacement_of_nothing_has_the_id_it_asked_for() {
        let mut s = store();
        for _ in 0..3 {
            assert_eq!(s.notify(timed(-1), 1234, 0).0.id, 1234);
        }
        assert_eq!(s.active().len(), 1, "one card, not three");
    }

    #[test]
    fn alloc_id_skips_ids_still_in_closed_history() {
        // Simulate a `u32::MAX` wrap landing next_id on an id that is closed
        // but still in the history ring: it must be skipped, not reused.
        let mut s = store();
        let closed = normal(&mut s);
        s.close(closed, CloseReason::Dismissed);
        s.next_id = closed.id; // force the collision
        assert_ne!(normal(&mut s).id, closed.id);
        s.next_id = u32::MAX;
        assert_eq!([normal(&mut s).id, normal(&mut s).id], [u32::MAX, 1]);
    }

    // --- DND ---

    #[test]
    fn dnd_hides_all_but_critical_ones_and_says_so() {
        let mut s = store();
        let shown = normal(&mut s);
        assert_eq!(
            s.set_dnd(true, 0),
            [Change::DndChanged(true), Change::Suppressed(shown)]
        );
        assert!(s.set_dnd(true, 0).is_empty(), "already on");
        let (low, changes) = s.notify(urgent(Urgency::Low), 0, 0);
        assert!(changes.is_empty(), "not announced");
        let (critical, changes) = s.notify(urgent(Urgency::Critical), 0, 0);
        assert_eq!(changes, [Change::Added(critical)]);
        assert_eq!(active(&s), [critical]);
        assert_eq!(s.suppressed(), [shown, low]);
        assert_eq!(s.live().len(), 3);
        // They come back as they were: nobody sent them again.
        assert_eq!(
            s.set_dnd(false, 100),
            [
                Change::DndChanged(false),
                Change::Added(shown),
                Change::Added(low)
            ]
        );
        assert!(s.suppressed().is_empty());
    }

    /// Mutation check: have `notify` say nothing of the card it hides.
    #[test]
    fn a_replacement_that_dnd_hides_takes_the_shown_card_away() {
        let mut s = store();
        s.set_dnd(true, 0);
        let shown = push(&mut s, urgent(Urgency::Critical), 0);
        let (hidden, changes) = s.notify(timed(-1), shown.id, 0);
        assert_eq!(changes, [Change::Suppressed(shown)]);
        let (_, changes) = s.notify(timed(-1), hidden.id, 0);
        assert!(changes.is_empty(), "it was hidden already");
    }

    #[test]
    fn what_dnd_hides_counts_down_only_once_it_shows() {
        let mut s = store();
        push(&mut s, timed(100), 0);
        s.set_dnd(true, 50);
        push(&mut s, timed(200), 60);
        push(&mut s, timed(0), 60);
        assert_eq!(s.next_deadline(), None);
        assert!(s.expire(1_000_000).is_empty());
        s.set_dnd(false, 1_000_000);
        let deadlines: Vec<_> = s.items.iter().map(|live| live.deadline_ms).collect();
        assert_eq!(deadlines, [Some(1_000_100), Some(1_000_200), None]);
    }

    // --- closing, and what is remembered ---

    #[test]
    fn a_closed_one_is_history_unless_transient() {
        let mut s = store();
        let key = normal(&mut s);
        let transient = Request {
            transient: true,
            ..timed(-1)
        };
        let passing = push(&mut s, transient, 0);
        for key in [key, passing] {
            let closed = Change::Closed(key, CloseReason::Dismissed);
            assert_eq!(s.close(key, CloseReason::Dismissed), Some(closed));
            assert_eq!(s.close(key, CloseReason::Dismissed), None, "twice");
        }
        assert!(s.active().is_empty());
        let history: Vec<_> = s.history().iter().map(|n| n.key).collect();
        assert_eq!(history, [key]);
    }

    #[test]
    fn closed_history_ring_bounds_to_max_oldest_first() {
        let mut s = Store::new(2);
        let open = normal(&mut s);
        let keys: Vec<_> = (0..4)
            .map(|_| {
                let key = normal(&mut s);
                s.close(key, CloseReason::Dismissed);
                key
            })
            .collect();
        let history: Vec<_> = s.history().iter().map(|n| n.key).collect();
        assert_eq!(history, [keys[2], keys[3], open], "an open one is not lost");
    }

    /// Mutation check: have `dismiss` go by the key alone, or by the id alone;
    /// or have `notify` carry `since` over from any app, or from none; or have
    /// `last_of` answer with the key it was given, or as if the id were free.
    #[test]
    fn a_dismissal_reaches_an_updated_notification_and_never_another() {
        let by = |app: &str| Request {
            app_name: app.into(),
            ..timed(-1)
        };
        let mut s = store();
        let (first, _) = s.notify(by("mail"), 0, 0);
        let (second, _) = s.notify(by("mail"), first.id, 0);
        let (third, _) = s.notify(by("mail"), first.id, 0);
        assert_eq!(
            s.close(first, CloseReason::Dismissed),
            None,
            "no other call"
        );
        let gone = Some(Change::Closed(third, CloseReason::Dismissed));
        assert_eq!(s.dismiss(second), (third, gone));
        // Told twice: nothing that can have been said of that card is newer.
        let elsewhere = push(&mut s, by("chat"), 0);
        let last = |last: NotificationKey| NotificationKey {
            id: first.id,
            ..last
        };
        assert_eq!(s.dismiss(second), (last(elsewhere), None));
        // Closed, and then sent again: news.
        let (news, _) = s.notify(by("mail"), first.id, 0);
        assert_eq!(s.dismiss(third), (last(elsewhere), None));
        // Another app's, and its own again after that.
        let (other, _) = s.notify(by("bank"), first.id, 0);
        assert_eq!(s.dismiss(first), (news, None));
        let (own, _) = s.notify(by("mail"), first.id, 0);
        assert_eq!(s.dismiss(other), (other, None));
        // Another daemon's.
        let mut theirs = own;
        theirs.instance += 1;
        let (last, change) = s.dismiss(theirs);
        assert!(last.covers(theirs) && change.is_none(), "{last:?}");
        assert_eq!(active(&s), [elsewhere, own]);
    }

    #[test]
    fn dismiss_all_takes_hidden_ones_too() {
        let mut s = store();
        s.set_dnd(true, 0);
        let hidden = normal(&mut s);
        let critical = push(&mut s, urgent(Urgency::Critical), 0);
        let gone = |key| Change::Closed(key, CloseReason::Dismissed);
        assert_eq!(s.dismiss_all(), [gone(hidden), gone(critical)]);
        assert!(s.live().is_empty());
    }

    /// Mutation check: leave the room-making out of `notify`, or the urgency
    /// out of it.
    #[test]
    fn there_are_never_more_than_the_most_there_may_be() {
        let mut s = Store::new(MAX_NOTIFICATIONS);
        let critical = push(&mut s, urgent(Urgency::Critical), 0);
        let oldest = push(&mut s, timed(0), 0);
        for _ in 2..MAX_NOTIFICATIONS {
            push(&mut s, timed(0), 0);
        }
        // One replaced where it stands needs no room, and is not old.
        let (_, changes) = s.notify(timed(0), oldest.id, 0);
        assert_eq!(changes.len(), 1);
        let next = s.live()[2];
        let (key, changes) = s.notify(timed(0), 0, 0);
        let evicted = Change::Closed(next, CloseReason::Expired);
        assert_eq!(changes, [evicted, Change::Added(key)]);
        assert_eq!(s.live().len(), MAX_NOTIFICATIONS);
        for _ in 0..2 * MAX_NOTIFICATIONS {
            push(&mut s, urgent(Urgency::Critical), 0);
        }
        assert_eq!(s.live().len(), MAX_NOTIFICATIONS);
        assert_eq!(
            s.active_one(critical),
            None,
            "critical ones among themselves"
        );
        assert_eq!(s.history().len(), 2 * MAX_NOTIFICATIONS);
    }

    /// Mutation check: drop the `bound` from `notify`.
    #[test]
    fn what_is_stored_is_bounded() {
        let mut s = store();
        let request = Request {
            body: "x".repeat(1_000_000),
            ..timed(-1)
        };
        push(&mut s, request, 0);
        assert_eq!(
            s.active()[0].body.len(),
            icedtea_contract::notifications::MAX_BODY
        );
    }

    // --- actions ---

    fn action(key: &str, label: &str) -> NotificationAction {
        NotificationAction {
            key: key.into(),
            label: label.into(),
        }
    }

    /// Mutation check: drop the test for the action from `invoke_action`.
    #[test]
    fn an_action_ends_the_notification_unless_resident() {
        let mut s = store();
        let with = |resident| Request {
            resident,
            actions: vec![action("key1", "One")],
            ..timed(-1)
        };
        let (once, stays) = (push(&mut s, with(false), 0), push(&mut s, with(true), 0));
        for key in [once, stays] {
            let never_offered = action("never", "One");
            assert_eq!(s.invoke_action(key, &never_offered), (None, vec![]));
        }
        let one = action("key1", "One");
        let invoked = |key| Change::ActionInvoked(key, "key1".into());
        let closed = Change::Closed(once, CloseReason::Dismissed);
        let done = (Some(once), vec![invoked(once), closed]);
        assert_eq!(s.invoke_action(once, &one), done);
        assert_eq!(s.invoke_action(stays, &one), (None, vec![invoked(stays)]));
        let (last, changes) = s.invoke_action(once, &one);
        assert!(last.expect("closed").covers(once) && changes.is_empty());
        assert_eq!(active(&s), [stays]);
    }

    /// An app updates its card faster than a click gets here. What the user
    /// chose is done if it is still what they would choose.
    ///
    /// Mutation check: have `invoke_action` go by the version alone, or by the
    /// action's key without its label; or tell the app of the old version.
    #[test]
    fn an_action_reaches_an_updated_notification_that_still_has_it() {
        let by = |app: &str, label: &str| Request {
            app_name: app.into(),
            actions: vec![action("other", "Other"), action("key1", label)],
            ..timed(-1)
        };
        let mut s = store();
        let (first, _) = s.notify(by("files", "Cancel"), 0, 0);
        let (second, _) = s.notify(by("files", "Delete"), first.id, 0);
        let cancel = action("key1", "Cancel");
        assert_eq!(s.invoke_action(first, &cancel), (None, vec![]));
        assert_eq!(active(&s), [second], "that says something else");
        let (third, _) = s.notify(by("files", "Cancel"), first.id, 0);
        let changes = vec![
            Change::ActionInvoked(third, "key1".into()),
            Change::Closed(third, CloseReason::Dismissed),
        ];
        assert_eq!(s.invoke_action(first, &cancel), (Some(third), changes));
        // Another app's in its place, or its own next one.
        for app in ["bank", "files"] {
            let (other, _) = s.notify(by(app, "Cancel"), first.id, 0);
            let (last, changes) = s.invoke_action(first, &cancel);
            assert!(!last.expect("gone").covers(other) && changes.is_empty());
        }
    }

    // --- holds ---

    /// Mutation check: leave the deadline alone in `hold`.
    #[test]
    fn a_held_notification_outlives_its_deadline_and_then_counts_afresh() {
        let mut s = store();
        let key = push(&mut s, timed(100), 0);
        s.hold(key, SHELL).expect("held");
        s.hold(key, ":1.other").expect("held");
        assert_eq!(s.next_deadline(), None);
        s.release(key, ":1.nobody", 150);
        s.release(key, SHELL, 150);
        assert_eq!(s.next_deadline(), None, "another still holds it");
        s.release(key, ":1.other", 200);
        assert_eq!(s.next_deadline(), Some(300));
        s.release(key, ":1.other", 250);
        assert_eq!(s.next_deadline(), Some(300), "no hold to end");
        s.expire(300);
        assert_eq!(s.hold(key, SHELL), Ok(()), "gone, which is no error");
        assert!(s.held_by(SHELL).is_empty());
    }

    /// Mutation check: drop either test from `hold`.
    #[test]
    fn neither_the_sender_nor_a_crowd_may_hold_it() {
        let mut s = store();
        let key = push(&mut s, timed(100), 0);
        assert_eq!(s.hold(key, ":1.app"), Err(Refused));
        assert_eq!(s.next_deadline(), Some(100));
        for i in 0..MAX_HOLDERS {
            assert_eq!(s.hold(key, &format!(":2.{i}")), Ok(()));
        }
        assert_eq!(s.hold(key, SHELL), Err(Refused));
        assert_eq!(s.hold(key, ":2.0"), Ok(()), "it does already");
    }

    #[test]
    fn a_holder_leaving_the_bus_releases_only_its_own_holds() {
        let mut s = store();
        let (a, b) = (push(&mut s, timed(100), 0), push(&mut s, timed(100), 0));
        for (key, holder) in [(a, SHELL), (b, SHELL), (b, ":1.other")] {
            s.hold(key, holder).expect("held");
        }
        assert_eq!(s.held_by(SHELL), [a, b]);
        s.release_all(SHELL, 500);
        assert_eq!(s.held_by(":1.other"), [b]);
        assert_eq!(s.next_deadline(), Some(600));
    }

    /// Mutation check: have `arm` start a hidden card's clock.
    #[test]
    fn a_hold_survives_dnd_and_ends_with_a_replace() {
        let mut s = store();
        let key = push(&mut s, timed(100), 0);
        s.hold(key, SHELL).expect("held");
        s.set_dnd(true, 10);
        s.set_dnd(false, 20);
        assert_eq!(s.next_deadline(), None, "still held");
        s.set_dnd(true, 30);
        s.release(key, SHELL, 40);
        assert_eq!(s.next_deadline(), None, "hidden");
        s.set_dnd(false, 1_000);
        assert_eq!(s.next_deadline(), Some(1_100));
        s.hold(key, SHELL).expect("held");
        let (again, _) = s.notify(timed(50), key.id, 2_000);
        assert_eq!(s.next_deadline(), Some(2_050));
        s.release(key, SHELL, 2_010);
        assert_eq!(s.next_deadline(), Some(2_050), "about the one before");
        s.hold(again, SHELL).expect("held");
        assert_eq!(s.held_by(SHELL), [again]);
    }
}
