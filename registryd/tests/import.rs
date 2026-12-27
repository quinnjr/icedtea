//! Taking over the settings from before the registry, by the real daemon on a
//! bus of its own. Whatever happens, the old file stays as it was.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use icedtea_registry::{RegistryError, Store, Value};

const BOOT_TIMEOUT: Duration = Duration::from_secs(10);
const BAR_HEIGHT: &str = "/org/icedtea/appearance/taskbar_height";
const CORNER_RADIUS: &str = "/org/icedtea/appearance/corner_radius";
const SNAP_GAP: &str = "/org/icedtea/appearance/snap_gap";
const NAMES: &str = "/org/icedtea/workspaces/names";

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A home with its own bus. `None` without a `dbus-daemon`.
struct Desk {
    home: tempfile::TempDir,
    address: String,
    _bus: Killed,
}

impl Desk {
    fn new() -> Option<Desk> {
        let bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(bus) = bus else {
            eprintln!("LEXSKIP: no dbus-daemon on PATH");
            return None;
        };
        let mut bus = Killed(bus);
        let mut address = String::new();
        BufReader::new(bus.0.stdout.take().expect("piped"))
            .read_line(&mut address)
            .expect("the bus address");
        let home = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(home.path().join("icedtea")).expect("config dir");
        Some(Desk {
            home,
            address: address.trim().to_string(),
            _bus: bus,
        })
    }

