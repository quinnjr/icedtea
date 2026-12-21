//! The pure notification store: live notifications plus a bounded
//! closed-history ring, do-not-disturb suppression, and the id-allocation and
//! expiry-deadline rules the D-Bus layer (`service.rs`, `expiry.rs`) drives.
//! No I/O — mirrors `clipboard/src/history.rs`'s split.

use std::collections::BTreeSet;
use std::sync::LazyLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use icedtea_contract::{CloseReason, IconSource, Notification, NotificationAction, Urgency};

/// Bound on the closed-history ring — oldest entries evicted first once full.
pub const HISTORY_MAX: usize = 200;

/// The most raw image data (`image-data`) kept, over all notifications. A
/// client reads them many at a time (`GetState`, `GetActive`, `GetHistory`),
/// and D-Bus ends at 128 MiB a message: four 4K screenshots would be past it,
/// and no list could be read at all while they lived. Room for the largest
/// image the shell shows, 16 megapixels.
pub const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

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

/// What a mutation produced, so the service layer knows which signal(s) to
/// emit without re-deriving it from a before/after diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Added(u32),
    Closed(u32, CloseReason),
    ActionInvoked(u32, String),
    DndChanged(bool),
    /// A live notification became DND-suppressed (hidden from the active
    /// list) without being closed — the service turns this into an
    /// `org.icedtea.Notifications` `NotificationRemoved` only (no standard
    /// `NotificationClosed`, since the notification is not actually closed),
    /// so a popup UI tracking add/remove stays consistent with `GetActive`.
    Suppressed(u32),
}

/// What `Store::set_dnd` changed: the new toggle value plus which live
/// notifications crossed the visibility boundary, so the service can cancel
/// or (re-)arm expiry and emit the matching add/remove signals (see the
/// design spec's DND<->expiry coordination).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DndChange {
    pub on: bool,
    /// Ids that became suppressed (were visible, now hidden): cancel their
    /// expiry tick and emit a removal.
    pub newly_suppressed: Vec<u32>,
    /// Ids that became visible (were hidden, now shown), each paired with a
    /// freshly-recomputed deadline (a full countdown from "now", so a
    /// notification that sat out DND isn't instantly expired): re-arm expiry
    /// and emit an add.
    pub newly_visible: Vec<(u32, Option<u64>)>,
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
}

impl Live {
    /// Start its countdown afresh from `now`, unless it is held, and then
    /// it has no deadline until the last hold goes. Returns the deadline.
    fn arm(&mut self, now: Now) -> Option<u64> {
        let timeout = self.timeout_ms.filter(|_| self.holders.is_empty());
        self.n.expire_at_ms = timeout.map(|t| now.wall_ms.saturating_add(t));
        self.deadline_ms = timeout.map(|t| now.mono_ms.saturating_add(t));
        self.deadline_ms
    }
}

/// What a hold or a release changed, for the service to pass on to the
/// expiry worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldChange {
    /// The notification is now held: cancel its expiry tick.
    Held,
    /// Its last hold went: arm this deadline (`None` when it never expires,
    /// or is hidden by DND and starts counting when that lifts).
    Released(Option<u64>),
    /// Nothing to do: not live, or held (or not) already.
    Unchanged,
    /// The notification's own sender may not hold it.
    Refused,
}

/// Live notifications (insertion order) plus a bounded closed-history ring,
/// and the session's do-not-disturb toggle.
pub struct Store {
    items: Vec<Live>,
    closed_history: std::collections::VecDeque<Notification>,
    history_max: usize,
    next_id: u32,
    dnd: bool,
    /// The last `created_at_ms` given out ([`Store::sent_at`]).
    last_sent_ms: u64,
}

impl Store {
    pub fn new(history_max: usize) -> Self {
        Store {
            items: Vec::new(),
            closed_history: std::collections::VecDeque::new(),
            history_max,
            next_id: 1,
            dnd: false,
            last_sent_ms: 0,
        }
    }

    /// The `created_at_ms` of a notification sent now: the time, or just past
    /// the last one given out if the clock has not moved since (or was set
    /// back). Clients order cards by it and tell a notification sent again
    /// from one they know by it, so no two may share it, nor a newer one have
    /// an older time.
    fn sent_at(&mut self, now_ms: u64) -> u64 {
        self.last_sent_ms = now_ms.max(self.last_sent_ms.saturating_add(1));
        self.last_sent_ms
    }

