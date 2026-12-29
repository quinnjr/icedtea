//! The pop-ups of the notification area under the harness compositor: what a click, the wheel and
//! the keyboard have the devices do.

mod support;

use std::sync::Arc;
use std::time::Duration;

use icedtea_contract::Pixels;
use icedtea_contract::system::{
    AudioDevice, AudioState, AudioStream, BluetoothDevice, BluetoothState, BrightnessState, Charge,
    Connection, ConnectionKind, Link, NetworkState, PairingKind, PairingRequest, Peripheral,
    PeripheralKind, PowerState, Reach, SystemError, WifiNetwork, WifiSecurity,
};
use icedtea_harness::{DataControlClient, VirtualKeyboardClient};
use icedtea_shell::panel::Msg;
use icedtea_shell::tray::SystemUpdate;
use icedtea_shell::tray_items::{Entry, EntryKind, Item, ItemUpdate};
use icedtea_ui::gallery::Theme;
use icedtea_ui::window::pointer::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
use support::Panel;

const KEY_ESCAPE: u32 = 1;
const KEY_1: u32 = 2;
const KEY_ENTER: u32 = 28;
const KEY_CTRL: u32 = 29;
const KEY_A: u32 = 30;
const KEY_C: u32 = 46;
const KEY_V: u32 = 47;
const KEY_KP8: u32 = 72;
const KEY_KP4: u32 = 75;
const KEY_KP6: u32 = 77;
const KEY_KP2: u32 = 80;
const KEY_UP: u32 = 103;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_DOWN: u32 = 108;
const KEY_MENU: u32 = 127;

fn tell(panel: &Panel, news: SystemUpdate) {
    panel.send(Msg::System(Arc::new(news)));
}

fn device(name: &str, description: &str, volume: u32, is_default: bool) -> AudioDevice {
    AudioDevice {
        name: name.into(),
        description: description.into(),
        volume,
        is_default,
        ..AudioDevice::default()
    }
}

fn wifi(name: &str, security: WifiSecurity, strength: u32, uuid: &str) -> WifiNetwork {
    WifiNetwork {
        ssid: name.into(),
        name: name.into(),
        security,
        strength,
        uuid: uuid.into(),
        link: Link::Off,
    }
}

fn stream(index: u32, app: &str, volume: u32) -> AudioStream {
    AudioStream {
        index,
        app: app.into(),
        volume,
        ..AudioStream::default()
    }
}

/// Have a laptop with something of everything.
fn seed(panel: &Panel) {
    let mut home = wifi("Home", WifiSecurity::Personal, 82, "1");
    home.link = Link::On;
    let connection = |uuid: &str, name: &str, kind, link| Connection {
        uuid: uuid.into(),
        name: name.into(),
        kind,
        link,
    };
    let bluetooth = |address: &str, name: &str, icon: &str, paired, connected| BluetoothDevice {
        address: address.into(),
        name: name.into(),
        icon: icon.into(),
        paired,
        connected,
        has_battery: connected,
        battery: 70,
    };
    let news = [
        SystemUpdate::Audio(AudioState {
            available: true,
            outputs: vec![
                device("speakers", "Speakers", 45, true),
                device("headset", "Headset", 60, false),
            ],
            inputs: vec![device("mic", "Built-in microphone", 80, true)],
            streams: vec![stream(1, "Firefox", 80), stream(2, "Music", 55)],
        }),
        SystemUpdate::Network(NetworkState {
            available: true,
            enabled: true,
            reach: Reach::Online,
            primary: "1".into(),
            has_wifi: true,
            wifi_enabled: true,
            networks: vec![
                home,
                wifi("Cafe on the corner", WifiSecurity::Personal, 55, ""),
                wifi("Library", WifiSecurity::Open, 35, ""),
                wifi("Campus", WifiSecurity::Enterprise, 20, ""),
            ],
            connections: vec![
                connection("1", "Home", ConnectionKind::Wifi, Link::On),
                connection("2", "Wired", ConnectionKind::Wired, Link::Off),
            ],
            ..NetworkState::default()
        }),
        SystemUpdate::Power(PowerState {
            available: true,
            on_battery: true,
            has_battery: true,
            percentage: 82,
            charge: Charge::Discharging,
            minutes_left: 220,
            peripherals: vec![Peripheral {
                name: "Mouse".into(),
                kind: PeripheralKind::Mouse,
                percentage: 60,
                charging: false,
            }],
            profiles: ["power-saver", "balanced", "performance"]
                .map(String::from)
                .to_vec(),
            profile: "balanced".into(),
            ..PowerState::default()
        }),
        SystemUpdate::Brightness(BrightnessState {
            available: true,
            percent: 70,
            levels: 100,
        }),
        SystemUpdate::Bluetooth(BluetoothState {
            available: true,
            has_adapter: true,
            powered: true,
            discovering: true,
            devices: vec![
                bluetooth("A", "Headset", "audio-headset", true, true),
                bluetooth("B", "Mouse", "input-mouse", true, false),
                bluetooth("C", "Phone", "phone", false, false),
            ],
        }),
    ];
    for news in news {
        tell(panel, news);
    }
    panel.wait_for("alloc tray_icon_battery ");
    panel.wait_for("alloc tray_more ");
}