    fn path(&self, file: &str) -> PathBuf {
        self.home.path().join("icedtea").join(file)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_icedtea-registryd"));
        command
            .args(args)
            .env("XDG_CONFIG_HOME", self.home.path())
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address);
        command
    }

    /// Start the daemon, and return once it serves.
    fn serve(&self, args: &[&str]) -> Killed {
        let mut daemon = Killed(self.command(args).spawn().expect("spawn the daemon"));
        let bus = icedtea_bus::connect(zbus::connection::Builder::address(self.address.as_str()))
            .expect("connect to the bus");
        let bus = icedtea_bus::block_on(zbus::fdo::DBusProxy::new(bus.inner())).expect("bus proxy");
        let deadline = Instant::now() + BOOT_TIMEOUT;
        while !icedtea_bus::block_on(
            bus.name_has_owner(icedtea_registry::REGISTRY_BUS_NAME.try_into().unwrap()),
        )
        .expect("ask the bus")
        {
            let ended = daemon.0.try_wait().expect("wait");
            assert!(ended.is_none(), "the daemon left: {ended:?}");
            assert!(Instant::now() < deadline, "the daemon never served");
            std::thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    /// Run a daemon that is expected to give up.
    fn fail(&self, args: &[&str]) -> Output {
        let mut child = Killed(
            self.command(args)
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn the daemon"),
        );
        let deadline = Instant::now() + BOOT_TIMEOUT;
        let status = loop {
            if let Some(status) = child.0.try_wait().expect("wait") {
                break status;
            }
            assert!(Instant::now() < deadline, "{args:?} went on to serve");
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut stderr = Vec::new();
        std::io::Read::read_to_end(&mut child.0.stderr.take().unwrap(), &mut stderr).unwrap();
        Output {
            status,
            stdout: Vec::new(),
            stderr,
        }
    }

    fn store(&self) -> Store {
        Store::open(
            &self.path("registry.redb"),
            icedtea_registry_schema::schema(),
        )
        .expect("open the registry")
    }

    fn stored(&self, key: &str) -> Option<Value> {
        self.store().get(key).expect("read")
    }
}

/// An old file with these sections, each `(table, JSON)`.
/// The settings of the program before the registry, as it wrote them, by all its versions:
/// a JSON text per section, under its own name, and one per keybinding.
fn old_config(path: &Path, sections: &[(&str, &str)]) {
    let db = redb::Database::create(path).expect("create");
    let write = db.begin_write().expect("begin");
    for (name, json) in sections {
        let table = redb::TableDefinition::<&str, &[u8]>::new(name);
        let mut table = write.open_table(table).expect("table");
        if *name == "keybindings" {
            let rows: BTreeMap<String, Box<serde_json::value::RawValue>> =
                serde_json::from_str(json).expect("an object");
            let count = rows.len().to_string();
            table
                .insert("action_count", count.as_bytes())
                .expect("insert");
            for (action, combo) in rows {
                let key = format!("action:{action}");
                table
                    .insert(key.as_str(), combo.get().as_bytes())
                    .expect("insert");
            }
            continue;
        }
        let key = if *name == "meta" {
            "schema_version"
        } else {
            name
        };
        table.insert(key, json.as_bytes()).expect("insert");
    }
    write.commit().expect("commit");
}

/// With a corner radius that the registry does not take.
fn appearance() -> String {
    let mut appearance = icedtea_registry_schema::Config::default().appearance;
    appearance.bar_height = 50;
    let mut json = serde_json::to_value(&appearance).unwrap();
    json["corner_radius"] = 100_000.into();
    json.to_string()
}

fn old_settings(path: &Path) -> Vec<u8> {
    old_config(
        path,
        &[
            ("appearance", &appearance()),
            ("workspaces", r#"["web","mail"]"#),
            ("power", "not json"),
        ],
    );
    std::fs::read(path).expect("read back")
}

fn files(desk: &Desk) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(desk.home.path().join("icedtea"))
        .expect("list")
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn the_first_start_takes_over_the_old_settings_once() {
    let Some(desk) = Desk::new() else { return };
    let old = old_settings(&desk.path("config.redb"));
    drop(desk.serve(&[]));
    assert_eq!(desk.stored(BAR_HEIGHT), Some(Value::Uint(50)));
    let names = Value::StrList(vec!["web".into(), "mail".into()]);
    assert_eq!(desk.stored(NAMES), Some(names));
    // One bad value does not cost the others.
    assert_eq!(desk.stored(CORNER_RADIUS), None);
    assert_eq!(std::fs::read(desk.path("config.redb")).unwrap(), old);
    assert_eq!(files(&desk), ["config.redb", "registry.redb"]);

    // Back to the defaults is not back to the old settings.
    desk.store().reset("/org").expect("reset");
    drop(desk.serve(&[]));
    assert_eq!(desk.stored(BAR_HEIGHT), None);
}

/// The height that everyone had stored for the bar is not what they chose, and does not change it.
// Mutation check: leave the height in what is imported.
#[test]
fn a_height_of_the_bar_that_nobody_chose_is_not_taken_over() {
    let Some(desk) = Desk::new() else { return };
    let mut appearance = icedtea_registry_schema::Config::default().appearance;
    (appearance.bar_height, appearance.corner_radius) = (42, 5);
    let json = serde_json::to_string(&appearance).unwrap();
    old_config(&desk.path("config.redb"), &[("appearance", &json)]);
    drop(desk.serve(&[]));
    assert_eq!(desk.stored(CORNER_RADIUS), Some(Value::Uint(5)));
    assert_eq!(desk.stored(BAR_HEIGHT), None);
}

/// There is no reason to keep note of what is reset for an import that will not be.
#[test]
fn a_registry_without_old_settings_has_a_version_too() {
    let Some(desk) = Desk::new() else { return };
    drop(desk.serve(&[]));
    let version = desk.store().schema_version().expect("read");
    assert!(version.is_some());
}

/// The first start could not read the old settings, and the user went on to
/// change some.
#[test]
fn an_import_that_failed_is_made_up_for_without_undoing_changes() {
    let Some(desk) = Desk::new() else { return };
    let config = desk.path("config.redb");
    let good = old_settings(&config);
    std::fs::write(&config, "unreadable for now").unwrap();
    drop(desk.serve(&[]));
    desk.store().set(BAR_HEIGHT, &Value::Uint(60)).expect("set");
    desk.store()
        .unset("/org/icedtea/appearance/bar_position")
        .expect("reset");
    drop(desk.serve(&[]));
    assert_eq!(desk.stored(NAMES), None, "still unreadable");

    std::fs::write(&config, &good).unwrap();
    drop(desk.serve(&[]));
    let names = Value::StrList(vec!["web".into(), "mail".into()]);
    assert_eq!(desk.stored(NAMES), Some(names));
    assert_eq!(desk.stored(BAR_HEIGHT), Some(Value::Uint(60)));
    assert_eq!(desk.stored("/org/icedtea/appearance/bar_position"), None);

    // Only once.
    desk.store().unset(NAMES).expect("unset");
    drop(desk.serve(&[]));
    assert_eq!(desk.stored(NAMES), None);
}

#[test]
fn an_import_into_a_registry_in_use_adds_what_is_not_set() {
    let Some(desk) = Desk::new() else { return };
    let other = desk.path("other.redb");
    let old = old_settings(&other);
    desk.store().set(BAR_HEIGHT, &Value::Uint(60)).expect("set");
    drop(desk.serve(&["--import", other.to_str().unwrap()]));
    assert_eq!(desk.stored(BAR_HEIGHT), Some(Value::Uint(60)));
    let names = Value::StrList(vec!["web".into(), "mail".into()]);
    assert_eq!(desk.stored(NAMES), Some(names));
    assert_eq!(std::fs::read(&other).unwrap(), old);
    // Again, there is nothing left to do, which is fine.
    drop(desk.serve(&["--import", other.to_str().unwrap()]));
    assert_eq!(desk.stored(BAR_HEIGHT), Some(Value::Uint(60)));
}

/// The registry had been in use before it took over old settings. What the user
/// removed from a list since left no trace, and must not come back.
#[test]
fn removed_shortcuts_and_displays_do_not_come_back() {
    let Some(desk) = Desk::new() else { return };
    let shortcuts = r#"{"spawn:foot":{"modifiers":["SUPER"],"key":"KEY_t"},
        "close":{"modifiers":["SUPER"],"key":"KEY_q"}}"#;
    old_config(
        &desk.path("config.redb"),
        &[("keybindings", shortcuts), ("appearance", &appearance())],
    );
    let root = icedtea_registry_schema::keybindings::ROOT;
    let mine = icedtea_registry_schema::keybindings::path_for("close");
    let combo = icedtea_registry_schema::keybindings::KeyCombo {
        modifiers: vec!["SUPER".into()],
        key: "KEY_x".into(),
    };
    let combo = Value::Record(combo.record());
    desk.store().set(&mine, &combo).expect("set");
    drop(desk.serve(&[]));
    let left = desk.store().list(root, true).expect("list");
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(desk.stored(&mine), Some(combo));
    assert_eq!(
        desk.stored(BAR_HEIGHT),
        Some(Value::Uint(50)),
        "the rest is taken over"
    );
}

/// What `Config::save` of the retired `icedtea-config` wrote, at its first version and at
/// its last, for a user with three shortcuts of their own, copied from its files.
const OLD_VERSIONS: [&[(&str, &str)]; 2] = [
    &[
        ("meta", "1"),
        (
            "appearance",
            r##"{"bar_position":"bottom","bar_height":42,"corner_radius":8,"snap_gap":8,"palette":{"background":"#1e1e2e","foreground":"#cdd6f4","accent":"#89b4fa"},"wallpaper":null}"##,
        ),
        (
            "behavior",
            r#"{"raise_on_focus":true,"hide_bar_on_fullscreen":true,"snap_enabled":true}"#,
        ),
        ("workspaces", r#"["1","2","3","4"]"#),
        ("keybindings", OLD_SHORTCUTS),
    ],
    &[
        ("meta", "2"),
        (
            "appearance",
            r##"{"bar_position":"bottom","bar_height":42,"corner_radius":8,"snap_gap":8,"palette":{"background":"#1e1e2e","foreground":"#cdd6f4","accent":"#89b4fa"},"wallpaper":null}"##,
        ),
        (
            "behavior",
            r#"{"raise_on_focus":true,"hide_bar_on_fullscreen":true,"snap_enabled":true}"#,
        ),
        (
            "power",
            r#"{"locker_command":null,"lock_idle_timeout_ms":null,"lock_before_sleep":true}"#,
        ),
        ("workspaces", r#"["1","2","3","4"]"#),
        ("displays", "[]"),
        ("launcher", r#"{"pinned":[],"tile_groups":[],"recency":{}}"#),
        ("keybindings", OLD_SHORTCUTS),
    ],
];
const OLD_SHORTCUTS: &str = r#"{"close":{"modifiers":["SUPER"],"key":"KEY_w"},"spawn:foot":{"modifiers":["SUPER","SHIFT"],"key":"KEY_t"},"spawn:terminal":{"modifiers":["SUPER"],"key":"KEY_Return"}}"#;

/// The shortcuts there are.
fn shortcuts(desk: &Desk) -> BTreeMap<String, String> {
    let store = std::sync::Arc::new(std::sync::Mutex::new(desk.store()));
    let bound =
        icedtea_registry_schema::keybindings::load(&icedtea_registry::Registry::direct(store));
    let bound = bound.expect("load").into_iter();
    bound
        .map(|(action, combo)| {
            (
                action,
                format!("{}+{}", combo.modifiers.join("+"), combo.key),
            )
        })
        .collect()
}

/// Mutation check: take the count for eight raw bytes.
#[test]
fn the_old_shortcuts_are_taken_over_from_every_version() {
    let mine = [
        ("close", "SUPER+KEY_w"),
        ("spawn:foot", "SUPER+SHIFT+KEY_t"),
        ("spawn:terminal", "SUPER+KEY_Return"),
        // These are new since, and so nobody removed them.
        ("start_menu", "+KEY_Super_L"),
        ("tray", "SUPER+KEY_b"),
    ];
    let power = [
        ("spawn:icedtea-session hibernate", "+XF86_Hibernate"),
        ("spawn:icedtea-session lock", "+XF86_PowerOff"),
        ("spawn:icedtea-session suspend", "+XF86_Sleep"),
    ];
    for (version, sections) in OLD_VERSIONS.iter().enumerate() {
        let Some(desk) = Desk::new() else { return };
        old_config(&desk.path("config.redb"), sections);
        drop(desk.serve(&[]));
        let added = if version == 0 { &power[..] } else { &[] };
        let expected: BTreeMap<String, String> = mine
            .iter()
            .chain(added)
            .map(|(action, keys)| ((*action).to_string(), (*keys).to_string()))
            .collect();
        assert_eq!(shortcuts(&desk), expected, "version {}", version + 1);
    }
}

/// An unreadable shortcut has neither its default nor none: the user is told of it. Nor
/// does an unreadable version bring back what was removed, and a key has two names.
// Mutation check: drop the shortcut, or take the version for a missing one, or compare
// the names.
#[test]
fn what_cannot_be_read_of_the_old_shortcuts_is_not_taken_for_missing() {
    use icedtea_registry_schema::{damaged, keybindings::path_for};
    let Some(desk) = Desk::new() else { return };
    let broken = r#"{"close":[7],"reload":{"modifiers":["SUPER"],"key":"KEY_w"}}"#;
    let sections = [("meta", "?"), ("keybindings", broken)];
    old_config(&desk.path("config.redb"), &sections);
    drop(desk.serve(&[]));
    let bound = shortcuts(&desk);
    let bound: Vec<_> = bound.into_keys().collect();
    assert_eq!(bound, ["reload", "start_menu", "tray"]);
    let store = std::sync::Arc::new(std::sync::Mutex::new(desk.store()));
    let damaged = damaged(&icedtea_registry::Registry::direct(store)).expect("read");
    assert_eq!(damaged, [path_for("close")]);

    // Not one of them: that is no reason for the defaults, of which most were removed.
    for others in [vec![], vec![("workspaces", r#"["web"]"#)]] {
        let Some(desk) = Desk::new() else { return };
        let none = [
            vec![("meta", "2"), ("keybindings", r#"{"close":[7]}"#)],
            others,
        ]
        .concat();
        old_config(&desk.path("config.redb"), &none);
        drop(desk.serve(&[]));
        assert!(shortcuts(&desk).into_keys().eq(["start_menu", "tray"]));
    }

    let Some(desk) = Desk::new() else { return };
    let taken = r#"{"spawn:foot":{"modifiers":[],"key":"KEY_XF86PowerOff"}}"#;
    old_config(&desk.path("config.redb"), &[("keybindings", taken)]);
    drop(desk.serve(&[]));
    assert!(!shortcuts(&desk).contains_key("spawn:icedtea-session lock"));
}

/// An earlier version took over the defaults in place of the old shortcuts. They come
/// back, once, but not over what was changed since.
// Mutation check: leave them, or restore them whatever there is.
#[test]
fn shortcuts_lost_to_an_earlier_import_come_back_unless_changed() {
    use icedtea_registry_schema::keybindings::{
        default_bindings, early_default_bindings, path_for,
    };
    for change in [false, true] {
        let Some(desk) = Desk::new() else { return };
        old_config(&desk.path("config.redb"), OLD_VERSIONS[1]);
        let lost: Vec<(String, Value)> = early_default_bindings()
            .iter()
            .map(|(action, combo)| (path_for(action), Value::Record(combo.record())))
            .collect();
        desk.store().set_many(&lost).expect("set");
        desk.store().stamp_schema_version(1).expect("stamp");
        if change {
            let other = lost[0].1.clone();
            desk.store().set(&path_for("reload"), &other).expect("set");
        }
        drop(desk.serve(&[]));
        // The shortcuts for the start menu and the notification area came later.
        let expected = if change { default_bindings().len() } else { 5 };
        assert_eq!(shortcuts(&desk).len(), expected, "changed: {change}");
        if !change {
            desk.store().reset("/org").expect("reset");
            desk.store().set_many(&lost).expect("set");
            drop(desk.serve(&[]));
            assert_eq!(shortcuts(&desk).len(), default_bindings().len(), "once");
        }
    }
}

/// A registry from before there were rows for removed shortcuts, by all that wrote
/// one, and each with and without the stamp of an import. Those that were missing from
/// a whole set stay removed, however small it is; one set by hand says nothing of the
/// others. That is settled once.
// Mutation check: go by the stamp, by the number of shortcuts alone, or upgrade at
// every start.
#[test]
fn an_upgrade_keeps_removed_shortcuts_off() {
    use icedtea_registry_schema::keybindings::{LATER, early_default_bindings, path_for};
    use icedtea_registry_schema::{Config, appearance, behavior};
    let defaults = early_default_bindings();
    let all: Vec<&str> = defaults.iter().map(|(action, _)| action.as_str()).collect();
    let most: Vec<&str> = all.iter().copied().filter(|a| *a != "close").collect();
    let few = ["spawn:foot", "close", "reload"];
    // The shortcuts there are, whether the other settings are there too, and whether
    // the missing ones were removed.
    let origins: [(&str, &[&str], bool, bool); 6] = [
        ("Settings, or an import", &most, true, true),
        ("the same of few shortcuts", &few, true, true),
        ("most of them, and nothing else", &most, false, true),
        ("`registry set`", &["spawn:foot"], false, false),
        ("some more of those", &few, false, false),
        ("no shortcut", &[], true, false),
    ];
    let combo = |action: &str| {
        let default = defaults.iter().find(|(a, _)| a == action);
        Value::Record(default.unwrap_or(&defaults[0]).1.record())
    };
    for (origin, stored, with_settings, removes) in origins {
        for stamped in [true, false] {
            let what = format!("{origin}, stamped: {stamped}");
            let Some(desk) = Desk::new() else { return };
            let bound = || {
                let store = std::sync::Arc::new(std::sync::Mutex::new(desk.store()));
                let config = Config::load(&icedtea_registry::Registry::direct(store));
                let mut bound: Vec<String> =
                    config.expect("load").keybindings.into_keys().collect();
                bound.sort();
                bound
            };
            let mut rows: Vec<(String, Value)> =
                stored.iter().map(|a| (path_for(a), combo(a))).collect();
            if with_settings {
                let specs = appearance::specs().into_iter().chain(behavior::specs());
                rows.extend(specs.map(|spec| (spec.path.to_string(), spec.default)));
            }
            if !rows.is_empty() {
                desk.store().set_many(&rows).expect("store");
            }
            if stamped {
                desk.store().stamp_schema_version(1).expect("stamp");
            } else {
                // The import keeps failing, up to the end.
                std::fs::write(desk.path("config.redb"), "unreadable").unwrap();
            }
            let mut expected: Vec<String> = stored.iter().map(|a| (*a).to_string()).collect();
            if !removes {
                expected.extend(all.iter().map(|a| (*a).to_string()));
            }
            // That there was none yet does not say that it was removed.
            expected.extend(LATER.map(String::from));
            expected.sort();
            expected.dedup();
            drop(desk.serve(&[]));
            assert_eq!(bound(), expected, "{what}");

            // By now unset means the default, also once something can be imported.
            desk.store().unset(&path_for("workspace:3")).expect("unset");
            if !stamped {
                std::fs::remove_file(desk.path("config.redb")).unwrap();
            }
            drop(desk.serve(&[]));
            drop(desk.serve(&[]));
            assert!(bound().contains(&"workspace:3".to_string()), "{what}");
        }
    }
}

/// The next version already stored a row for each removed shortcut, but no note of it.
/// One without a row is there by the user's wish.
// Mutation check: go by the note alone.
#[test]
fn a_default_that_the_user_put_back_stays() {
    use icedtea_registry_schema::keybindings::{default_bindings, path_for};
    let Some(desk) = Desk::new() else { return };
    let most: Vec<(String, Value)> = default_bindings()
        .iter()
        .filter(|(action, _)| action != "close")
        .map(|(action, combo)| (path_for(action), Value::Record(combo.record())))
        .collect();
    desk.store().set_many(&most).expect("set");
    desk.store().stamp_schema_version(2).expect("stamp");
    drop(desk.serve(&[]));
    assert!(shortcuts(&desk).contains_key("close"));
}

/// Shortcuts that were lost to an earlier import are still due after `--import` of a
/// file that has none, and one that has some brings its own.
// Mutation check: count them as restored after any `--import`, or after none, or keep
// the defaults.
#[test]
fn another_import_does_not_give_up_on_lost_shortcuts() {
    use icedtea_registry_schema::keybindings::{
        default_bindings, early_default_bindings, path_for,
    };
    let own = r#"{"close":{"modifiers":["SUPER"],"key":"KEY_x"}}"#;
    let defaults =
        serde_json::to_string(&default_bindings().into_iter().collect::<BTreeMap<_, _>>());
    let defaults = defaults.expect("JSON");
    for (other, expected) in [
        (vec![("workspaces", r#"["web"]"#)], "SUPER+KEY_w"),
        (vec![("meta", "2"), ("keybindings", own)], "SUPER+KEY_x"),
        // The defaults, which the user asked for.
        (
            vec![("meta", "2"), ("keybindings", &defaults)],
            "SUPER+KEY_q",
        ),
    ] {
        let Some(desk) = Desk::new() else { return };
        old_config(&desk.path("config.redb"), OLD_VERSIONS[1]);
        old_config(&desk.path("other.redb"), &other);
        let lost: Vec<(String, Value)> = early_default_bindings()
            .iter()
            .map(|(action, combo)| (path_for(action), Value::Record(combo.record())))
            .collect();
        desk.store().set_many(&lost).expect("set");
        desk.store().stamp_schema_version(1).expect("stamp");
        let file = desk.path("other.redb");
        drop(desk.serve(&["--import", file.to_str().unwrap()]));
        drop(desk.serve(&[]));
        assert_eq!(shortcuts(&desk)["close"], expected);
    }
}

/// Nobody knows what the old locker and idle timeout were, so the user has to hear of
/// it: an empty setting would say that they want none. One that was set since is not
/// touched.
// Mutation check: take an unreadable section for a missing one, or the timeout for none,
// or write over the new one.
#[test]
fn an_old_locker_that_cannot_be_read_is_damaged() {
    use icedtea_registry_schema::damaged;
    use icedtea_registry_schema::power::{LOCK_IDLE_TIMEOUT_MS, LOCKER_COMMAND};
    let long = format!(
        r#"{{"locker_command":"{}","lock_idle_timeout_ms":null,"lock_before_sleep":true}}"#,
        "x".repeat(5_000_000)
    );
    for power in ["not json", r#"{"locker_command":[7]}"#, &long] {
        let settings = [
            (LOCK_IDLE_TIMEOUT_MS, Value::Uint(7)),
            (LOCKER_COMMAND, Value::Str("mine".to_string())),
        ];
        for own in 0..4 {
            let Some(desk) = Desk::new() else { return };
            old_config(&desk.path("config.redb"), &[("power", power)]);
            let is_own = |i: usize| own & (1 << i) != 0;
            for (i, (path, value)) in settings.iter().enumerate() {
                if is_own(i) {
                    desk.store().set(path, value).expect("set");
                }
            }
            drop(desk.serve(&[]));
            let mut left = Vec::new();
            for (i, (path, value)) in settings.iter().enumerate() {
                if is_own(i) {
                    assert_eq!(desk.stored(path).as_ref(), Some(value));
                } else if *path == LOCKER_COMMAND || *power != *long {
                    // That one says that there was no timeout.
                    left.push((*path).to_string());
                }
            }
            let store = std::sync::Arc::new(std::sync::Mutex::new(desk.store()));
            let damaged = damaged(&icedtea_registry::Registry::direct(store)).expect("read");
            assert_eq!(damaged, left);
            // It can be set again, as in Settings.
            for (path, value) in &settings {
                desk.store().set(path, value).expect("set");
            }
        }
    }
}

/// The old settings said that there is no locker for everyone who had set none. They get that of
/// the desktop, also with an import later on.
// Mutation check: take over the null.
#[test]
fn an_import_brings_a_locker_and_never_that_there_is_none() {
    use icedtea_registry_schema::power::LOCKER_COMMAND;
    for (locker, stored) in [
        ("null", None),
        (r#""mine""#, Some(Value::Str("mine".to_string()))),
    ] {
        for is_later in [false, true] {
            let Some(desk) = Desk::new() else { return };
            let power = format!(
                r#"{{"locker_command":{locker},"lock_idle_timeout_ms":null,"lock_before_sleep":true}}"#
            );
            if is_later {
                drop(desk.serve(&[]));
            }
            let old = desk.path(if is_later {
                "other.redb"
            } else {
                "config.redb"
            });
            old_config(&old, &[("power", &power)]);
            let import = ["--import", old.to_str().expect("a path")];
            drop(desk.serve(if is_later { &import } else { &[] }));
            assert_eq!(desk.stored(LOCKER_COMMAND), stored, "{locker}, {is_later}");
        }
    }
}

/// What is stored but cannot be read is not lost to an import, nor does it stop
/// one. A row of a list stands for the whole list, readable or not.
// Mutation check: have `Store::was_changed` or `Store::list` pass over such a value.
#[test]
fn an_import_leaves_what_it_cannot_read() {
    let Some(desk) = Desk::new() else { return };
    let shortcuts = r#"{"close":{"modifiers":["SUPER"],"key":"KEY_q"}}"#;
    old_config(
        &desk.path("config.redb"),
        &[("keybindings", shortcuts), ("appearance", &appearance())],
    );
    let root = icedtea_registry_schema::keybindings::ROOT;
    let close = icedtea_registry_schema::keybindings::path_for("close");
    let newer = icedtea_registry_schema::keybindings::path_for("newer");
    for path in [BAR_HEIGHT, newer.as_str()] {
        desk.store().set_raw(path, &[250, 1]).expect("set");
    }
    drop(desk.serve(&[]));
    let store = desk.store();
    for path in [BAR_HEIGHT, newer.as_str()] {
        let err = store.get(path).expect_err("left as it was");
        assert!(matches!(err, RegistryError::Corrupt { .. }), "{err}");
    }
    assert_eq!(store.get(&close).unwrap(), None);
    assert_eq!(store.list(root, true).unwrap().len(), 1);
    assert!(
        store.get(SNAP_GAP).unwrap().is_some(),
        "the rest is taken over"
    );
}

/// Cut short, overwritten in the middle, empty, no database at all, and one
/// without settings.
#[test]
fn a_broken_old_file_neither_stops_the_desktop_nor_counts_as_imported() {
    let Some(desk) = Desk::new() else { return };
    let config = desk.path("config.redb");
    let good = old_settings(&config);
    let mut holes = good.clone();
    let len = holes.len();
    holes[64..len / 2].fill(0xa5);
    std::fs::remove_file(&config).unwrap();
    old_config(&config, &[("keys", "{}")]);
    let foreign = std::fs::read(&config).unwrap();
    for broken in [&good[..len / 3], &holes, &[], b"hello", &foreign] {
        std::fs::write(&config, broken).unwrap();
        let out = desk.fail(&["--import", config.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        drop(desk.serve(&[]));
        assert_eq!(desk.store().key_count().unwrap(), 0);
        assert_eq!(std::fs::read(&config).unwrap(), broken);
    }
    let out = desk.fail(&["--import", "/nonexistent/config.redb"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

/// One that its program did not close is repaired, but not in place.
#[test]
fn an_old_file_left_open_by_a_crash_is_imported() {
    let Some(desk) = Desk::new() else { return };
    let config = desk.path("config.redb");
    let settled = old_settings(&config);
    let db = redb::Database::open(&config).unwrap();
    let write = db.begin_write().unwrap();
    write
        .open_table(redb::TableDefinition::<&str, &[u8]>::new("meta"))
        .unwrap()
        .insert("schema_version", b"2".as_slice())
        .unwrap();
    write.commit().unwrap();
    let crashed = std::fs::read(&config).unwrap();
    drop(db);
    assert_ne!(settled, crashed);
    std::fs::write(&config, &crashed).unwrap();
    assert!(matches!(
        redb::ReadOnlyDatabase::open(&config),
        Err(redb::DatabaseError::RepairAborted)
    ));
    drop(desk.serve(&["--import", config.to_str().unwrap()]));
    assert_eq!(desk.stored(BAR_HEIGHT), Some(Value::Uint(50)));
    assert_eq!(std::fs::read(&config).unwrap(), crashed);
}

#[test]
fn an_import_next_to_a_running_daemon_fails() {
    let Some(desk) = Desk::new() else { return };
    let daemon = desk.serve(&[]);
    let old = old_settings(&desk.path("other.redb"));
    let other = desk.path("other.redb");
    let out = desk.fail(&["--import", other.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("was not imported"));
    // Nothing asked for, nothing wrong: systemd is not to restart it.
    assert_eq!(desk.fail(&[]).status.code(), Some(0));
    drop(daemon);
    assert_eq!(desk.store().key_count().unwrap(), 0);
    assert_eq!(std::fs::read(other).unwrap(), old);
}

/// Nothing waits for one that hangs, so that nobody would start it again.
// Mutation check: no limit.
#[test]
fn a_start_that_hangs_ends_by_itself() {
    let Some(desk) = Desk::new() else { return };
    // Whoever opens it waits for a writer.
    let made = Command::new("mkfifo")
        .arg(desk.path("config.redb"))
        .status();
    assert!(made.expect("mkfifo").success());
    let mut daemon = Killed(desk.command(&[]).spawn().expect("run it"));
    let start = Instant::now();
    let status = loop {
        if let Some(status) = daemon.0.try_wait().expect("wait") {
            break status;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "it still hangs");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(1));
    assert!(start.elapsed() > Duration::from_secs(20), "it did not hang");
}
