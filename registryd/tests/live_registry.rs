//! A live D-Bus round-trip against the real `icedtea-registryd` binary spawned
//! as a subprocess — the same posture as `notifications/tests/live_notify.rs`.
//! This is the coverage no unit test can give: the `#[interface]` member
//! names, the `(y tag, ay payload)` wire shape, the `Changed` signal, and the
//! bus-name-conflict exit are otherwise only checked by hand.
//!
//! The child is given a temp `XDG_CONFIG_HOME`, so it owns its own
//! `registry.redb`. The test **skips** when the session bus is unavailable or
//! when another registry daemon already owns the name (in which case talking to
//! it could mutate a real user's settings).

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use icedtea_registry::{Registry, Value};

const BOOT_TIMEOUT: Duration = Duration::from_secs(10);
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(5);

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn target_profile_dir() -> PathBuf {
    // Cargo's own answer: where a test executable sits relative to the
    // binaries is cargo's business and has changed between releases.
    std::path::Path::new(env!("CARGO_BIN_EXE_icedtea-registryd"))
        .parent()
        .expect("a built binary has a parent directory")
        .to_path_buf()
}

fn daemon_binary() -> PathBuf {
    target_profile_dir().join("icedtea-registryd")
}

/// True when a registry daemon already answers on the session bus. If so, this
/// test must not run: its writes could land in a real user's store.
fn daemon_already_serving() -> bool {
    match Registry::connect() {
        Ok(registry) => registry.seq().is_ok(),
        Err(_) => false,
    }
}