    /// Keep to [`MAX_IMAGE_BYTES`]: the oldest notifications, closed ones
    /// first, lose their image data for the newest to have theirs. A client
    /// that has shown one has its image already.
    fn bound_images(&mut self) {
        let mut live: Vec<&mut Notification> =
            self.items.iter_mut().map(|live| &mut live.n).collect();
        live.sort_by_key(|n| std::cmp::Reverse(n.created_at_ms));
        let mut room = MAX_IMAGE_BYTES;
        for n in live.into_iter().chain(self.closed_history.iter_mut().rev()) {
            if let IconSource::Pixels { data, .. } = &n.icon {
                match room.checked_sub(data.len()) {
                    Some(left) => room = left,
                    None => n.icon = IconSource::None,
                }
            }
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
            // Skip 0 (spec requires nonzero), any still-live id, and any id
            // still in closed_history — after a `u32::MAX` wrap a reused id
            // that collided with a closed-history entry would let two
            // distinct notifications share an id in the same session.
            if id != 0
                && !self.items.iter().any(|live| live.n.id == id)
                && !self.closed_history.iter().any(|n| n.id == id)
            {
                return id;
            }
        }
    }

    /// `replaces_id != 0` updates that entry in place (same id, spec
    /// semantics) — the standard re-notify path (e.g. a download-progress
    /// notification updating its percentage) — rather than removing+re-adding,
    /// so identity is stable for the popup UI's animation state. If
    /// `replaces_id` doesn't match a live notification (already closed, or
    /// never existed), a fresh one is allocated instead — matching the D-Bus
    /// spec's own fallback.
    ///
    /// Returns `(id, suppressed, deadline_ms)`: `suppressed` tells the
    /// service whether the notification is currently DND-hidden (so it must
    /// *not* emit `NotificationAdded` nor arm expiry — a suppressed
    /// notification neither shows nor counts down while hidden), and
    /// `deadline_ms` is the deadline to arm when it *is* visible (as every
    /// deadline this store returns, in [`Now::mono_ms`]).
    #[allow(clippy::too_many_arguments)]
    pub fn notify(
        &mut self,
        app_name: String,
        replaces_id: u32,
        icon: IconSource,
        summary: String,
        body: String,
        actions: Vec<NotificationAction>,
        urgency: Urgency,
        category: Option<String>,
        resident: bool,
        transient: bool,
        expire_timeout: i32,
        now: impl Into<Now>,
    ) -> (u32, bool, Option<u64>) {
        let now = now.into();
        // Relative to an epoch of 0, a deadline is the timeout itself.
        let timeout_ms = compute_expire_at(urgency, expire_timeout, 0);
        let suppressed = self.dnd && urgency != Urgency::Critical;
        let created_at_ms = self.sent_at(now.wall_ms);

        if replaces_id != 0
            && let Some(live) = self.find_mut(replaces_id)
        {
            // Holds stay: they are about the card under this id (the pointer
            // is still on it), whatever it now says.
            live.timeout_ms = timeout_ms;
            let deadline_ms = live.arm(now);
            let existing = &mut live.n;
            existing.app_name = app_name;
            existing.icon = icon;
            existing.summary = summary;
            existing.body = body;
            existing.actions = actions;
            existing.urgency = urgency;
            existing.category = category;
            existing.resident = resident;
            existing.transient = transient;
            existing.created_at_ms = created_at_ms;
            existing.suppressed = suppressed;
            let id = existing.id;
            self.bound_images();
            return (id, suppressed, deadline_ms);
        }

        let id = self.alloc_id();
        let notification = Notification {
            id,
            app_name,
            icon,
            summary,
            body,
            actions,
            urgency,
            category,
            resident,
            transient,
            created_at_ms,
            expire_at_ms: None,
            suppressed,
        };
        let mut live = Live {
            n: notification,
            timeout_ms,
            deadline_ms: None,
            sender: None,
            holders: BTreeSet::new(),
        };
        let deadline_ms = live.arm(now);
        self.items.push(live);
        self.bound_images();
        (id, suppressed, deadline_ms)
    }

    fn find(&self, id: u32) -> Option<&Live> {
        self.items.iter().find(|live| live.n.id == id)
    }

    fn find_mut(&mut self, id: u32) -> Option<&mut Live> {
        self.items.iter_mut().find(|live| live.n.id == id)
    }

    /// Record who sent (or last replaced) `id`: the one bus name that may
    /// not hold it, so a hold it had from before ends. Returns the deadline
    /// to arm.
    pub fn sent_by(&mut self, id: u32, sender: Option<String>, now: impl Into<Now>) -> Option<u64> {
        let live = self.find_mut(id)?;
        live.sender = sender;
        let held = live
            .sender
            .as_ref()
            .is_some_and(|sender| live.holders.remove(sender));
        if held {
            live.arm(now.into());
        }
        live.deadline_ms
    }

