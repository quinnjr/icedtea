//! A process for a test that counts on having one.
//!
//! A flow that adopts lockers takes every child of its process for one, and ends it. The daemon
//! starts nothing else. The tests that `cargo test` runs in one process do.

use std::io::{Read as _, Seek as _};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const ALONE: &str = "ICEDTEA_TEST_ALONE";

/// None of them takes as long.
const LONGEST: Duration = Duration::from_secs(60);

/// Whether this process is for this test alone, which is named with its modules. If it is not,
/// the test has passed in one that is, and there is nothing left to do.
pub(crate) fn is_alone(test: &str) -> bool {
    if std::env::var_os(ALONE).is_some_and(|it| it == test) {
        return true;
    }
    let mut said = tempfile::tempfile().expect("a file");
    let mut again = Command::new(std::env::current_exe().expect("this test"))
        .args(["--exact", "--nocapture", test])
        .env(ALONE, test)
        .stdin(Stdio::null())
        .stdout(said.try_clone().expect("the file"))
        .stderr(said.try_clone().expect("the file"))
        .spawn()
        .expect("run it again");
    let deadline = Instant::now() + LONGEST;
    let status = loop {
        if let Some(status) = again.try_wait().expect("wait") {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = again.kill();
            let _ = again.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut text = Vec::new();
    said.rewind().expect("rewind");
    said.read_to_end(&mut text).expect("what it said");
    let text = String::from_utf8_lossy(&text);
    // None passes if there is no test of this name.
    let has_passed = status.is_some_and(|it| it.success()) && text.contains("1 passed");
    assert!(has_passed, "{test}, {status:?} (none: too late):\n{text}");
    false
}
