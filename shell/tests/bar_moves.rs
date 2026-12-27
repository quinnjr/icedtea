//! What is open at the bar as that goes to another output, and back. The harness reads how many
//! outputs there are once for all tests of a process.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use icedtea_contract::WorkspaceInfo;
use icedtea_harness::{
    OutputChange, OutputManagerClient, TestClient, VirtualKeyboardClient, VirtualPointerClient,
};
use icedtea_shell::clipboard::ClipUpdate;
use icedtea_shell::panel::Msg;
use icedtea_shell::taskbar::CompositorUpdate;
use icedtea_ui::gallery::Theme;
use support::{Panel, clip_entry, settled, snapshot, win};

const LEFT: u32 = 0x110;
const WIDTH: i32 = 1280;

/// The names and the left edges of the outputs that are on, from left to right.
fn outputs(panel: &Panel) -> Vec<(String, i32)> {
    let all = OutputManagerClient::outputs(&panel.compositor.socket);
    let on = all.into_iter().filter(|output| output.enabled);
    let mut on: Vec<_> = on.map(|it| (it.name, it.position.0)).collect();
    on.sort_by_key(|(_, x)| *x);
    on
}

/// Click a point of the output of that name.
fn click(panel: &Panel, pointer: &mut VirtualPointerClient, name: &str, (x, y): (i32, i32)) {
    let on = outputs(panel);
    let output = on.iter().find(|output| output.0 == name).expect("it is on");
    let x = output.1 - on[0].1 + x;
    let width = WIDTH * i32::try_from(on.len()).expect("few");
    pointer.motion_absolute(f64::from(x), f64::from(y), width as u32, 720);
    pointer.frame();
    pointer.pump();
    std::thread::sleep(Duration::from_millis(600));
    for is_pressed in [true, false] {
        pointer.button(LEFT, is_pressed);
        pointer.frame();
        pointer.pump();
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// Click a button of the bar, if that is on the output of that name. Returns whether it is.
fn opens(panel: &Panel, pointer: &mut VirtualPointerClient, name: &str, id: &str) -> bool {
    click(panel, pointer, name, panel.point(id));
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        if !panel.popup_report().is_empty() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// The output of the bar goes off, and comes back. Each time the bar goes to another one, though
/// it is as large there. What is open closes, and the window has the keyboard. It opens again
/// where the bar is.
// Mutation checks: leave the popups of a layer surface that goes to another output; close them
// only as it goes, or only as it comes back.
#[test]
fn the_bars_popups_close_as_it_goes_to_another_output() {
    icedtea_harness::OUTPUTS.store(2, std::sync::atomic::Ordering::Relaxed);
    for id in ["clip", "workspaces"] {
        let panel = Panel::spawn(Theme::Dark);
        let socket = &panel.compositor.socket;
        let mut pointer = VirtualPointerClient::spawn(socket);
        let _keyboard = VirtualKeyboardClient::spawn(socket);
        let mut editor = TestClient::map_toplevel(socket, "editor", "editor");
        assert!(editor.wait_until(TestClient::toplevel_has_keyboard));
        let workspaces = (0..4).map(|id| WorkspaceInfo {
            id,
            name: String::new(),
        });
        let seed = snapshot(vec![win(1, "Window")], workspaces.collect());
        panel.send(Msg::Compositor(Arc::new(CompositorUpdate::Snapshot(seed))));
        let copied = vec![clip_entry(1, "copied")];
        panel.send(Msg::Clip(Arc::new(ClipUpdate::History(copied))));
        let _ = settled(panel.commits());

        let both = outputs(&panel);
        let mut names = both.iter().map(|(name, _)| name.as_str());
        let home = names.find(|name| opens(&panel, &mut pointer, name, id));
        let home = home.expect("the bar is on one of them");
        let other = both.iter().find(|(name, _)| name != home).expect("two");
        let mut shown = None;
        for (change, now) in [
            (OutputChange::Disable, other.0.as_str()),
            (OutputChange::Enable, home),
        ] {
            assert!(editor.wait_until(|w| !w.toplevel_has_keyboard()));
            let _ = settled(panel.commits());
            let as_before = panel.popup_report();
            assert_eq!(*shown.get_or_insert(as_before.clone()), as_before);
            OutputManagerClient::apply(socket, home, change);
            panel.wait_until(
                |lines| !lines.iter().any(|line| line.starts_with("popup ")),
                &format!("{id} closed at {change:?}"),
            );
            assert!(editor.wait_until(TestClient::toplevel_has_keyboard));
            assert!(
                opens(&panel, &mut pointer, now, id),
                "{id} opens on {now} after {change:?}"
            );
        }
        // It is there, on the screen that the bar is on.
        if id == "workspaces" {
            click(&panel, &mut pointer, home, panel.popup_point("ws_2"));
            let want = [("workspace".to_string(), 2)];
            panel.wait_for_calls(|calls| calls == want, "the tile was clicked");
        } else {
            click(&panel, &mut pointer, home, panel.popup_point("clip_clear"));
            panel.wait_for_clip_calls(|calls| !calls.is_empty(), "the button was clicked");
        }
        editor.detach();
    }
}
