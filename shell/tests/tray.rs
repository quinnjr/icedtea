//! The notification area, end to end: the real panel under the harness compositor, with a pointer
//! and a keyboard.

mod support;

use std::sync::Arc;
use std::time::Duration;

use icedtea_contract::system::{
    AudioDevice, AudioState, BluetoothState, Charge, Connection, ConnectionKind, Link,
    NetworkState, PowerState, Reach, WifiNetwork,
};
use icedtea_harness::{TestClient, VirtualKeyboardClient};
use icedtea_shell::panel::Msg;
use icedtea_shell::tray::SystemUpdate;
use icedtea_ui::gallery::Theme;
use icedtea_ui::window::pointer::{BTN_LEFT, BTN_RIGHT};
use support::{Panel, settled, settled_past};

const KEY_ESC: u32 = 1;
const KEY_CTRL: u32 = 29;
const KEY_KP2: u32 = 80;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;

/// Have a laptop with Wi-Fi, sound, a battery and Bluetooth.
fn seed(panel: &Panel) {
    let link = Link::On;
    let news = [
        SystemUpdate::Audio(AudioState {
            available: true,
            outputs: vec![AudioDevice {
                name: "out".into(),
                volume: 45,
                is_default: true,
                ..AudioDevice::default()
            }],
            ..AudioState::default()
        }),
        SystemUpdate::Network(NetworkState {
            available: true,
            enabled: true,
            reach: Reach::Online,
            primary: "1".into(),
            has_wifi: true,
            wifi_enabled: true,
            networks: vec![WifiNetwork {
                name: "Home".into(),
                strength: 82,
                uuid: "1".into(),
                link,
                ..WifiNetwork::default()
            }],
            connections: vec![Connection {
                uuid: "1".into(),
                name: "Home".into(),
                kind: ConnectionKind::Wifi,
                link,
            }],
            ..NetworkState::default()
        }),
        SystemUpdate::Power(PowerState {
            available: true,
            on_battery: true,
            has_battery: true,
            percentage: 82,
            charge: Charge::Discharging,
            ..PowerState::default()
        }),
        SystemUpdate::Bluetooth(bluetooth(true)),
    ];
    let before = settled(panel.commits());
    for news in news {
        panel.send(Msg::System(Arc::new(news)));
    }
    panel.wait_for("alloc tray_icon_battery ");
    let _ = settled_past(panel.commits(), before);
}

fn bluetooth(has_adapter: bool) -> BluetoothState {
    BluetoothState {
        available: true,
        has_adapter,
        powered: true,
        ..BluetoothState::default()
    }
}

/// Where this is in the popup, once that is on screen: it is laid out before.
fn in_popup(panel: &Panel, id: &str) -> (i32, i32) {
    let _ = panel.popup_point(id);
    let _ = settled(panel.commits());
    panel.popup_point(id)
}

/// The icons in the bar, from the left.
fn in_bar(panel: &Panel) -> Vec<String> {
    let report = panel.report();
    let last = report.iter().rposition(|line| line.starts_with("frame "));
    let mut icons: Vec<(i32, String)> = report[last.unwrap_or(0)..]
        .iter()
        .filter_map(|line| {
            let (name, place) = line.strip_prefix("alloc tray_icon_")?.split_once(' ')?;
            let x: f32 = place.split_whitespace().next()?.parse().ok()?;
            Some((x as i32, name.to_string()))
        })
        .collect();
    icons.sort();
    icons.into_iter().map(|(_, name)| name).collect()
}

/// Those in the popup of the arrow.
fn behind(panel: &Panel) -> Vec<String> {
    let mut icons: Vec<(i32, i32, String)> = panel
        .popup_report()
        .iter()
        .filter_map(|line| {
            let (name, place) = line.strip_prefix("popup tray_icon_")?.split_once(' ')?;
            let mut place = place
                .split_whitespace()
                .filter_map(|it| it.parse::<f32>().ok());
            let (x, y) = (place.next()?, place.next()?);
            Some((y as i32, x as i32, name.to_string()))
        })
        .collect();
    icons.sort();
    icons.into_iter().map(|(_, _, name)| name).collect()
}

fn wait_for_bar(panel: &Panel, expected: &[&str]) {
    panel.wait_until(
        |_| in_bar(panel) == expected,
        &format!("{expected:?} in the bar"),
    );
}

fn wait_for_behind(panel: &Panel, expected: &[&str]) {
    let what = format!("{expected:?} behind the arrow");
    panel.wait_until(|_| behind(panel) == expected, &what);
}

fn is_open(panel: &Panel) -> bool {
    !panel.popup_report().is_empty()
}