fn told(panel: &Panel) -> Vec<String> {
    std::mem::take(&mut *panel.system.0.lock().expect("lock"))
}

fn wait_told(panel: &Panel, expected: &[&str]) {
    let what = format!("{expected:?}");
    let mut all = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while all.len() < expected.len() {
        assert!(std::time::Instant::now() < deadline, "{what}, not {all:?}");
        std::thread::sleep(Duration::from_millis(20));
        all.extend(told(panel));
    }
    assert_eq!(all, expected);
}

/// Open the pop-up of an icon in the bar.
fn open(panel: &mut Panel, name: &str, below: i32) {
    let (x, y) = panel.point(&format!("tray_icon_{name}"));
    panel.click(x, y + below);
    panel.wait_until(|_| !panel.popup_report().is_empty(), "it opens");
}

/// The pop-up has what has this id.
fn wait_there(panel: &Panel, id: &str) {
    panel.wait_for(&format!("popup {id} "));
}

/// Where it is once the pop-up has its size: at the bottom of the screen all of it moves with that.
fn settled(panel: &Panel, id: &str) -> (i32, i32) {
    let mut at = panel.popup_point(id);
    loop {
        std::thread::sleep(Duration::from_millis(400));
        let now = panel.popup_point(id);
        if now == at {
            return at;
        }
        at = now;
    }
}

/// The wheel over the sound's icon changes the volume by 5 % for each notch, and the middle button
/// has it off. No pop-up opens.
#[test]
fn the_wheel_and_the_middle_button_are_for_the_sound() {
    let mut panel = Panel::spawn(Theme::Dark);
    seed(&panel);
    told(&panel);
    let (x, y) = panel.point("tray_icon_sound");
    panel.wheel(x, y);
    wait_told(&panel, &["Output 40"]);
    panel.wheel(x, y);
    wait_told(&panel, &["Output 35"]);
    panel.click_button(x, y, BTN_MIDDLE);
    wait_told(&panel, &["OutputMuted 1"]);
    panel.click_button(x, y, BTN_MIDDLE);
    wait_told(&panel, &["OutputMuted 0"]);
    let (x, y) = panel.point("tray_icon_battery");
    panel.wheel(x, y);
    std::thread::sleep(Duration::from_millis(300));
    assert!(told(&panel).is_empty(), "the battery has no wheel");
    assert!(panel.popup_report().is_empty());
}

