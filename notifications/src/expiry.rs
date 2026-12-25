//! The dedicated expiry thread: it sleeps until the store's next deadline, or
//! until it is woken because that may have changed, and closes what is due.
//! The store alone knows the deadlines (see the design spec's Decision 5), so
//! there is nothing here to grow, to cancel or to go stale.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};

use crate::store::{Change, Now, Store};

/// How long to sleep with nothing to wait for: an end to the wait, not a poll.
const IDLE: Duration = Duration::from_secs(3600);

/// Run the expiry loop, until `woken` disconnects: the body of a thread of its
/// own. A wake-up says only that the deadlines may have changed, so one
/// waiting to be heard stands for any number (a channel of one).
pub fn run(store: Arc<Mutex<Store>>, woken: Receiver<()>, changes: Sender<Change>) {
    loop {
        let sleep = {
            let mut store = store.lock().unwrap();
            let now = Now::read().mono_ms;
            // Sent with the store locked, as every change is: in the order
            // they happened.
            for change in store.expire(now) {
                let _ = changes.send(change);
            }
            store
                .next_deadline()
                .map_or(IDLE, |at| Duration::from_millis(at.saturating_sub(now)))
        };
        if woken.recv_timeout(sleep) == Err(RecvTimeoutError::Disconnected) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Request;
    use icedtea_contract::{CloseReason, NotificationKey};

    /// A store with its expiry thread: the way to wake that, and what it says.
    fn running(store: Store) -> (Arc<Mutex<Store>>, Sender<()>, Receiver<Change>) {
        let store = Arc::new(Mutex::new(store));
        let (wake, woken) = crossbeam_channel::bounded(1);
        let (changed, changes) = crossbeam_channel::unbounded();
        let shared = store.clone();
        std::thread::spawn(move || run(shared, woken, changed));
        (store, wake, changes)
    }

    fn push(store: &Mutex<Store>, expire_timeout: i32, now: Now) -> NotificationKey {
        let request = Request {
            expire_timeout,
            ..Request::default()
        };
        store.lock().unwrap().notify(request, 0, now).0
    }

    fn next(changes: &Receiver<Change>) -> Option<Change> {
        changes.recv_timeout(Duration::from_secs(2)).ok()
    }

    /// Mutation check: have `run` pass `Now::read().wall_ms`.
    #[test]
    fn a_clock_set_back_or_forward_since_does_not_keep_it_from_firing() {
        const DAY: u64 = 86_400_000;
        let now = Now::read();
        for wall_ms in [now.wall_ms, now.wall_ms + DAY, now.wall_ms - DAY] {
            let (store, wake, changes) = running(Store::new(10));
            let key = push(&store, 20, Now { wall_ms, ..now });
            wake.send(()).unwrap();
            let expired = Change::Closed(key, CloseReason::Expired);
            assert_eq!(next(&changes), Some(expired));
            assert!(changes.try_recv().is_err(), "once");
        }
    }

    /// Mutation check: sleep until the first deadline, whatever wakes it.
    #[test]
    fn a_wake_up_makes_it_look_again() {
        let (store, wake, changes) = running(Store::new(10));
        let late = push(&store, 60_000, Now::read());
        let held = push(&store, 100, Now::read());
        wake.send(()).unwrap();
        store.lock().unwrap().hold(held, ":1.shell").unwrap();
        let soon = push(&store, 300, Now::read());
        wake.send(()).unwrap();
        assert_eq!(
            next(&changes),
            Some(Change::Closed(soon, CloseReason::Expired)),
            "neither the one held nor the one due in a minute"
        );
        assert_eq!(store.lock().unwrap().live(), [late, held]);
    }
}
