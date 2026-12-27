//! The icons of other programs, on a bus of the test's own: programs that do as the protocols say,
//! and some that do not.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_bus::Connection;
use icedtea_shell::bus_link::Bus;
use icedtea_shell::tray_items::{Entry, EntryKind, Item, ItemUpdate, Items, Order, follow};
use zbus::{OwnedObjectPath, OwnedVariant, Variant};

type Pictures = Vec<(i32, i32, Vec<u8>)>;

/// A program's icon.
struct Icon {
    id: String,
    title: Arc<Mutex<String>>,
    pictures: Pictures,
    heard: std::sync::mpsc::Sender<String>,
    /// It never says what it is.
    hangs: bool,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Icon {
    fn activate(&self, x: i32, y: i32) {
        let _ = self.heard.send(format!("activate {x},{y}"));
    }

    fn scroll(&self, delta: i32, orientation: &str) {
        let _ = self.heard.send(format!("scroll {delta} {orientation}"));
    }

    #[zbus(property)]
    async fn id(&self) -> String {
        if self.hangs {
            std::future::pending::<()>().await;
        }
        self.id.clone()
    }

    #[zbus(property)]
    fn title(&self) -> String {
        self.title.lock().expect("lock").clone()
    }

    #[zbus(property)]
    fn status(&self) -> String {
        "Active".into()
    }

    #[zbus(property)]
    fn icon_name(&self) -> String {
        "/etc/passwd".into()
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Pictures {
        self.pictures.clone()
    }

    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from("/Menu").expect("a path")
    }

    #[zbus(signal)]
    async fn new_title(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

struct Menu(std::sync::mpsc::Sender<String>);

type Layout = (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>);

fn line(id: i32, properties: &[(&str, Variant<'_>)], children: Vec<OwnedVariant>) -> OwnedVariant {
    let own = |value: &Variant<'_>| value.try_to_owned().expect("a value");
    let properties: HashMap<String, OwnedVariant> = properties
        .iter()
        .map(|(name, value)| (name.to_string(), own(value)))
        .collect();
    let line: Layout = (id, properties, children);
    Variant::from(line).try_into().expect("a value")
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    fn get_layout(&self, _parent: i32, _depth: i32, _names: Vec<String>) -> (u32, Layout) {
        let hidden = line(
            9,
            &[("label", "No".into()), ("visible", false.into())],
            vec![],
        );
        let below = line(4, &[("label", "Below".into())], vec![]);
        let many = (100..500).map(|id| line(id, &[("label", "More".into())], vec![]));
        let mut children = vec![
            line(1, &[("label", "_Open __ it".into())], vec![]),
            hidden,
            line(2, &[("type", "separator".into())], vec![]),
            line(
                3,
                &[
                    ("label", "Sub".into()),
                    ("children-display", "submenu".into()),
                ],
                vec![below],
            ),
            line(
                5,
                &[
                    ("label", "On\nand off".into()),
                    ("toggle-type", "checkmark".into()),
                    ("toggle-state", 1i32.into()),
                    ("enabled", false.into()),
                ],
                vec![],
            ),
        ];
        children.extend(many);
        (1, (0, HashMap::new(), children))
    }

    fn event(&self, id: i32, what: &str, _data: Variant<'_>, _time: u32) {
        let _ = self.0.send(format!("{what} {id}"));
    }
}

struct Stage {
    address: String,
    items: Items,
    told: Receiver<ItemUpdate>,
    _bus: private_bus::PrivateBus,
}

const WITHIN: Duration = Duration::from_secs(20);

impl Stage {
    fn new() -> Option<Stage> {
        let Some(bus) = private_bus::spawn() else {
            eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
            return None;
        };
        let (tell, told) = channel();
        let items = follow(Bus::At(bus.address.clone()), move |news| {
            tell.send(news).is_ok()
        });
        Some(Stage {
            address: bus.address.clone(),
            items: items.expect("a thread"),
            told,
            _bus: bus,
        })
    }

    /// A program with these icons, which has told the watcher of each.
    fn program(&self, icons: Vec<Icon>) -> Connection {
        let heard = icons[0].heard.clone();
        let mut builder = zbus::connection::Builder::address(self.address.as_str())
            .serve_at("/Menu", Menu(heard));
        let count = icons.len();
        for (at, icon) in icons.into_iter().enumerate() {
            builder = builder.serve_at(format!("/Item{at}"), icon);
        }
        let conn = icedtea_bus::connect(builder).expect("a program");
        for at in 0..count {
            self.register(&conn, &format!("/Item{at}"));
        }
        conn
    }

    fn register(&self, conn: &Connection, service: &str) {
        let watcher = "org.kde.StatusNotifierWatcher";
        let deadline = Instant::now() + WITHIN;
        loop {
            let done = conn.call_method(
                Some(watcher),
                "/StatusNotifierWatcher",
                Some(watcher),
                "RegisterStatusNotifierItem",
                &(service,),
            );
            match done {
                Ok(_) => return,
                Err(err) => assert!(Instant::now() < deadline, "no watcher: {err}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn next(&self) -> ItemUpdate {
        self.told.recv_timeout(WITHIN).expect("news")
    }

    fn next_is(&self) -> (String, Item) {
        match self.next() {
            ItemUpdate::Is(name, item) => (name, item),
            other => panic!("{other:?}"),
        }
    }

    fn nothing_comes(&self) {
        let news = self.told.recv_timeout(Duration::from_millis(400));
        assert!(news.is_err(), "{news:?}");
    }
}

fn icon(id: &str) -> (Icon, Receiver<String>) {
    let (heard, hears) = channel();
    let icon = Icon {
        id: id.into(),
        title: Arc::new(Mutex::new(format!("{id}'s\ntitle"))),
        pictures: Vec::new(),
        heard,
        hangs: false,
    };
    (icon, hears)
}

/// It is there from its registration on until its program leaves, tells its news, and is told what
/// is done with it.
// Mutation checks: do not listen for its end; do not read it again; give the second of a name the
// first one's.
#[test]
fn an_icon_lives_as_long_as_its_program() {
    let Some(stage) = Stage::new() else {
        return;
    };
    let (mail, hears) = icon("mail");
    let title = mail.title.clone();
    let program = stage.program(vec![mail]);
    let (name, item) = stage.next_is();
    assert_eq!(
        (name.as_str(), item.name.as_str()),
        ("app:mail", "mail's title")
    );
    assert_eq!(item.icon, "", "a path is no icon");
    assert!(item.has_menu && !item.is_menu && !item.is_passive);

    // Another of the same name has its own place, and the same one again is none.
    let (second, _hears) = icon("mail");
    let other = stage.program(vec![second]);
    assert_eq!(stage.next_is().0, "app:mail 2");
    stage.register(&program, "/Item0");
    stage.nothing_comes();

    for (order, heard) in [
        (Order::Activate(3, 4), "activate 3,4"),
        (Order::Scroll(-1), "scroll -1 vertical"),
        (Order::Press(5), "clicked 5"),
    ] {
        stage.items.order("app:mail", order);
        assert_eq!(hears.recv_timeout(WITHIN).expect("told"), heard);
    }

    // Much news at once is read once or twice, and told if there is any.
    let item = "org.kde.StatusNotifierItem";
    let tell = |text: &str| {
        for at in 0..50 {
            *title.lock().expect("lock") = format!("{text}{}", " ".repeat(at % 2));
            program
                .emit_signal(None::<&str>, "/Item0", item, "NewTitle", &())
                .expect("news");
        }
    };
    tell("New");
    assert_eq!(stage.next_is().1.name.trim(), "New");
    std::thread::sleep(Duration::from_millis(500));
    assert!(stage.told.try_iter().count() <= 2);
    *title.lock().expect("lock") = "New".into();
    program
        .emit_signal(None::<&str>, "/Item0", item, "NewTitle", &())
        .expect("news");
    std::thread::sleep(Duration::from_millis(500));
    let _ = stage.told.try_iter().count();
    program
        .emit_signal(None::<&str>, "/Item0", item, "NewTitle", &())
        .expect("news");
    stage.nothing_comes();

    program.close().expect("it leaves");
    assert_eq!(stage.next(), ItemUpdate::Went("app:mail".into()));
    drop(other);
}

/// The menu is what the program says, held to its limits.
// Mutation checks: count no entries; show what is hidden.
#[test]
fn a_menu_is_read_when_it_is_asked_for() {
    let Some(stage) = Stage::new() else {
        return;
    };
    let (mail, _hears) = icon("mail");
    let _program = stage.program(vec![mail]);
    stage.next_is();
    stage.items.order("app:mail", Order::OpenMenu);
    let ItemUpdate::Menu(name, entries) = stage.next() else {
        panic!("no menu");
    };
    assert_eq!(name, "app:mail");
    let entry = |id: i32, label: &str, is_enabled, kind| Entry {
        id,
        label: label.into(),
        is_enabled,
        kind,
    };
    let below = vec![entry(4, "Below", true, EntryKind::Plain)];
    assert_eq!(
        entries[..4],
        [
            entry(1, "Open _ it", true, EntryKind::Plain),
            entry(2, "", true, EntryKind::Line),
            entry(3, "Sub", true, EntryKind::Menu(below)),
            entry(5, "On and off", false, EntryKind::Check(true)),
        ]
    );
    // With the one below, and the hidden one.
    assert_eq!(entries.len(), 200 - 2);
}

/// A program that does not answer has no icon and holds up no other; one with too many has eight;
/// pictures are what they say, or none.
// Mutation checks: wait for each in turn; count none; take a picture by its size alone.
#[test]
fn a_bad_program_harms_no_other() {
    let Some(stage) = Stage::new() else {
        return;
    };
    let (mut silent, _hears) = icon("silent");
    silent.hangs = true;
    let _silent = stage.program(vec![silent]);
    let began = Instant::now();
    let (mut mail, _hears) = icon("mail");
    let whole = |side: i32| vec![200u8; (side * side * 4) as usize];
    mail.pictures = vec![
        (16, 16, whole(16)),
        (100, 100, whole(99)),
        (-5, 16, whole(16)),
        (i32::MAX, i32::MAX, whole(1)),
        (300, 300, whole(300)),
        (32, 32, whole(32)),
    ];
    let _mail = stage.program(vec![mail]);
    let (name, item) = stage.next_is();
    assert_eq!(name, "app:mail");
    assert!(began.elapsed() < Duration::from_secs(2));
    assert_eq!(format!("{:?}", item.pixels), "Some(Pixels(32x32))");

    let many = (0..12).map(|at| icon(&format!("m{at:02}")).0).collect();
    let _many = stage.program(many);
    for _ in 0..8 {
        assert!(stage.next_is().0.starts_with("app:m"));
    }
    std::thread::sleep(Duration::from_secs(3));
    stage.nothing_comes();
}