/// A password is typed and tried, once for each press; what went wrong is said below the network.
#[test]
fn a_network_is_joined_with_its_password() {
    let mut panel = Panel::spawn(Theme::Dark);
    let mut keyboard = VirtualKeyboardClient::spawn(&panel.compositor.socket);
    seed(&panel);
    open(&mut panel, "network", 0);
    wait_told(&panel, &["[] Scan"]);
    let (x, y) = panel.popup_point("tray_row_1");
    panel.click(x, y);
    wait_there(&panel, "tray_passphrase");
    std::thread::sleep(Duration::from_millis(300));
    for _ in 0..7 {
        keyboard.key_press(KEY_A);
    }
    keyboard.key_press(KEY_ENTER);
    std::thread::sleep(Duration::from_millis(300));
    assert!(told(&panel).is_empty(), "too short for a password");
    keyboard.key_press(KEY_A);
    std::thread::sleep(Duration::from_millis(200));
    keyboard.key_press(KEY_ENTER);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let join = loop {
        assert!(std::time::Instant::now() < deadline, "nothing is joined");
        std::thread::sleep(Duration::from_millis(20));
        if let Some(join) = told(&panel).pop() {
            break join;
        }
    };
    assert!(join.contains("Join {") && join.contains("passphrase: Secret"));
    let row = join[1..].split("] ").next().expect("a row").to_string();
    let wrong = Err(Some(SystemError::BadPassphrase));
    tell(&panel, SystemUpdate::Done(row, wrong));
    wait_there(&panel, "tray_problem");
    wait_there(&panel, "tray_passphrase");
}

/// A password that was copied elsewhere can be put in, and nobody is told it by that field.
// Mutation checks: ask for it without the time to answer; copy what is hidden.
#[test]
fn a_password_is_pasted() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mime = "text/plain;charset=utf-8";
    let mut panel = Panel::spawn(Theme::Dark);
    let mut keyboard = VirtualKeyboardClient::spawn(&panel.compositor.socket);
    let socket = panel.compositor.socket.clone();
    let is_done = Arc::new(AtomicBool::new(false));
    let until = Arc::clone(&is_done);
    let owner = std::thread::spawn(move || {
        let mut elsewhere = DataControlClient::spawn(&socket);
        elsewhere.set_clipboard(mime, b"copied word\n");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !until.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            elsewhere.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        elsewhere.source_sends()
    });
    seed(&panel);
    open(&mut panel, "network", 0);
    wait_told(&panel, &["[] Scan"]);
    let (x, y) = panel.popup_point("tray_row_1");
    panel.click(x, y);
    wait_there(&panel, "tray_passphrase");
    let mut with_ctrl = |key| {
        std::thread::sleep(Duration::from_millis(300));
        keyboard.key_down(KEY_CTRL);
        keyboard.key_press(key);
        keyboard.key_up(KEY_CTRL);
        std::thread::sleep(Duration::from_millis(300));
    };
    with_ctrl(KEY_V);
    // What was put in is no more on offer than before.
    with_ctrl(KEY_A);
    with_ctrl(KEY_C);
    keyboard.key_press(KEY_ENTER);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let join = loop {
        assert!(std::time::Instant::now() < deadline, "nothing is joined");
        std::thread::sleep(Duration::from_millis(20));
        if let Some(join) = told(&panel).pop() {
            break join;
        }
    };
    assert!(join.contains("Join {"), "{join}");
    let given = panel.system.1.lock().expect("lock").clone();
    assert_eq!(given, ["copied word"]);
    is_done.store(true, Ordering::SeqCst);
    assert_eq!(owner.join().expect("the owner"), 1);
}

