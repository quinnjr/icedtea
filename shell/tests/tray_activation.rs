//! A click on the icon of a program lets that come to the front: the shell's part and the
//! compositor's, on a bus of the test's own. The test is the program, and has the shell's name.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use icedtea_compositor::dbus::DbCommand;
use icedtea_contract::{SHELL_BUS_NAME, WindowId};
use icedtea_harness::{Compositor, TestClient, VirtualKeyboardClient};
use icedtea_shell::bus_link::Bus;
use icedtea_shell::tray_items::{ItemUpdate, Order, follow};

const WITHIN: Duration = Duration::from_secs(20);
const WATCHER: &str = "org.kde.StatusNotifierWatcher";

struct Icon(Sender<Option<String>>);

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Icon {
    fn activate(&self, _x: i32, _y: i32) {
        let _ = self.0.send(None);
    }

    fn provide_xdg_activation_token(&self, token: String) {
        let _ = self.0.send(Some(token));
    }

    #[zbus(property)]
    fn id(&self) -> String {
        "mail".into()
    }
}

struct Desktop {
    compositor: Compositor,
    mail: TestClient,
    other: TestClient,
    others: WindowId,
}

impl Desktop {
    fn work_in_other(&mut self) {
        self.compositor.send(DbCommand::Focus(self.others));
        let other = &mut self.other;
        assert!(other.wait_until(TestClient::toplevel_has_keyboard));
        self.mail.pump();
    }

    /// Whether the program has the keyboard once it has asked for that.
    fn asks(&mut self, token: &str) -> bool {
        self.mail.activate_self(token);
        self.compositor.settle();
        let windows = self.compositor.snapshot().windows;
        let mail = windows.iter().find(|it| it.app_id == "mail");
        let mail = mail.expect("its window");
        assert!(mail.focused || mail.attention, "it is not heard");
        mail.focused
    }
}

/// The token comes before the click, as the program asks with it then.
fn token_of(hears: &Receiver<Option<String>>) -> Option<String> {
    let token = hears.recv_timeout(WITHIN).expect("a call")?;
    assert_eq!(hears.recv_timeout(WITHIN).expect("the click"), None);
    Some(token)
}

// Mutation checks: do not tell the compositor; give no token; give it after the click.
#[test]
fn a_program_comes_to_the_front_for_a_click_on_its_icon() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    // SAFETY: the only test here, and nothing else runs yet.
    unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &bus.address) };
    let compositor = Compositor::spawn();
    // SAFETY: what the compositor has started does not look at this.
    unsafe { std::env::set_var("WAYLAND_DISPLAY", &compositor.socket) };
    let _keyboard = VirtualKeyboardClient::spawn(&compositor.socket);
    let (_, no_events) = crossbeam_channel::unbounded();
    let (_service, _) = icedtea_compositor::dbus::spawn_service(
        no_events,
        compositor.commands.clone(),
        crossbeam_channel::never(),
        compositor.wake_handle(),
    );
    let mail = TestClient::map_toplevel(&compositor.socket, "mail", "Mail");
    let other = TestClient::map_toplevel(&compositor.socket, "other", "Other");
    let windows = compositor.snapshot().windows;
    let others = windows.iter().find(|it| it.app_id == "other");
    let others = others.expect("its window").id;
    let mut it = Desktop {
        compositor,
        mail,
        other,
        others,
    };

    let connect = || zbus::connection::Builder::address(bus.address.as_str());
    let shell = icedtea_bus::connect(connect()).expect("the shell");
    let (tell, told) = channel();
    let at = Bus::At(bus.address.clone());
    let items = follow(at, move |news| tell.send(news).is_ok()).expect("a thread");
    let (heard, hears) = channel();
    let program = connect().serve_at("/StatusNotifierItem", Icon(heard));
    let program = icedtea_bus::connect(program).expect("the program");
    let deadline = Instant::now() + WITHIN;
    let register = || {
        let (path, call) = ("/StatusNotifierWatcher", "RegisterStatusNotifierItem");
        let item = &("/StatusNotifierItem",);
        program.call_method(Some(WATCHER), path, Some(WATCHER), call, item)
    };
    while let Err(err) = register() {
        assert!(Instant::now() < deadline, "no watcher: {err}");
        std::thread::sleep(Duration::from_millis(20));
    }
    let news = told.recv_timeout(WITHIN).expect("news");
    assert!(matches!(news, ItemUpdate::Is(name, _) if name == "app:mail"));

    // Nobody is the shell yet, so the click is not taken for one of the user.
    it.work_in_other();
    items.order("app:mail", Order::Activate(0, 0));
    let token = token_of(&hears).expect("a token");
    assert!(!it.asks(&token), "for a click that nobody tells of");

    // The compositor hears of the shell in its own time.
    shell.request_name(SHELL_BUS_NAME).expect("the name");
    let deadline = Instant::now() + WITHIN;
    loop {
        it.work_in_other();
        items.order("app:mail", Order::Activate(0, 0));
        let token = token_of(&hears).expect("a token");
        if it.asks(&token) {
            break;
        }
        assert!(Instant::now() < deadline, "it does not come to the front");
    }
    // A token is gone once it was used, but anyone can have another.
    it.work_in_other();
    let own = it.mail.create_activation_token(None, false);
    assert!(!it.asks(&own), "it comes to the front again");

    // One that shows a hidden window again needs no click for it.
    it.mail.unmap();
    it.compositor.settle();
    it.mail.remap();
    let mail = &mut it.mail;
    assert!(mail.wait_until(TestClient::toplevel_has_keyboard), "shown");
}
