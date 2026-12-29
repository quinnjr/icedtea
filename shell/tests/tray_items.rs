//! The icons of other programs, on a bus of the test's own: programs that do as the protocols say,
//! and some that do not.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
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
    /// It does not say what it is.
    hangs: Arc<AtomicBool>,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Icon {
    fn activate(&self, x: i32, y: i32) -> zbus::fdo::Result<()> {
        if self.id == "menu-only" {
            let no = "there is no such method".to_string();
            return Err(zbus::fdo::Error::UnknownMethod(no));
        }
        let _ = self.heard.send(format!("activate {x},{y}"));
        Ok(())
    }

    fn scroll(&self, delta: i32, orientation: &str) {
        let _ = self.heard.send(format!("scroll {delta} {orientation}"));
    }

    #[zbus(property)]
    async fn id(&self) -> String {
        if self.hangs.load(Ordering::SeqCst) {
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
        let path = if self.id == "no-menu" { "/" } else { "/Menu" };
        OwnedObjectPath::try_from(path).expect("a path")
    }

    #[zbus(signal)]
    async fn new_title(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

/// What is in its first menu comes with that being unfolded. It says nothing more once `BREAKS` is.
struct Menu(std::sync::mpsc::Sender<String>, AtomicI32);

const BREAKS: i32 = 77;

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
    fn about_to_show(&self, id: i32) -> bool {
        if self.1.load(Ordering::SeqCst) != BREAKS {
            self.1.store(id, Ordering::SeqCst);
        }
        false
    }

    fn get_layout(
        &self,
        _parent: i32,
        _depth: i32,
        _names: Vec<String>,
    ) -> zbus::fdo::Result<(u32, Layout)> {
        let unfolded = self.1.load(Ordering::SeqCst);
        if unfolded == BREAKS {
            return Err(zbus::fdo::Error::Failed("no".into()));
        }
        let hidden = line(
            9,
            &[("label", "No".into()), ("visible", false.into())],
            vec![],
        );
        let label = if unfolded == 3 {
            "Below, unfolded"
        } else {
            "Below"
        };
        let below = line(4, &[("label", label.into())], vec![]);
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
        Ok((1, (0, HashMap::new(), children)))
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
            .serve_at("/Menu", Menu(heard, AtomicI32::new(0)));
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
        hangs: Arc::default(),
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
    let taken = ItemUpdate::Activated("app:mail".into(), true);
    assert_eq!(stage.next(), taken);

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
// Mutation checks: count no entries; show what is hidden; have an empty one without an answer.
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

    stage.items.order("app:mail", Order::Unfold(3));
    let ItemUpdate::Menu(_, entries) = stage.next() else {
        panic!("no menu");
    };
    let below = vec![entry(4, "Below, unfolded", true, EntryKind::Plain)];
    assert_eq!(entries[2].kind, EntryKind::Menu(below));

    // Without an answer what is known stays, or there is none.
    stage.items.order("app:mail", Order::Unfold(BREAKS));
    stage.nothing_comes();
    stage.items.order("app:mail", Order::OpenMenu);
    assert_eq!(stage.next(), ItemUpdate::NoMenu("app:mail".into()));

    // One that has none is not said to keep it back.
    let (icon, _hears) = icon("no-menu");
    let _other = stage.program(vec![icon]);
    assert!(!stage.next_is().1.has_menu);
    stage.items.order("app:no-menu", Order::OpenMenu);
    let nothing = ItemUpdate::Menu("app:no-menu".into(), Vec::new());
    assert_eq!(stage.next(), nothing);
}

/// A program that has only a menu says so to a click; one that hangs has it.
// Mutation checks: take silence for a no; take a no for a yes.
#[test]
fn a_click_can_be_refused() {
    let Some(stage) = Stage::new() else {
        return;
    };
    let (menu, _hears) = icon("menu-only");
    let _program = stage.program(vec![menu]);
    stage.next_is();
    stage.items.order("app:menu-only", Order::Activate(0, 0));
    let refused = ItemUpdate::Activated("app:menu-only".into(), false);
    assert_eq!(stage.next(), refused);
}

/// An icon whose program was too busy to say what it is comes once that can; and one of Chromium
/// goes by its program, as its number is another each time.
// Mutation checks: give up after the first time; go by the number.
#[test]
fn an_icon_may_come_late() {
    let Some(stage) = Stage::new() else {
        return;
    };
    let (late, _hears) = icon("chrome_status_icon_7");
    let hangs = Arc::clone(&late.hangs);
    hangs.store(true, Ordering::SeqCst);
    let _program = stage.program(vec![late]);
    let news = stage.told.recv_timeout(Duration::from_secs(3));
    assert!(news.is_err(), "{news:?}");
    hangs.store(false, Ordering::SeqCst);
    let this = std::env::current_exe().expect("a program");
    let this = this.file_name().expect("a name").to_string_lossy();
    let (name, _) = stage.next_is();
    let expected = format!("app:chrome_status_icon {this}");
    assert_eq!(name, expected);
}

/// Another program that shows the icons keeps them until it leaves, and none takes them from us.
// Mutation checks: replace it; let us be replaced; try once.
#[test]
fn there_is_one_watcher_at_a_time() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let connect = || {
        let builder = zbus::connection::Builder::address(bus.address.as_str());
        icedtea_bus::connect(builder).expect("a program")
    };
    let watcher = "org.kde.StatusNotifierWatcher";
    let owner = |conn: &Connection| {
        let bus = "org.freedesktop.DBus";
        let path = "/org/freedesktop/DBus";
        let answer = conn.call_method(Some(bus), path, Some(bus), "GetNameOwner", &(watcher,));
        let answer = answer.ok()?.body().deserialize::<String>();
        Some(answer.expect("a name"))
    };
    let (first, second) = (connect(), connect());
    // It would let go of it.
    use zbus::fdo::RequestNameFlags as Flags;
    let flags = Flags::ALLOW_REPLACEMENT | Flags::DO_NOT_QUEUE;
    first
        .request_name_with_flags(watcher, flags)
        .expect("the name");
    let had = owner(&second);
    let (tell, told) = channel();
    let items = follow(Bus::At(bus.address.clone()), move |news| {
        tell.send(news).is_ok()
    });
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(owner(&second), had);
    assert!(told.try_recv().is_err(), "it waits");
    assert!(first.release_name(watcher).expect("released"));
    let deadline = Instant::now() + WITHIN;
    while owner(&second).is_none() {
        assert!(Instant::now() < deadline, "nobody has the name");
        std::thread::sleep(Duration::from_millis(20));
    }
    let has = owner(&second);
    let flags = Flags::REPLACE_EXISTING | Flags::DO_NOT_QUEUE;
    let taken = second.request_name_with_flags(watcher, flags);
    assert!(taken.is_err() || owner(&second) == has, "{taken:?}");
    drop(items);
}

/// A program that does not answer has no icon and holds up no other; one with too many has eight;
/// pictures are what they say, or none.
// Mutation checks: wait for each in turn; count none; take a picture by its size alone.
#[test]
fn a_bad_program_harms_no_other() {
    let Some(stage) = Stage::new() else {
        return;
    };
    let (silent, _hears) = icon("silent");
    silent.hangs.store(true, Ordering::SeqCst);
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