/// The field that is there again after a password was refused has the keyboard, whenever the
/// service comes to say so; unless the user has gone elsewhere, where it stays.
// Mutation checks: ask for it before it is there, or not again; take the keyboard from another row.
#[test]
fn a_refused_password_is_typed_again() {
    let mut panel = Panel::spawn(Theme::Dark);
    let mut keyboard = VirtualKeyboardClient::spawn(&panel.compositor.socket);
    seed(&panel);
    open(&mut panel, "network", 0);
    wait_told(&panel, &["[] Scan"]);
    let (x, y) = panel.popup_point("tray_row_1");
    panel.click(x, y);
    wait_there(&panel, "tray_passphrase");
    let state = |link| {
        let mut home = wifi("Home", WifiSecurity::Personal, 82, "1");
        home.link = Link::On;
        let mut cafe = wifi("Cafe on the corner", WifiSecurity::Personal, 55, "");
        cafe.link = link;
        SystemUpdate::Network(NetworkState {
            available: true,
            enabled: true,
            reach: Reach::Online,
            has_wifi: true,
            wifi_enabled: true,
            networks: vec![home, cafe],
            ..NetworkState::default()
        })
    };
    let pause = || std::thread::sleep(Duration::from_millis(300));
    // Type a password and have it tried. The row, if it was.
    let mut try_one = |panel: &Panel| {
        pause();
        for _ in 0..8 {
            keyboard.key_press(KEY_A);
        }
        pause();
        keyboard.key_press(KEY_ENTER);
        pause();
        let task = told(panel).pop()?;
        assert!(task.contains("Join {"), "{task}");
        Some(task[1..].split("] ").next()?.to_string())
    };
    let row = try_one(&panel).expect("the first one is tried");
    let refuse = |panel: &Panel, is_late: bool| {
        if is_late {
            tell(panel, state(Link::Connecting));
        }
        pause();
        let wrong = Err(Some(SystemError::BadPassphrase));
        tell(panel, SystemUpdate::Done(row.clone(), wrong));
        pause();
        if is_late {
            tell(panel, state(Link::Off));
        }
        wait_there(panel, "tray_passphrase");
    };
    for is_late in [false, true, true] {
        refuse(&panel, is_late);
        let again = try_one(&panel);
        assert_eq!(again.as_ref(), Some(&row), "late: {is_late}");
    }
    // The user goes to another row, and presses that.
    let (x, y) = panel.popup_point("tray_row_0");
    panel.click(x, y);
    pause();
    panel.click(x, y);
    refuse_quietly(&panel, &row);
    pause();
    assert_eq!(try_one(&panel), None, "it is elsewhere");
}

fn refuse_quietly(panel: &Panel, row: &str) {
    let wrong = Err(Some(SystemError::BadPassphrase));
    tell(panel, SystemUpdate::Done(row.to_string(), wrong));
}

/// The wheel over a slider is for that, and does not scroll the pop-up.
// Mutation check: leave the wheel to what is around the slider.
#[test]
fn the_wheel_turns_the_slider_below_it() {
    let mut panel = Panel::spawn(Theme::Dark);
    seed(&panel);
    open(&mut panel, "sound", 0);
    told(&panel);
    for (slider, to) in [
        ("Output", "Output 40"),
        ("Stream(2)", "Stream(2) 50"),
        ("Input", "Input 75"),
    ] {
        let (x, y) = panel.popup_point(&format!("tray_slider_{slider}"));
        panel.wheel(x, y);
        wait_told(&panel, &[to]);
    }
}