fn wait_until_ready() -> Option<Registry> {
    let deadline = Instant::now() + BOOT_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(registry) = Registry::connect()
            && registry.seq().is_ok()
        {
            return Some(registry);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

#[test]
fn live_set_get_watch_and_spec() {
    // Skip visibly when there is no session bus at all.
    if Registry::connect().is_err() {
        eprintln!("skipping live_registry: no session bus available");
        return;
    }
    if daemon_already_serving() {
        eprintln!("skipping live_registry: a registry daemon already owns the name");
        return;
    }

    let config_home = tempfile::tempdir().expect("tempdir");
    // One value that the daemon cannot read from the start.
    let db = config_home.path().join("damaged.redb");
    let damaged = icedtea_registry_schema::behavior::TERMINAL;
    icedtea_registry::Store::open(&db, icedtea_registry_schema::schema())
        .and_then(|store| store.set_raw(damaged, &[250, 1]))
        .expect("a store with a damaged value");
    let child = Command::new(daemon_binary())
        .arg("--db")
        .arg(&db)
        .env("XDG_CONFIG_HOME", config_home.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn icedtea-registryd");
    let _guard = ChildGuard(child);

    let registry = wait_until_ready().expect("registry daemon became ready");

    // A registered key reads its schema default before anything is written.
    let (value, is_default) = registry
        .get("/org/icedtea/appearance/bar_height")
        .expect("get default");
    assert_eq!(value, Value::Uint(42));
    assert!(is_default);

    // Set it, read it back as stored.
    let seq = registry
        .set("/org/icedtea/appearance/bar_height", &Value::Uint(50))
        .expect("set");
    assert!(seq >= 1);
    let (value, is_default) = registry
        .get("/org/icedtea/appearance/bar_height")
        .expect("get stored");
    assert_eq!(value, Value::Uint(50));
    assert!(!is_default);

    // Unset reverts to the default.
    registry
        .unset("/org/icedtea/appearance/bar_height")
        .expect("unset");
    let (value, is_default) = registry
        .get("/org/icedtea/appearance/bar_height")
        .expect("get after unset");
    assert_eq!(value, Value::Uint(42));
    assert!(is_default);

    // A wrong-typed write is refused by the daemon.
    assert!(
        registry
            .set(
                "/org/icedtea/appearance/bar_height",
                &Value::Str("tall".into())
            )
            .is_err(),
        "daemon must reject a type-mismatched registered write"
    );

    // Unregistered keys are accepted and listed.
    registry
        .set("/apps/icedtea-registry-test/thing", &Value::Str("x".into()))
        .expect("set unregistered");
    let listed = registry
        .list("/apps/icedtea-registry-test", true)
        .expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, "/apps/icedtea-registry-test/thing");

    // Spec exists for a registered key, not for an unregistered one.
    assert!(
        registry
            .spec_json("/org/icedtea/appearance/bar_height")
            .unwrap()
            .is_some()
    );
    assert!(
        registry
            .spec_json("/apps/icedtea-registry-test/thing")
            .unwrap()
            .is_none()
    );

    // The Changed signal reaches a prefix watcher.
    let (tx, rx) = mpsc::channel();
    registry
        .watch(
            "/apps/icedtea-registry-test".to_string(),
            move |changes, seq| {
                let _ = tx.send((changes.to_vec(), seq));
            },
        )
        .expect("watch");
    // Give the watcher's thread a moment to install the signal match.
    std::thread::sleep(Duration::from_millis(200));
    registry
        .set("/apps/icedtea-registry-test/other", &Value::Uint(1))
        .expect("set to trigger watch");
    // The signal for an earlier write may still be in flight when the watch
    // lands, so wait for this path's, not for the first to arrive.
    let deadline = Instant::now() + SIGNAL_TIMEOUT;
    loop {
        let (changes, _seq) = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("a Changed signal naming the changed path");
        if changes
            .iter()
            .any(|(path, present)| path == "/apps/icedtea-registry-test/other" && *present)
        {
            break;
        }
    }

    // A replace is one commit and one signal, which names what it removed.
    let before = registry.seq().expect("seq");
    let seq = registry
        .replace(
            &["/apps/icedtea-registry-test".to_string()],
            &[("/apps/icedtea-registry-test/thing".into(), Value::Uint(2))],
        )
        .expect("replace");
    assert_eq!(seq, before + 1);
    let (mut changes, _seq) = rx
        .recv_timeout(SIGNAL_TIMEOUT)
        .expect("a Changed signal for the replace");
    changes.sort();
    assert_eq!(
        changes,
        [
            ("/apps/icedtea-registry-test/other".to_string(), false),
            ("/apps/icedtea-registry-test/thing".to_string(), true),
        ]
    );

    // A second daemon leaves the name alone, and cleanly: its unit restarts
    // what failed. The same user's, so it is after the same file.
    let status = Command::new(daemon_binary())
        .env("XDG_CONFIG_HOME", config_home.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run a second icedtea-registryd");
    assert_eq!(status.code(), Some(0));

    // One of what is not allowed is none at all.
    let root = "/apps/icedtea-registry-test".to_string();
    let entry = |name: &str| (format!("{root}/{name}"), Value::Uint(2));
    let before = registry.seq().expect("seq");
    let seq = registry
        .replace(std::slice::from_ref(&root), &[entry("other"), entry("new")])
        .expect("replace");
    assert_eq!(seq, before + 1);
    let left = registry.list(&root, true).expect("list");
    let left: Vec<_> = left.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(left, [entry("new").0, entry("other").0]);
    registry
        .replace(std::slice::from_ref(&root), &[entry("a b")])
        .expect_err("no such path");
    assert_eq!(registry.list(&root, true).expect("list").len(), 2);

    // A save over the bus learns which value it is that it has to leave alone.
    let mut config = icedtea_registry_schema::Config::load(&registry).expect("it loads");
    config.workspace_names = vec!["one".to_string()];
    let left = config
        .save_user_settings(&registry)
        .expect("the rest is saved");
    assert_eq!(left, [damaged]);
    let saved = icedtea_registry_schema::Config::load(&registry).expect("it loads");
    assert_eq!(saved, config);
    registry.get_stored(damaged).expect_err("left as it was");

    // Clean up the test's own keys.
    let _ = registry.reset("/apps/icedtea-registry-test");
}
