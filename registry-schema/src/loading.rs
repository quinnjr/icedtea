//! Reading the settings where nothing may wait for them for ever: before there is a window, on
//! a thread that draws one, or in the compositor.
//!
//! Such a one reads them [`in_background`], and waits for that only as long as it can afford.
//! The call itself has no limit: what comes late comes from the same receiver. A limit on it
//! would have a slow registry count as none.

use std::fmt::Display;
use std::sync::mpsc;
use std::time::Duration;

/// How long to wait before the first and, in the end, each further try.
const RETRY_MIN: Duration = Duration::from_millis(100);
const RETRY_MAX: Duration = Duration::from_secs(5);

/// Do `work` on a thread of its own. What it returns comes from the receiver.
pub fn in_background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> mpsc::Receiver<T> {
    let (done, result) = mpsc::channel();
    let work = move || {
        // Nobody may want it any more.
        let _ = done.send(work());
    };
    let spawned = std::thread::Builder::new()
        .name("icedtea-registry-load".to_string())
        .spawn(work);
    if let Err(err) = spawned {
        tracing::error!(%err, "cannot start a thread to read the registry");
    }
    result
}

/// What `read` returns once it works, however long that takes: the registry may be about to
/// come, or to be started again.
pub fn until_it_works<T, E: Display>(mut read: impl FnMut() -> Result<T, E>) -> T {
    let mut wait = RETRY_MIN;
    let mut said = String::new();
    loop {
        match read() {
            Ok(value) => return value,
            Err(err) => {
                let text = err.to_string();
                if text != said {
                    tracing::warn!(%err, "cannot read the registry; trying again until it works");
                    said = text;
                }
            }
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(RETRY_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whoever waits goes on without it, and has it when it comes.
    // Mutation check: do the work before returning; give up after the first failure.
    #[test]
    fn what_comes_late_or_only_after_failures_comes_all_the_same() {
        let (go_on, may_go_on) = mpsc::channel::<()>();
        let mut failures = 0;
        let loading = in_background(move || {
            may_go_on.recv().expect("it goes on");
            until_it_works(|| {
                failures += 1;
                match failures {
                    1..=3 => Err("it is being restarted"),
                    _ => Ok(failures),
                }
            })
        });
        let limit = Duration::from_millis(50);
        assert!(loading.recv_timeout(limit).is_err(), "it hangs");
        go_on.send(()).expect("the thread waits");
        assert_eq!(loading.recv_timeout(Duration::from_secs(20)), Ok(4));
    }
}