    /// `holder` stops `id` from expiring until it [`Store::release`]s it (or
    /// leaves the bus, see [`Store::release_all`]). Holds only stop the
    /// clock: anything may still close the notification.
    pub fn hold(&mut self, id: u32, holder: &str) -> HoldChange {
        let Some(live) = self.find_mut(id) else {
            return HoldChange::Unchanged;
        };
        if live.sender.as_deref() == Some(holder) {
            return HoldChange::Refused;
        }
        let first = live.holders.is_empty();
        live.holders.insert(holder.to_owned());
        if !first {
            return HoldChange::Unchanged;
        }
        live.n.expire_at_ms = None;
        live.deadline_ms = None;
        HoldChange::Held
    }

    /// Drop `holder`'s hold on `id`. With the last one the countdown starts
    /// afresh: what was held had not been seen, or was being read.
    pub fn release(&mut self, id: u32, holder: &str, now: impl Into<Now>) -> HoldChange {
        let Some(live) = self.find_mut(id) else {
            return HoldChange::Unchanged;
        };
        if !live.holders.remove(holder) || !live.holders.is_empty() {
            return HoldChange::Unchanged;
        }
        let deadline_ms = live.arm(now.into());
        HoldChange::Released(deadline_ms.filter(|_| !live.n.suppressed))
    }

    /// `holder` left the bus: drop every hold it had. Each id that is no
    /// longer held, with the deadline to arm.
    pub fn release_all(&mut self, holder: &str, now: impl Into<Now>) -> Vec<(u32, Option<u64>)> {
        let now = now.into();
        self.held_by(holder)
            .into_iter()
            .filter_map(|id| match self.release(id, holder, now) {
                HoldChange::Released(deadline) => Some((id, deadline)),
                _ => None,
            })
            .collect()
    }

    /// The ids `holder` holds.
    #[must_use]
    pub fn held_by(&self, holder: &str) -> Vec<u32> {
        self.items
            .iter()
            .filter(|live| live.holders.contains(holder))
            .map(|live| live.n.id)
            .collect()
    }

    /// Whether `id` is live and shown (not DND-suppressed): what a client
    /// tracking `GetActive` currently has on screen.
    #[must_use]
    pub fn is_visible(&self, id: u32) -> bool {
        self.find(id).is_some_and(|live| !live.n.suppressed)
    }

    /// Close a live notification. A no-op (`None`) if `id` isn't live —
    /// already closed, or never existed — so a stale expiry-worker pop or a
    /// double `CloseNotification` call is harmless.
    pub fn close(&mut self, id: u32, reason: CloseReason) -> Option<Change> {
        let pos = self.items.iter().position(|live| live.n.id == id)?;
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
        Some(Change::Closed(id, reason))
    }

    /// Expire a notification **only if** its *current* stored deadline is
    /// actually due at `mono_ms` ([`Now::mono_ms`], the clock the worker's own
    /// timer runs on, so what it pops as due is due here) — the expiry worker
    /// calls this instead of `close(id, Expired)` on a popped heap entry so a
    /// stale deadline can't wrongly close a notification whose deadline
    /// changed after the entry was scheduled. Skips closing when the notification: is no longer live
    /// (already closed — the entry is simply gone, no wrong-reason close);
    /// was replaced to never-expire, or is held (no deadline); was extended
    /// (a later heap entry will handle it); or is
    /// currently DND-suppressed (a hidden notification must not expire —
    /// its countdown is re-armed fresh when DND lifts).
    pub fn close_if_due(&mut self, id: u32, mono_ms: u64) -> Option<Change> {
        let live = self.find(id)?;
        match live.deadline_ms {
            Some(deadline) if !live.n.suppressed && deadline <= mono_ms => {
                self.close(id, CloseReason::Expired)
            }
            _ => None,
        }
    }

    /// Record that an action was invoked on a still-live notification.
    /// `None` if `id` isn't live.
    pub fn invoke_action(&mut self, id: u32, key: &str) -> Option<Change> {
        self.find(id)?;
        Some(Change::ActionInvoked(id, key.to_string()))
    }

    /// The `resident` hint of a live notification, or `None` if `id` isn't
    /// live. `resident == false` means the notification is removed once one
    /// of its actions is invoked; `true` keeps it up.
    pub fn is_resident(&self, id: u32) -> Option<bool> {
        self.find(id).map(|live| live.n.resident)
    }

    /// Every live notification's id, **including DND-suppressed ones** —
    /// unlike [`active`](Self::active), which hides suppressed entries. Used
    /// by `DismissAll` so a "clear everything" also clears notifications
    /// hidden behind do-not-disturb.
    pub fn live_ids(&self) -> Vec<u32> {
        self.items.iter().map(|live| live.n.id).collect()
    }