/// The right button and the Menu key show what else can be done with a network or a device. One
/// that is in use is asked about, and stays unless the user says so once more.
// Mutation checks: show it for one that is not saved; have the keyboard do nothing; do not ask; ask
// about one that is not in use; have the keyboard on what forgets it, or on nothing after it.
#[test]
fn what_is_known_can_be_forgotten() {
    let mut panel = Panel::spawn(Theme::Dark);
    let mut keyboard = VirtualKeyboardClient::spawn(&panel.compositor.socket);
    seed(&panel);
    open(&mut panel, "network", 0);
    wait_told(&panel, &["[] Scan"]);
    // One that is not saved has nothing.
    let (x, y) = panel.popup_point("tray_row_2");
    panel.click_button(x, y, BTN_RIGHT);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !panel
            .popup_report()
            .iter()
            .any(|line| line.contains("tray_more_of_row"))
    );
    let (x, y) = panel.popup_point("tray_row_0");
    panel.click_button(x, y, BTN_RIGHT);
    wait_there(&panel, "tray_more_of_row");
    std::thread::sleep(Duration::from_millis(300));
    keyboard.key_press(KEY_ENTER);
    wait_there(&panel, "tray_keep");
    std::thread::sleep(Duration::from_millis(300));
    keyboard.key_press(KEY_ENTER);
    let is_there = |id: &str| panel.popup_report().iter().any(|line| line.contains(id));
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while is_there("tray_keep") || is_there("tray_more_of_row") {
        assert!(std::time::Instant::now() < deadline, "it still asks");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(told(&panel).is_empty(), "it is kept");
    // The row has the keyboard again.
    std::thread::sleep(Duration::from_millis(300));
    keyboard.key_press(KEY_MENU);
    wait_there(&panel, "tray_more_of_row");
    keyboard.key_press(KEY_ESCAPE);
    panel.wait_until(|_| panel.popup_report().is_empty(), "it closes");
    open(&mut panel, "network", 0);
    wait_told(&panel, &["[] Scan"]);
    wait_there(&panel, "tray_row_0");
    panel.click_button(x, y, BTN_RIGHT);
    wait_there(&panel, "tray_more_of_row");
    let (x, y) = panel.popup_point("tray_more_of_row");
    panel.click(x, y);
    wait_there(&panel, "tray_sure");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(panel.popup_point("tray_keep").0, x, "for a double click");
    let (x, y) = panel.popup_point("tray_more_of_row");
    panel.click(x, y);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let task = loop {
        assert!(std::time::Instant::now() < deadline, "nothing is forgotten");
        std::thread::sleep(Duration::from_millis(20));
        if let Some(task) = told(&panel).pop() {
            break task;
        }
    };
    assert!(task.ends_with(r#"Forget("1")"#), "{task}");

    let more = panel.point("tray_more");
    panel.click(more.0, more.1);
    wait_there(&panel, "tray_icon_bluetooth");
    let (x, y) = panel.popup_point("tray_icon_bluetooth");
    panel.click(x, y);
    wait_told(&panel, &["Search 1"]);
    wait_there(&panel, "tray_row_1");
    let (x, y) = panel.popup_point("tray_row_1");
    panel.click_button(x, y, BTN_RIGHT);
    wait_there(&panel, "tray_more_of_row");
    let (x, y) = panel.popup_point("tray_more_of_row");
    panel.click(x, y);
    wait_told(&panel, &[r#"[device B] Remove("B")"#]);

    // A device that is not in the list asks: it says which one it is. Enter answers it.
    let question = PairingRequest {
        id: 4,
        address: "11:22".into(),
        name: "Keyboard".into(),
        kind: PairingKind::EnterPasskey,
        code: String::new(),
    };
    tell(&panel, SystemUpdate::Question(question));
    wait_there(&panel, "tray_who_asks");
    wait_there(&panel, "tray_code");
    std::thread::sleep(Duration::from_millis(300));
    keyboard.key_press(KEY_ENTER);
    keyboard.key_press(KEY_1);
    std::thread::sleep(Duration::from_millis(300));
    assert!(told(&panel).is_empty(), "there was no number yet");
    keyboard.key_press(KEY_ENTER);
    wait_told(&panel, &[r#"[] Answer(4, true, "1")"#]);

    // Any other begins with what does no harm, and the arrows stay with it.
    let all = [KEY_UP, KEY_RIGHT, KEY_DOWN];
    let ways = [
        (PairingKind::Compare, vec![], "[] Answer(5, false, \"\")"),
        (
            PairingKind::Compare,
            all.to_vec(),
            "[] Answer(5, false, \"\")",
        ),
        // Those of the keypad are no other, without Num Lock.
        (
            PairingKind::Compare,
            vec![KEY_KP8, KEY_KP6, KEY_KP2],
            "[] Answer(5, false, \"\")",
        ),
        (
            PairingKind::Compare,
            vec![KEY_KP4, KEY_KP8, KEY_KP2],
            "[] Answer(5, true, \"\")",
        ),
        (
            PairingKind::Authorize,
            vec![KEY_LEFT, KEY_RIGHT],
            "[] Answer(5, false, \"\")",
        ),
        (
            PairingKind::Authorize,
            vec![KEY_LEFT, KEY_LEFT, KEY_UP, KEY_DOWN],
            "[] Answer(5, true, \"\")",
        ),
        (
            PairingKind::Show,
            [&all[..], &[KEY_LEFT]].concat(),
            "[bluetooth] CancelPairing",
        ),
    ];
    for (kind, keys, expected) in ways {
        let question = PairingRequest {
            id: 5,
            address: "11:22".into(),
            name: "Keyboard".into(),
            kind,
            code: "482913".into(),
        };
        tell(&panel, SystemUpdate::Question(question));
        wait_there(&panel, "tray_no");
        std::thread::sleep(Duration::from_millis(300));
        for key in keys {
            keyboard.key_press(key);
        }
        keyboard.key_press(KEY_ENTER);
        wait_told(&panel, &[expected]);
        panel.wait_until(
            |_| {
                let report = panel.popup_report();
                kind == PairingKind::Show
                    || !report.iter().any(|it| it.starts_with("popup tray_no "))
            },
            "it is answered",
        );
    }
}

/// The icon of another program is behind the arrow at first, and is put where the user wants it. A
/// click is for its program, and the right button has its menu, whose entries are pressed once.
// Mutation checks: open a pop-up by a click; keep it after an entry; ask for the menu twice.
#[test]
fn an_icon_of_another_program_has_its_menu() {
    let mut panel = Panel::spawn(Theme::Dark);
    seed(&panel);
    told(&panel);
    let item = |is_menu| Item {
        name: "Mail".into(),
        icon: String::new(),
        pixels: Pixels::new(1, 1, vec![200; 4]),
        is_passive: false,
        is_menu,
        has_menu: true,
    };
    let is = |is_menu| SystemUpdate::Item(ItemUpdate::Is("app:mail".into(), item(is_menu)));
    tell(&panel, is(false));
    let more = panel.point("tray_more");
    panel.click(more.0, more.1);
    wait_there(&panel, "tray_icon_app:mail");
    let (x, y) = panel.popup_point("tray_icon_app:mail");
    panel.click_button(x, y, BTN_RIGHT);
    wait_told(&panel, &["app:mail OpenMenu"]);
    wait_there(&panel, "tray_first");
    let (x, y) = panel.popup_point("tray_first");
    panel.click(x, y);
    panel.wait_for("alloc tray_icon_app:mail ");
    panel.wait_until(|_| panel.popup_report().is_empty(), "it is in the bar");

    let (x, y) = panel.point("tray_icon_app:mail");
    panel.click(x, y);
    wait_told(&panel, &["app:mail Activate(0, 0)"]);
    panel.click_button(x, y, BTN_MIDDLE);
    wait_told(&panel, &["app:mail Secondary(0, 0)"]);
    panel.wheel(x, y);
    wait_told(&panel, &["app:mail Scroll(1)"]);
    assert!(panel.popup_report().is_empty());

    // It says no to a click now, so its menu is all that it has. Said once more, it is not asked.
    panel.click(x, y);
    wait_told(&panel, &["app:mail Activate(0, 0)"]);
    let no = || SystemUpdate::Item(ItemUpdate::Activated("app:mail".into(), false));
    tell(&panel, no());
    wait_told(&panel, &["app:mail OpenMenu"]);
    wait_there(&panel, "tray_first");
    panel.click(x, y);
    panel.wait_until(|_| panel.popup_report().is_empty(), "it closes");
    tell(&panel, no());
    std::thread::sleep(Duration::from_millis(300));
    assert!(told(&panel).is_empty() && panel.popup_report().is_empty());

    // This one says that it is all menu.
    tell(&panel, is(true));
    std::thread::sleep(Duration::from_millis(300));
    panel.click(x, y);
    wait_told(&panel, &["app:mail OpenMenu"]);
    let entry = |id, label: &str, kind| Entry {
        id,
        label: label.into(),
        is_enabled: true,
        kind,
    };
    let below = vec![entry(3, "Below", EntryKind::Plain)];
    let menu = vec![
        entry(1, "Open", EntryKind::Plain),
        entry(2, "More", EntryKind::Menu(below)),
    ];
    let menu = ItemUpdate::Menu("app:mail".into(), menu);
    tell(&panel, SystemUpdate::Item(menu));
    wait_there(&panel, "tray_entry_2");
    let (x, y) = panel.popup_point("tray_entry_2");
    panel.click(x, y);
    wait_there(&panel, "tray_entry_3");
    wait_told(&panel, &["app:mail Unfold(2)"]);
    let (x, y) = panel.popup_point("tray_entry_3");
    panel.click(x, y);
    wait_told(&panel, &["app:mail Press(3)"]);
    panel.wait_until(|_| panel.popup_report().is_empty(), "it closes");
    tell(
        &panel,
        SystemUpdate::Item(ItemUpdate::Went("app:mail".into())),
    );
}

/// For pictures to look at, with `ICEDTEA_SHOTS`.
#[test]
fn the_pop_ups_in_pictures() {
    let shot = |panel: &mut Panel, name: String| {
        if let Some(dir) = std::env::var_os("ICEDTEA_SHOTS") {
            let file = std::path::Path::new(&dir).join(format!("{name}.ppm"));
            support::write_ppm(&panel.capture_settled(), &file);
        }
    };
    for (theme, mode) in [(Theme::Dark, "dark"), (Theme::Light, "light")] {
        for name in ["network", "sound", "battery", "bluetooth"] {
            let mut panel = Panel::spawn_at("bottom", theme, 1.0);
            let below = panel.output().1 as i32 - panel.allocation("bar").3;
            seed(&panel);
            if name == "bluetooth" {
                let (x, y) = panel.point("tray_more");
                panel.click(x, y + below);
                wait_there(&panel, "tray_icon_bluetooth");
                let (x, y) = settled(&panel, "tray_icon_bluetooth");
                panel.click(x, y + below);
                wait_there(&panel, "tray_row_2");
                let (x, y) = settled(&panel, "tray_row_1");
                panel.click_button(x, y + below, BTN_RIGHT);
                wait_there(&panel, "tray_more_of_row");
                shot(&mut panel, format!("remove-{mode}"));
                let (x, y) = settled(&panel, "tray_row_0");
                panel.click_button(x, y + below, BTN_RIGHT);
                std::thread::sleep(Duration::from_millis(300));
                let (x, y) = settled(&panel, "tray_more_of_row");
                panel.click(x, y + below);
                wait_there(&panel, "tray_sure");
                shot(&mut panel, format!("remove-sure-{mode}"));
                tell(
                    &panel,
                    SystemUpdate::Question(PairingRequest {
                        id: 1,
                        address: "C".into(),
                        name: "Phone".into(),
                        kind: PairingKind::Compare,
                        code: "482913".into(),
                    }),
                );
                wait_there(&panel, "tray_question");
            } else {
                open(&mut panel, name, below);
            }
            if name == "network" {
                let (x, y) = settled(&panel, "tray_row_1");
                panel.click_button(x, y + below, BTN_LEFT);
                wait_there(&panel, "tray_passphrase");
            }
            shot(&mut panel, format!("{name}-{mode}"));
            if name == "network" {
                let (x, y) = settled(&panel, "tray_row_0");
                panel.click_button(x, y + below, BTN_RIGHT);
                wait_there(&panel, "tray_more_of_row");
                shot(&mut panel, format!("forget-{mode}"));
                let (x, y) = settled(&panel, "tray_more_of_row");
                panel.click(x, y + below);
                wait_there(&panel, "tray_sure");
                shot(&mut panel, format!("forget-sure-{mode}"));
                std::thread::sleep(Duration::from_millis(300));
                let (x, y) = settled(&panel, "tray_row_4");
                panel.click_button(x, y + below, BTN_LEFT);
                wait_there(&panel, "tray_ssid");
                shot(&mut panel, format!("hidden-{mode}"));
            }
        }
    }
}