fn drag(panel: &mut Panel, from: (i32, i32), to: (i32, i32)) {
    panel.hover(from.0, from.1);
    panel.button(BTN_LEFT, true);
    for part in 1..=8 {
        let on = |from: i32, to: i32| from + (to - from) * part / 8;
        panel.hover(on(from.0, to.0), on(from.1, to.1));
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn drag_quickly(panel: &mut Panel, from: (i32, i32), to: (i32, i32)) {
    panel.hover(from.0, from.1);
    panel.button(BTN_LEFT, true);
    panel.hover((from.0 + to.0) / 2, (from.1 + to.1) / 2);
    panel.hover(to.0, to.1);
    panel.release_at_once(BTN_LEFT);
}

fn shot(panel: &mut Panel, name: &str) {
    let Some(dir) = std::env::var_os("ICEDTEA_SHOTS") else {
        return;
    };
    let file = std::path::Path::new(&dir).join(format!("{name}.ppm"));
    support::write_ppm(&panel.capture_settled(), &file);
}

/// From the popup of the arrow into the bar and back, with the popup open all the while, at each
/// scale: before an icon, after it, on the arrow.
// Mutation checks: close the popup with the press; have the release be for the surface that was
// pressed.
#[test]
fn an_icon_is_dragged_between_the_bar_and_the_arrow() {
    for scale in [1.0, 1.25, 1.5] {
        let mut panel = Panel::spawn_at("bottom", Theme::Dark, scale);
        // `point` is on the bar, which is not at the top here.
        let below = panel.output().1 as i32 - panel.allocation("bar").3;
        let on_bar = |panel: &Panel, id: &str| {
            let (x, y) = panel.point(id);
            (x, y + below)
        };
        seed(&panel);
        wait_for_bar(&panel, &["network", "sound", "battery"]);
        let (x, y) = on_bar(&panel, "tray_more");
        panel.click(x, y);
        wait_for_behind(&panel, &["bluetooth"]);

        let from = panel.popup_point("tray_icon_bluetooth");
        // The popup is above the bar, and tells of its place from there.
        let from = (from.0, from.1 + below);
        let to = on_bar(&panel, "tray_icon_sound");
        drag(&mut panel, from, (to.0 - 8, to.1));
        shot(&mut panel, &format!("drag-{scale}"));
        panel.button(BTN_LEFT, false);
        wait_for_bar(&panel, &["network", "bluetooth", "sound", "battery"]);
        panel.wait_until(|_| !is_open(&panel), "nothing is behind the arrow");

        // Now there is no arrow, but for a drag.
        let from = on_bar(&panel, "tray_icon_sound");
        drag(&mut panel, from, (from.0 - 20, from.1));
        let (x, y) = on_bar(&panel, "tray_more");
        panel.hover(x, y);
        panel.button(BTN_LEFT, false);
        wait_for_bar(&panel, &["network", "bluetooth", "battery"]);

        // Into the popup, while it is open.
        let (x, y) = on_bar(&panel, "tray_more");
        panel.click(x, y);
        wait_for_behind(&panel, &["sound"]);
        let from = on_bar(&panel, "tray_icon_battery");
        let to = panel.popup_point("tray_icon_sound");
        drag(&mut panel, from, (to.0 + 10, to.1 + below));
        panel.button(BTN_LEFT, false);
        wait_for_behind(&panel, &["sound", "battery"]);
        wait_for_bar(&panel, &["network", "bluetooth"]);

        // Dropped on nothing it stays, and the popup is as it was.
        let from = on_bar(&panel, "tray_icon_network");
        drag(&mut panel, from, (from.0 - 200, from.1));
        panel.button(BTN_LEFT, false);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(in_bar(&panel), ["network", "bluetooth"]);
        assert!(is_open(&panel), "{scale}");
    }
}

/// A drag that is over before the panel knows of it is one like any other.
// Mutation check: route the release along with the motion that began the drag.
#[test]
fn an_icon_is_dragged_quickly() {
    let mut panel = Panel::spawn(Theme::Dark);
    seed(&panel);
    let (x, y) = panel.point("tray_icon_sound");
    panel.click_button(x, y, BTN_RIGHT);
    let (x, y) = in_popup(&panel, "tray_put_behind");
    panel.click(x, y);
    wait_for_bar(&panel, &["network", "battery"]);
    let (x, y) = panel.point("tray_more");
    panel.click(x, y);
    for _ in 0..6 {
        wait_for_behind(&panel, &["bluetooth", "sound"]);
        let from = in_popup(&panel, "tray_icon_bluetooth");
        let to = panel.point("tray_icon_battery");
        drag_quickly(&mut panel, from, (to.0 - 8, to.1));
        wait_for_bar(&panel, &["network", "bluetooth", "battery"]);
        wait_for_behind(&panel, &["sound"]);
        let to = in_popup(&panel, "tray_icon_sound");
        let from = panel.point("tray_icon_bluetooth");
        drag_quickly(&mut panel, from, (to.0 - 10, to.1));
        wait_for_bar(&panel, &["network", "battery"]);
    }
}

/// The right button moves an icon too, and what is behind the arrow is chosen first.
#[test]
fn the_right_button_moves_an_icon() {
    let mut panel = Panel::spawn(Theme::Light);
    seed(&panel);
    let (x, y) = panel.point("tray_icon_sound");
    panel.click_button(x, y, BTN_RIGHT);
    let (x, y) = in_popup(&panel, "tray_put_behind");
    panel.click(x, y);
    wait_for_bar(&panel, &["network", "battery"]);
    panel.wait_until(|_| !is_open(&panel), "the menu closes");

    let (x, y) = panel.point("tray_more");
    panel.click(x, y);
    wait_for_behind(&panel, &["bluetooth", "sound"]);
    let (x, y) = in_popup(&panel, "tray_icon_bluetooth");
    panel.click_button(x, y, BTN_RIGHT);
    let (x, y) = in_popup(&panel, "tray_keep");
    panel.click(x, y);
    wait_for_bar(&panel, &["network", "battery", "bluetooth"]);
    wait_for_behind(&panel, &["sound"]);
}

/// The keyboard goes from icon to icon behind the arrow, and moves them; Escape gives it back.
#[test]
fn the_keyboard_moves_an_icon_behind_the_arrow() {
    let mut panel = Panel::spawn(Theme::Dark);
    let mut keyboard = VirtualKeyboardClient::spawn(&panel.compositor.socket);
    let mut editor = TestClient::map_toplevel(&panel.compositor.socket, "editor", "editor");
    assert!(editor.wait_until(TestClient::toplevel_has_keyboard));
    seed(&panel);
    let (x, y) = panel.point("tray_icon_sound");
    panel.click_button(x, y, BTN_RIGHT);
    let (x, y) = in_popup(&panel, "tray_put_behind");
    panel.click(x, y);
    wait_for_bar(&panel, &["network", "battery"]);
    let (x, y) = panel.point("tray_more");
    panel.click(x, y);
    wait_for_behind(&panel, &["bluetooth", "sound"]);
    assert!(editor.wait_until(|it| !it.toplevel_has_keyboard()));
    std::thread::sleep(Duration::from_millis(300));

    keyboard.key_press(KEY_RIGHT);
    keyboard.key_down(KEY_CTRL);
    keyboard.key_press(KEY_LEFT);
    keyboard.key_up(KEY_CTRL);
    wait_for_behind(&panel, &["sound", "bluetooth"]);
    // Across to the bar, by the keypad without Num Lock.
    keyboard.key_down(KEY_CTRL);
    keyboard.key_press(KEY_KP2);
    keyboard.key_up(KEY_CTRL);
    wait_for_bar(&panel, &["network", "battery", "sound"]);
    wait_for_behind(&panel, &["bluetooth"]);
    keyboard.key_press(KEY_ESC);
    panel.wait_until(|_| !is_open(&panel), "it closes");
    assert!(editor.wait_until(TestClient::toplevel_has_keyboard));
}

/// Without a device there is no icon, and with it there is one where it was. The popup goes with
/// the last of what is in it.
#[test]
fn an_icon_goes_with_its_device() {
    let mut panel = Panel::spawn(Theme::Dark);
    seed(&panel);
    let (x, y) = panel.point("tray_more");
    panel.click(x, y);
    wait_for_behind(&panel, &["bluetooth"]);
    let news = |has_adapter| Msg::System(Arc::new(SystemUpdate::Bluetooth(bluetooth(has_adapter))));
    panel.send(news(false));
    panel.wait_until(|_| !is_open(&panel), "the popup goes");
    let has_arrow = |panel: &Panel| {
        let report = panel.report();
        let last = report.iter().rposition(|line| line.starts_with("frame "));
        let mut frame = report[last.unwrap_or(0)..].iter();
        frame.any(|line| line.starts_with("alloc tray_more "))
    };
    panel.wait_until(|_| !has_arrow(&panel), "so does the arrow");
    panel.send(news(true));
    panel.wait_until(|_| has_arrow(&panel), "it is back");
    panel.send(Msg::System(Arc::new(SystemUpdate::Gone)));
    wait_for_bar(&panel, &[]);
}

/// For pictures to look at, with `ICEDTEA_SHOTS`: the bar, the popup of the arrow and the menu.
#[test]
fn the_notification_area_in_pictures() {
    for (theme, mode) in [(Theme::Dark, "dark"), (Theme::Light, "light")] {
        let mut panel = Panel::spawn_at("bottom", theme, 1.0);
        let below = panel.output().1 as i32 - panel.allocation("bar").3;
        seed(&panel);
        shot(&mut panel, &format!("bar-{mode}"));
        let (x, y) = panel.point("tray_more");
        panel.click(x, y + below);
        wait_for_behind(&panel, &["bluetooth"]);
        shot(&mut panel, &format!("more-{mode}"));
        let (x, y) = in_popup(&panel, "tray_icon_bluetooth");
        panel.click_button(x, y + below, BTN_RIGHT);
        panel.wait_for("popup tray_keep ");
        shot(&mut panel, &format!("keep-{mode}"));
        let (x, y) = panel.point("tray_icon_sound");
        panel.click_button(x, y + below, BTN_RIGHT);
        panel.wait_for("popup tray_put_behind ");
        shot(&mut panel, &format!("menu-{mode}"));
    }
}
