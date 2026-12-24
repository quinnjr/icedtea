//! The disk is full: nothing more can be written to the settings. They are read all the same,
//! and written again once there is room.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use icedtea_registry::{Registry, RegistryError, Store, Value};
use icedtea_registry_schema::schema;
use rustix::process::{Pid, Resource, Rlimit, prlimit};

const HEIGHT: &str = "/org/icedtea/appearance/bar_height";
const LARGE: &str = "/apps/test/large";

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Daemon {
    /// One that can write to no file from the start on, if `is_full`.
    fn start(db: &std::path::Path, is_full: bool) -> (Daemon, Registry) {
        // What is over the limit fails, and does not end it.
        let limit = if is_full { "ulimit -S -f 0; " } else { "" };
        let child = Command::new("sh")
            .arg("-c")
            .arg(format!("trap '' XFSZ; {limit}exec \"$0\" --db \"$1\""))
            .arg(env!("CARGO_BIN_EXE_icedtea-registryd"))
            .arg(db)
            .stdout(Stdio::null())
            .env("NO_COLOR", "1")
            .stderr(if is_full {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .spawn();
        let daemon = Daemon(child.expect("the daemon"));
        let registry = wait_for("it does not serve", || {
            let registry = Registry::connect().ok()?;
            registry.seq().is_ok().then_some(registry)
        });
        (daemon, registry)
    }

    /// End it. What it says of the settings that it could not open for writing.
    fn says(mut self) -> String {
        let _ = self.0.kill();
        let log = std::io::read_to_string(self.0.stderr.take().expect("a log"));
        let log = log.expect("its log");
        let says = log
            .lines()
            .find(|line| line.contains("nothing can be stored"));
        says.expect(&log).to_string()
    }

    /// Have each write past `limit` in any file fail.
    fn limit(&self, limit: Option<u64>) {
        let id = Pid::from_child(&self.0);
        let new = Rlimit {
            current: limit,
            maximum: None,
        };
        prlimit(Some(id), Resource::Fsize, new).expect("a limit");
    }
}

fn wait_for<T>(what: &str, mut get: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(got) = get() {
            return got;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// Mutation checks: go on with the database that has failed; end with it; take what is written to
// the copy for stored; open no copy at the start, or say nothing of it.
#[test]
fn a_full_disk_takes_no_setting_away_and_is_over_once_there_is_room() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let dir = tempfile::tempdir().expect("a directory");
    let db = dir.path().join("registry.redb");
    let height = |registry: &Registry| registry.get(HEIGHT).expect("it is read").0;
    let refuses = |registry: &Registry, path: &str, value: &Value| {
        let refused = registry.set(path, value).expect_err("there is no room");
        assert!(matches!(refused, RegistryError::Storage(_)), "{refused}");
    };

    // The first login of all.
    let (daemon, registry) = Daemon::start(&db, true);
    assert_eq!(height(&registry), Value::Uint(42));
    refuses(&registry, HEIGHT, &Value::Uint(1));
    assert_eq!(height(&registry), Value::Uint(42));
    let says = daemon.says();
    assert!(says.contains("was_found=false"), "{says}");
    let (daemon, registry) = Daemon::start(&db, true);
    daemon.limit(None);
    registry
        .set(HEIGHT, &Value::Uint(50))
        .expect("there is room");
    drop(daemon);

    // A later one.
    let (daemon, registry) = Daemon::start(&db, true);
    assert_eq!(height(&registry), Value::Uint(50));
    refuses(&registry, HEIGHT, &Value::Uint(2));
    assert_eq!(height(&registry), Value::Uint(50));
    let says = daemon.says();
    assert!(says.contains("was_found=true"), "{says}");

    // It fills up, and has room again, while it runs.
    let (daemon, registry) = Daemon::start(&db, false);
    let (told, changes) = std::sync::mpsc::channel();
    let watched = registry.watch(HEIGHT.to_string(), move |_, seq| {
        let _ = told.send(seq);
    });
    watched.expect("watch");
    let len = std::fs::metadata(&db).expect("the file").len();
    for (i, limit) in [0, 4096, len / 2, len].into_iter().enumerate() {
        daemon.limit(Some(limit));
        let before = registry.seq().expect("it is read");
        for digit in ["1", "2", "3"] {
            // More than there is room for in the file as it is.
            refuses(&registry, LARGE, &Value::Str(digit.repeat(1_000_000)));
            let stored = registry.list("/", true).expect("it is read");
            let paths: Vec<_> = stored.iter().map(|(path, _)| path.as_str()).collect();
            assert!(
                paths.contains(&HEIGHT) && !paths.contains(&LARGE),
                "{paths:?}"
            );
        }
        assert_eq!(registry.seq().expect("it is read"), before, "{limit}");
        daemon.limit(None);
        let next = Value::Uint(60 + u64::try_from(i).expect("small"));
        let seq = registry.set(HEIGHT, &next).expect("there is room");
        assert_eq!(height(&registry), next);
        assert_eq!(changes.recv_timeout(Duration::from_secs(20)), Ok(seq));
    }
    drop(daemon);
    let store = Store::open(&db, schema()).expect("the file");
    assert_eq!(
        store.get(HEIGHT).expect("it is read"),
        Some(Value::Uint(63))
    );
}