    /// Toggle do-not-disturb and recompute every live notification's
    /// `suppressed` flag, reporting which notifications crossed the
    /// visibility boundary so the service can cancel/re-arm expiry and emit
    /// the matching signals. `None` if `on` matches the current state (no
    /// real change, so the service layer shouldn't emit anything).
    ///
    /// A notification that *becomes visible* (DND turned off) gets a **fresh
    /// countdown**, so one posted under DND with a short timeout isn't
    /// instantly expired the moment it surfaces: it counts down from when the
    /// user could first see it. Its `created_at_ms` stays what it was: that
    /// moves only when its app notifies again, which is how a client tells a
    /// re-sent notification from one it has already shown.
    pub fn set_dnd(&mut self, on: bool, now: impl Into<Now>) -> Option<DndChange> {
        let now = now.into();
        if self.dnd == on {
            return None;
        }
        self.dnd = on;
        let dnd = self.dnd;
        let mut newly_suppressed = Vec::new();
        let mut newly_visible = Vec::new();
        for live in &mut self.items {
            let n = &mut live.n;
            let want_suppressed = dnd && n.urgency != Urgency::Critical;
            if want_suppressed == n.suppressed {
                continue;
            }
            if want_suppressed {
                n.suppressed = true;
                newly_suppressed.push(n.id);
            } else {
                n.suppressed = false;
                // A fresh countdown for what sat out DND (none for what
                // never expires, or is held).
                let deadline_ms = live.arm(now);
                newly_visible.push((live.n.id, deadline_ms));
            }
        }
        Some(DndChange {
            on,
            newly_suppressed,
            newly_visible,
        })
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
    /// would list for `id`, without cloning the rest.
    pub fn active_one(&self, id: u32) -> Option<Notification> {
        self.find(id)
            .filter(|live| !live.n.suppressed)
            .map(|live| live.n.clone())
    }

    /// The live notifications DND hides, as `(id, created_at_ms)`: what
    /// [`Store::active`] leaves out, for a client to tell a hidden card from
    /// a closed one.
    pub fn suppressed(&self) -> Vec<(u32, u64)> {
        self.items
            .iter()
            .filter(|live| live.n.suppressed)
            .map(|live| (live.n.id, live.n.created_at_ms))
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

    fn n(id: u32) -> NotificationAction {
        NotificationAction {
            key: format!("key{id}"),
            label: format!("Label {id}"),
        }
    }

    fn store() -> Store {
        Store::new(3)
    }

    fn push(store: &mut Store, urgency: Urgency, now_ms: u64) -> u32 {
        store
            .notify(
                "app".into(),
                0,
                IconSource::None,
                "summary".into(),
                "body".into(),
                vec![n(1)],
                urgency,
                None,
                false,
                false,
                -1,
                now_ms,
            )
            .0
    }

    /// Mutation check: have `sent_at` return `now_ms`.
    #[test]
    fn every_notify_is_newer_than_the_last_whatever_the_clock_does() {
        let mut store = store();
        let created = |store: &Store, id| store.find(id).expect("live").n.created_at_ms;
        let first = push(&mut store, Urgency::Normal, 1_000);
        let second = push(&mut store, Urgency::Normal, 1_000);
        // The clock is set back.
        let third = push(&mut store, Urgency::Normal, 10);
        assert_eq!(created(&store, first), 1_000);
        assert_eq!(created(&store, second), 1_001);
        assert_eq!(created(&store, third), 1_002);
        // The deadline is still the clock's.
        assert_eq!(
            store.find(third).expect("live").n.expire_at_ms,
            Some(10 + SERVER_DEFAULT_EXPIRE_MS)
        );
        // An update in place is as new as any.
        let id = store
            .notify(
                "app".into(),
                first,
                IconSource::None,
                "summary".into(),
                "body".into(),
                Vec::new(),
                Urgency::Normal,
                None,
                false,
                false,
                -1,
                1_002,
            )
            .0;
        assert_eq!((id, created(&store, first)), (first, 1_003));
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

    // --- the two clocks ---

    /// Mutation check: have `close_if_due` compare `n.expire_at_ms`, or `arm`
    /// count either deadline from the other clock.
    #[test]
    fn setting_the_clock_neither_hastens_nor_stops_an_expiry() {
        const HOUR: u64 = 3_600_000;
        for stepped in [10 * HOUR - HOUR, 10 * HOUR, 10 * HOUR + HOUR] {
            let mut s = store();
            let at = |wall_ms, mono_ms| Now { wall_ms, mono_ms };
            let id = timed(&mut s, 100, at(10 * HOUR, 1_000));
            let says = |s: &Store| s.find(id).expect("live").n.expire_at_ms;
            assert_eq!(says(&s), Some(10 * HOUR + 100));
            assert_eq!(s.close_if_due(id, 1_099), None);
            // The clock is set; the pointer passes over the card.
            s.hold(id, ":1.shell");
            assert_eq!(s.close_if_due(id, 1_200), None);
            assert_eq!(
                s.release(id, ":1.shell", at(stepped, 1_200)),
                HoldChange::Released(Some(1_300))
            );
            assert_eq!(says(&s), Some(stepped + 100), "in the clock's new time");
            assert_eq!(s.close_if_due(id, 1_299), None);
            assert!(s.close_if_due(id, 1_300).is_some());
        }
    }

    // --- Store::notify / replace-in-place ---

    #[test]
    fn notify_replace_in_place_keeps_same_id_and_refires_added() {
        let mut s = store();
        let id = push(&mut s, Urgency::Normal, 0);
        let (replaced_id, suppressed, _) = s.notify(
            "app".into(),
            id,
            IconSource::None,
            "updated summary".into(),
            "updated body".into(),
            vec![],
            Urgency::Normal,
            None,
            false,
            false,
            -1,
            10,
        );
        assert_eq!(replaced_id, id, "replace keeps the same id");
        assert!(!suppressed, "not DND-suppressed");
        assert_eq!(s.active().len(), 1, "still exactly one live notification");
        assert_eq!(s.active()[0].summary, "updated summary");
    }

    #[test]
    fn notify_replaces_id_not_live_allocates_fresh() {
        let mut s = store();
        let (id, suppressed, _) = s.notify(
            "app".into(),
            999, // nothing has this id yet
            IconSource::None,
            "s".into(),
            "b".into(),
            vec![],
            Urgency::Normal,
            None,
            false,
            false,
            -1,
            0,
        );
        assert_ne!(id, 0);
        assert!(!suppressed);
    }

    #[test]
    fn alloc_id_skips_ids_still_in_closed_history() {
        // Simulate a `u32::MAX` wrap landing next_id on an id that is closed
        // but still in the history ring: it must be skipped, not reused.
        let mut s = store();
        let closed = push(&mut s, Urgency::Normal, 0);
        s.close(closed, CloseReason::Dismissed);
        assert!(
            s.history().iter().any(|n| n.id == closed),
            "still in history"
        );
        s.next_id = closed; // force the collision
        let fresh = push(&mut s, Urgency::Normal, 0);
        assert_ne!(
            fresh, closed,
            "must not reuse an id still held in closed_history"
        );
    }

    #[test]
    fn notify_ids_are_nonzero_and_monotonic() {
        let mut s = store();
        let a = push(&mut s, Urgency::Normal, 0);
        let b = push(&mut s, Urgency::Normal, 0);
        assert_ne!(a, 0);
        assert_ne!(b, 0);
        assert!(b > a);
    }

    // --- DND ---

    #[test]
    fn dnd_suppresses_normal_and_low_but_never_critical() {
        let mut s = store();
        s.set_dnd(true, 0);
        let low = push(&mut s, Urgency::Low, 0);
        let normal = push(&mut s, Urgency::Normal, 0);
        let critical = push(&mut s, Urgency::Critical, 0);
        let active_ids: Vec<u32> = s.active().iter().map(|n| n.id).collect();
        assert!(!active_ids.contains(&low));
        assert!(!active_ids.contains(&normal));
        assert!(active_ids.contains(&critical), "critical always surfaces");
    }

    #[test]
    fn dnd_toggle_off_unsuppresses_without_readding() {
        let mut s = store();
        s.set_dnd(true, 0);
        let id = push(&mut s, Urgency::Normal, 0);
        assert!(s.active().is_empty());
        let dc = s.set_dnd(false, 100).expect("state changed");
        assert!(!dc.on);
        assert!(dc.newly_suppressed.is_empty());
        assert_eq!(dc.newly_visible.len(), 1);
        assert_eq!(
            dc.newly_visible[0].0, id,
            "the suppressed one became visible"
        );
        let active = s.active();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, id, "same id, not a new notification");
    }

    #[test]
    fn set_dnd_to_current_state_is_a_noop() {
        let mut s = store();
        assert!(s.set_dnd(false, 0).is_none(), "already off");
        s.set_dnd(true, 0);
        assert!(s.set_dnd(true, 0).is_none(), "already on");
    }

    #[test]
    fn dnd_off_gives_a_fresh_countdown_from_now_not_the_stale_deadline() {
        // Posted under DND at t=0 with the server-default timeout, which is
        // then its deadline. Lift DND far later (t=1_000_000): the notification
        // must not be already-past-due; its countdown restarts from now.
        let mut s = store();
        s.set_dnd(true, 0);
        let id = push(&mut s, Urgency::Normal, 0); // due at SERVER_DEFAULT_EXPIRE_MS
        let dc = s.set_dnd(false, 1_000_000).expect("state changed");
        let (vid, new_deadline) = dc.newly_visible[0];
        assert_eq!(vid, id);
        assert_eq!(
            new_deadline,
            Some(1_000_000 + SERVER_DEFAULT_EXPIRE_MS),
            "fresh countdown from the un-suppress moment, not the stale t=0 deadline"
        );
        // And the stored deadline is not in the past relative to un-suppress.
        assert!(s.active()[0].expire_at_ms.unwrap() > 1_000_000);
    }

    #[test]
    fn dnd_off_keeps_never_expire_as_never_expire() {
        let mut s = store();
        s.set_dnd(true, 0);
        // expire_timeout 0 => never expires
        let (id, _, _) = s.notify(
            "app".into(),
            0,
            IconSource::None,
            "s".into(),
            "b".into(),
            vec![],
            Urgency::Normal,
            None,
            false,
            false,
            0,
            0,
        );
        let dc = s.set_dnd(false, 500).expect("changed");
        assert_eq!(
            dc.newly_visible,
            vec![(id, None)],
            "never-expire stays never-expire"
        );
    }

    #[test]
    fn dnd_on_reports_newly_suppressed_ids() {
        let mut s = store();
        let normal = push(&mut s, Urgency::Normal, 0);
        let critical = push(&mut s, Urgency::Critical, 0);
        let dc = s.set_dnd(true, 0).expect("changed");
        assert_eq!(
            dc.newly_suppressed,
            vec![normal],
            "only the normal one is hidden"
        );
        assert!(dc.newly_visible.is_empty());
        assert!(
            s.active().iter().any(|n| n.id == critical),
            "critical stays visible"
        );
    }

    // --- close ---

    #[test]
    fn close_on_already_closed_id_is_a_noop() {
        let mut s = store();
        let id = push(&mut s, Urgency::Normal, 0);
        assert!(s.close(id, CloseReason::Dismissed).is_some());
        assert_eq!(
            s.close(id, CloseReason::Dismissed),
            None,
            "second close is a no-op"
        );
    }

    #[test]
    fn close_moves_entry_into_history_and_removes_from_active() {
        let mut s = store();
        let id = push(&mut s, Urgency::Normal, 0);
        s.close(id, CloseReason::Dismissed);
        assert!(s.active().is_empty());
        assert!(s.history().iter().any(|n| n.id == id));
    }

    #[test]
    fn close_skips_history_for_transient_notifications() {
        let mut s = store();
        let (id, _, _) = s.notify(
            "app".into(),
            0,
            IconSource::None,
            "s".into(),
            "b".into(),
            vec![],
            Urgency::Normal,
            None,
            false,
            true, // transient
            -1,
            0,
        );
        s.close(id, CloseReason::Dismissed);
        assert!(
            !s.history().iter().any(|n| n.id == id),
            "transient never enters history"
        );
    }

    // --- closed-history ring ---

    #[test]
    fn closed_history_ring_bounds_to_max_oldest_first() {
        let mut s = Store::new(2);
        let mut ids = vec![];
        for i in 0..4 {
            let id = push(&mut s, Urgency::Normal, i);
            s.close(id, CloseReason::Dismissed);
            ids.push(id);
        }
        let history = s.history();
        assert_eq!(history.len(), 2, "ring bounded to history_max");
        assert_eq!(
            history[0].id, ids[2],
            "oldest evicted, ring keeps the newest 2, oldest-first"
        );
        assert_eq!(history[1].id, ids[3]);
    }

    #[test]
    fn closed_history_never_evicts_a_still_open_notification() {
        let mut s = Store::new(1);
        let open_id = push(&mut s, Urgency::Normal, 0);
        for i in 1..5 {
            let id = push(&mut s, Urgency::Normal, i);
            s.close(id, CloseReason::Dismissed);
        }
        // The ring bound only applies to closed_history; the still-open
        // notification is never touched by eviction.
        assert!(s.active().iter().any(|n| n.id == open_id));
        assert!(s.history().iter().any(|n| n.id == open_id));
    }

    // --- invoke_action ---

    #[test]
    fn invoke_action_on_live_id_returns_change() {
        let mut s = store();
        let id = push(&mut s, Urgency::Normal, 0);
        assert_eq!(
            s.invoke_action(id, "key1"),
            Some(Change::ActionInvoked(id, "key1".into()))
        );
    }

    #[test]
    fn invoke_action_on_missing_id_is_none() {
        let mut s = store();
        assert_eq!(s.invoke_action(12345, "key1"), None);
    }

    // --- close_if_due (stale-deadline guard) ---

    #[test]
    fn close_if_due_closes_a_genuinely_due_notification() {
        let mut s = store();
        let id = push(&mut s, Urgency::Normal, 0); // due at SERVER_DEFAULT_EXPIRE_MS
        assert_eq!(
            s.close_if_due(id, SERVER_DEFAULT_EXPIRE_MS),
            Some(Change::Closed(id, CloseReason::Expired)),
            "deadline reached => Expired"
        );
        assert!(s.active().is_empty());
    }

    #[test]
    fn close_if_due_skips_when_deadline_extended_by_replace() {
        // Stale heap entry pops at the old deadline, but a replace-in-place
        // pushed the deadline out — the old entry must not expire it.
        let mut s = store();
        let id = push(&mut s, Urgency::Normal, 0); // due at SERVER_DEFAULT_EXPIRE_MS
        // Replace with a much longer timeout; new deadline 10 + 60_000.
        s.notify(
            "app".into(),
            id,
            IconSource::None,
            "s".into(),
            "b".into(),
            vec![],
            Urgency::Normal,
            None,
            false,
            false,
            60_000,
            10,
        );
        assert_eq!(
            s.close_if_due(id, SERVER_DEFAULT_EXPIRE_MS),
            None,
            "extended deadline not yet due"
        );
        assert!(s.active().iter().any(|n| n.id == id), "still live");
    }

    #[test]
    fn close_if_due_skips_when_replaced_to_never_expire() {
        let mut s = store();
        let id = push(&mut s, Urgency::Normal, 0); // due at SERVER_DEFAULT_EXPIRE_MS
        s.notify(
            "app".into(),
            id,
            IconSource::None,
            "s".into(),
            "b".into(),
            vec![],
            Urgency::Normal,
            None,
            false,
            false,
            0, /* never */
            10,
        );
        assert_eq!(
            s.close_if_due(id, 1_000_000),
            None,
            "never-expire is never due"
        );
        assert!(s.active().iter().any(|n| n.id == id));
    }

    #[test]
    fn close_if_due_on_already_closed_id_is_a_noop() {
        let mut s = store();
        let id = push(&mut s, Urgency::Normal, 0);
        s.close(id, CloseReason::Dismissed);
        assert_eq!(
            s.close_if_due(id, 1_000_000),
            None,
            "already gone, no wrong-reason close"
        );
    }

    #[test]
    fn close_if_due_skips_a_suppressed_notification() {
        // A hidden (DND-suppressed) notification must not expire while hidden.
        let mut s = store();
        s.set_dnd(true, 0);
        let id = push(&mut s, Urgency::Normal, 0); // suppressed
        assert_eq!(
            s.close_if_due(id, 1_000_000),
            None,
            "suppressed never expires while hidden"
        );
        assert!(s.live_ids().contains(&id), "still live");
    }

    // --- live_ids / is_resident ---

    #[test]
    fn live_ids_includes_dnd_suppressed_entries() {
        let mut s = store();
        s.set_dnd(true, 0);
        let hidden = push(&mut s, Urgency::Normal, 0);
        let critical = push(&mut s, Urgency::Critical, 0);
        assert!(
            s.active().iter().all(|n| n.id != hidden),
            "hidden from active()"
        );
        let ids = s.live_ids();
        assert!(ids.contains(&hidden), "but present in live_ids()");
        assert!(ids.contains(&critical));
    }

    #[test]
    fn is_resident_reports_the_hint() {
        let mut s = store();
        let (resident_id, _, _) = s.notify(
            "app".into(),
            0,
            IconSource::None,
            "s".into(),
            "b".into(),
            vec![],
            Urgency::Normal,
            None,
            true, /* resident */
            false,
            -1,
            0,
        );
        let non_resident = push(&mut s, Urgency::Normal, 0);
        assert_eq!(s.is_resident(resident_id), Some(true));
        assert_eq!(s.is_resident(non_resident), Some(false));
        assert_eq!(s.is_resident(999), None, "unknown id");
    }

    fn timed(s: &mut Store, timeout: i32, now: impl Into<Now>) -> u32 {
        let now = now.into();
        let (id, _, _) = s.notify(
            "app".into(),
            0,
            IconSource::None,
            "summary".into(),
            "body".into(),
            vec![],
            Urgency::Normal,
            None,
            false,
            false,
            timeout,
            now,
        );
        s.sent_by(id, Some(":1.app".into()), now);
        id
    }

    /// Mutation check: leave the deadline alone in `hold` and it closes at
    /// 150.
    #[test]
    fn a_held_notification_outlives_its_deadline_and_then_counts_afresh() {
        let mut s = store();
        let id = timed(&mut s, 100, 0);
        assert_eq!(s.hold(id, ":1.shell"), HoldChange::Held);
        assert_eq!(s.hold(id, ":1.shell"), HoldChange::Unchanged);
        assert_eq!(s.close_if_due(id, 150), None);
        assert_eq!(s.release(id, ":1.other", 200), HoldChange::Unchanged);
        assert_eq!(
            s.release(id, ":1.shell", 200),
            HoldChange::Released(Some(300))
        );
        // A second release does not push the deadline out again.
        assert_eq!(s.release(id, ":1.shell", 250), HoldChange::Unchanged);
        assert_eq!(s.close_if_due(id, 299), None);
        assert_eq!(
            s.close_if_due(id, 300),
            Some(Change::Closed(id, CloseReason::Expired))
        );
        assert_eq!(s.hold(id, ":1.shell"), HoldChange::Unchanged, "gone");
    }

    /// Mutation check: drop the sender test in `hold`.
    #[test]
    fn the_sender_cannot_hold_its_own_notification() {
        let mut s = store();
        let id = timed(&mut s, 100, 0);
        assert_eq!(s.hold(id, ":1.app"), HoldChange::Refused);
        assert!(s.close_if_due(id, 100).is_some());
        // Nor by taking over one it already holds.
        let id = timed(&mut s, 100, 0);
        assert_eq!(s.hold(id, ":1.other"), HoldChange::Held);
        assert_eq!(s.sent_by(id, Some(":1.other".into()), 50), Some(150));
        assert_eq!(s.hold(id, ":1.other"), HoldChange::Refused);
    }

    #[test]
    fn a_holder_leaving_the_bus_releases_only_its_own_holds() {
        let mut s = store();
        let (a, b) = (timed(&mut s, 100, 0), timed(&mut s, 100, 0));
        s.hold(a, ":1.shell");
        s.hold(b, ":1.shell");
        s.hold(b, ":1.other");
        assert_eq!(s.release_all(":1.shell", 500), vec![(a, Some(600))]);
        assert_eq!(s.close_if_due(b, 10_000), None, "another still holds it");
        assert_eq!(s.release_all(":1.other", 700), vec![(b, Some(800))]);
    }

    #[test]
    fn a_hold_survives_a_replace_and_dnd() {
        let mut s = store();
        let id = timed(&mut s, 100, 0);
        s.hold(id, ":1.shell");
        let (same, _, deadline) = s.notify(
            "app".into(),
            id,
            IconSource::None,
            "new".into(),
            "body".into(),
            vec![],
            Urgency::Normal,
            None,
            false,
            false,
            50,
            10,
        );
        assert_eq!((same, deadline), (id, None), "still held");
        s.set_dnd(true, 20);
        // Released while hidden: nothing to arm until DND lifts.
        assert_eq!(s.release(id, ":1.shell", 30), HoldChange::Released(None));
        let change = s.set_dnd(false, 1000).expect("toggled");
        assert_eq!(change.newly_visible, vec![(id, Some(1050))]);
    }

    /// Mutation check: reset `created_at_ms` in `set_dnd` and a client can no
    /// longer tell this from the app notifying again.
    #[test]
    fn dnd_leaves_the_creation_time_alone() {
        let mut s = store();
        let id = timed(&mut s, 100, 5);
        s.set_dnd(true, 10);
        assert_eq!(s.suppressed(), vec![(id, 5)]);
        s.set_dnd(false, 1000);
        assert_eq!(s.active_one(id).map(|n| n.created_at_ms), Some(5));
        assert!(s.suppressed().is_empty());
    }

    /// Mutation check: drop either call of `bound_images`, or the sort (the
    /// first was updated last, and is the newest).
    #[test]
    fn the_images_of_the_oldest_make_room_for_the_newest() {
        let mut s = Store::new(10);
        let third = MAX_IMAGE_BYTES / 3;
        let send = |s: &mut Store, replaces: u32, bytes: usize, at: u64| {
            let icon = IconSource::Pixels {
                width: 1,
                height: 1,
                rowstride: 4,
                has_alpha: true,
                bits_per_sample: 8,
                channels: 4,
                data: vec![0; bytes],
            };
            let (app, title) = ("app".to_string(), "title".to_string());
            s.notify(
                app,
                replaces,
                icon,
                title,
                String::new(),
                vec![],
                Urgency::Normal,
                None,
                false,
                false,
                0,
                at,
            )
            .0
        };
        let with_image = |s: &Store| -> Vec<u32> {
            s.history()
                .iter()
                .filter(|n| matches!(n.icon, IconSource::Pixels { .. }))
                .map(|n| n.id)
                .collect()
        };
        let a = send(&mut s, 0, third, 1);
        let b = send(&mut s, 0, third, 2);
        let c = send(&mut s, 0, third, 3);
        assert_eq!(with_image(&s), [a, b, c], "they just fit");
        send(&mut s, a, third, 4);
        let d = send(&mut s, 0, third, 5);
        assert_eq!(with_image(&s), [a, c, d], "b is the oldest now");
        s.close(d, CloseReason::Dismissed);
        send(&mut s, c, 2 * third, 6);
        assert_eq!(with_image(&s), [a, c], "a closed one goes first");
        let whole = send(&mut s, 0, MAX_IMAGE_BYTES, 7);
        assert_eq!(with_image(&s), [whole], "one may take it all");
        assert_eq!(s.active().len(), 4, "only images go");
    }
}
