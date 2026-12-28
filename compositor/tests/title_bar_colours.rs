//! What tells the active window from the others: the buttons of its title bar.

#[allow(dead_code)]
#[path = "support/desk.rs"]
mod desk;

use std::sync::{Arc, Mutex};

use desk::*;
use icedtea_compositor::dbus::DbCommand;
use icedtea_compositor::decoration::button_rects;
use icedtea_compositor::pixels::at_scale;
use icedtea_contract::{Event, Rectangle};
use icedtea_harness::{
    CapturedFrame, Compositor, OutputChange, OutputManagerClient, PopupAnchor, PopupGravity,
    PopupSpec, ScreencopyClient, TestClient, VirtualPointerClient,
};
use icedtea_registry::{Registry, Store, Value};
use icedtea_registry_schema::{Palette, appearance};

const MINIMIZE: usize = 0;
const CLOSE: usize = 2;

/// All that there is in `at`, row by row.
fn picture(frame: &CapturedFrame, at: Rectangle) -> Vec<[u8; 3]> {
    let rows = at.y..at.y + at.height;
    let all = rows.flat_map(|y| (at.x..at.x + at.width).map(move |x| (x, y)));
    all.map(|(x, y)| frame.rgb(x as usize, y as usize))
        .collect()
}

/// Whether they are the same but for the rounding of what is blended.
fn is_same(one: [u8; 3], other: [u8; 3]) -> bool {
    one.iter().zip(other).all(|(a, b)| a.abs_diff(b) <= 2)
}

/// `hex`, as bright as this.
fn channels(hex: &str, factor: f32) -> [u8; 3] {
    let channel = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).expect("a colour");
    [1, 3, 5].map(|at| (f32::from(channel(at)) * factor).min(255.0).round() as u8)
}

struct Bars {
    desk: Desk,
    screen: ScreencopyClient,
    registry: Registry,
    scale: f64,
}

impl Bars {
    fn new() -> Self {
        let store = Store::in_memory(icedtea_registry_schema::schema()).expect("a store");
        let registry = Registry::direct(Arc::new(Mutex::new(store)));
        let ours = registry.clone();
        let comp = Compositor::spawn_with(move |state| {
            let (tx, rx) = crossbeam_channel::unbounded();
            state.set_config_reload_sender(tx);
            state.set_config_reload_receiver(rx);
            state.registry = Some(ours);
        });
        Bars {
            screen: ScreencopyClient::spawn(&comp.socket),
            desk: Desk {
                pointer: VirtualPointerClient::spawn(&comp.socket),
                size: comp.output_size(),
                comp,
            },
            registry,
            scale: 1.0,
        }
    }

    /// The same desktop on an output that shows it with more pixels.
    fn at(scale: f64) -> Self {
        let mut bars = Bars::new();
        let (width, height) = bars.desk.size;
        let [width, height] = [width, height].map(|side| at_scale(side, scale));
        let socket = &bars.desk.comp.socket;
        let name = OutputManagerClient::outputs(socket)[0].name.clone();
        let change = OutputChange::ResizeScaled(width, height, scale);
        OutputManagerClient::apply(socket, &name, change);
        bars.desk.comp.settle();
        assert_eq!(bars.desk.comp.output_size(), bars.desk.size);
        bars.scale = scale;
        bars
    }

    /// Have these settings be the ones that count.
    fn set(&mut self, settings: &[(&str, &str)]) -> Palette {
        for (path, value) in settings {
            let value = Value::Str((*value).to_string());
            self.registry.set(path, &value).expect("set");
        }
        self.desk.comp.send(DbCommand::ReloadConfig);
        let is_done = |event: &Event| matches!(event, Event::ConfigReloaded(_));
        self.desk.comp.wait_event(is_done);
        self.desk.comp.settle();
        let config = icedtea_registry_schema::Config::load(&self.registry).expect("load");
        config.appearance.with_palette_shown().palette
    }

    /// The colour of a button of the window, and the whole of it with its symbol.
    fn button(&mut self, app_id: &str, index: usize) -> ([u8; 3], Vec<[u8; 3]>) {
        let at = button_rects(self.desk.frame(app_id))[index];
        let at = Rectangle {
            x: at_scale(at.x, self.scale),
            y: at_scale(at.y, self.scale),
            width: at_scale(at.width, self.scale),
            height: at_scale(at.height, self.scale),
        };
        let frame = self.screen.capture();
        let corner = frame.rgb(at.x as usize + 2, at.y as usize + 2);
        (corner, picture(&frame, at))
    }

    /// Whether the close button looks like the one that minimizes, but for the symbol.
    fn is_plain(&mut self, app_id: &str) -> bool {
        let (close, whole) = self.button(app_id, CLOSE);
        let (other, minimize) = self.button(app_id, MINIMIZE);
        // The brightest and the darkest of the symbol is what tells its colour.
        let ends = |all: &[[u8; 3]]| {
            let sum = |c: &&[u8; 3]| c.iter().map(|c| u32::from(*c)).sum::<u32>();
            let least = all.iter().min_by_key(sum).copied();
            [least, all.iter().max_by_key(sum).copied()].map(Option::unwrap_or_default)
        };
        let is_symbol_same = ends(&whole)
            .into_iter()
            .zip(ends(&minimize))
            .all(|(one, other)| is_close(one, other));
        is_same(close, other) && is_symbol_same
    }

    fn close_is(&mut self, app_id: &str, accent: &str, factor: f32) {
        let (colour, _) = self.button(app_id, CLOSE);
        let wanted = channels(accent, factor);
        assert!(is_same(colour, wanted), "{app_id}: {colour:?}, {wanted:?}");
    }

    fn focus(&mut self, app_id: &str) {
        let id = self.desk.id(app_id);
        self.desk.send(DbCommand::Focus(id));
        assert!(self.desk.window(app_id).focused);
    }

    /// For someone to look at, if they ask for it.
    fn keep(&mut self, name: &str) {
        let Some(dir) = std::env::var_os("ICEDTEA_PICTURES") else {
            return;
        };
        let frame = self.screen.capture();
        let mut out = format!("P6 {} {} 255\n", frame.width, frame.height).into_bytes();
        for y in 0..frame.height as usize {
            for x in 0..frame.width as usize {
                out.extend(frame.rgb(x, y));
            }
        }
        let path = std::path::Path::new(&dir).join(format!("{name}.ppm"));
        std::fs::write(path, out).expect("write the picture");
    }
}

/// The strokes of two symbols are not as wide, and so not as strong.
fn is_close(one: [u8; 3], other: [u8; 3]) -> bool {
    one.iter().zip(other).all(|(a, b)| a.abs_diff(b) <= 40)
}

/// The close button has the accent in the window with the focus only, or under the pointer, in
/// either mode and with colours of the user's. The focus comes and goes while the pointer rests
/// on it, and with neither it is like the other two.
// Mutation checks: the accent without the focus; none under the pointer; none with the focus; have
// it with the pointer on any button.
#[test]
fn only_the_active_window_has_an_accent() {
    only_the_active_one_at(1.0);
}

/// So it is where a title bar has more pixels than the desktop.
// Mutation check: leave out the size that the symbols are shown at.
#[test]
fn only_the_active_window_has_an_accent_at_other_scales() {
    for scale in [1.25, 1.75] {
        only_the_active_one_at(scale);
    }
}

fn only_the_active_one_at(scale: f64) {
    let mut bars = Bars::at(scale);
    let [_one, _two] = ["one", "two"].map(|app_id| bars.desk.map(app_id));
    bars.desk.place("two", (500, 300));
    bars.desk.place("one", (60, 60));
    let away = (5, bars.desk.size.1 - 5);
    let palettes: [(&str, &[(&str, &str)]); 4] = [
        ("dark", &[(appearance::COLOR_SCHEME, "dark")]),
        ("light", &[(appearance::COLOR_SCHEME, "light")]),
        (
            "light-own",
            &[("/org/icedtea/appearance/palette/accent", "#c02040")],
        ),
        ("dark-own", &[(appearance::COLOR_SCHEME, "dark")]),
    ];
    for (name, settings) in palettes {
        let accent = bars.set(settings).accent;
        bars.desk.go(away);
        for (active, other) in [("one", "two"), ("two", "one")] {
            bars.focus(active);
            bars.close_is(active, &accent, 1.0);
            assert!(!bars.is_plain(active), "{name}: control");
            assert!(bars.is_plain(other), "{name}: {other} has no focus");
        }
        bars.keep(&format!("title-bars-{name}"));

        // `one` is without the focus, which it gets and loses under the pointer.
        let at = button_rects(bars.desk.frame("one"))[CLOSE];
        let on_it = (at.x + 10, at.y + 10);
        bars.desk.go(on_it);
        bars.close_is("one", &accent, 1.35);
        bars.keep(&format!("title-bars-{name}-hovered"));
        bars.focus("one");
        bars.close_is("one", &accent, 1.35);
        assert!(bars.is_plain("two"));
        bars.focus("two");
        bars.close_is("one", &accent, 1.35);
        bars.desk.go(away);
        assert!(bars.is_plain("one"), "{name}: the pointer has left it");
        let next_to_it = (at.x - 10, at.y + 10);
        bars.desk.go(next_to_it);
        let maximize = 1;
        let [close, minimize] = [CLOSE, MINIMIZE].map(|index| bars.button("one", index).0);
        assert!(is_same(close, minimize), "{name}: the pointer is beside it");
        assert!(!is_same(bars.button("one", maximize).0, minimize));
        bars.desk.go(on_it);
        bars.focus("one");
        bars.desk.go(away);
        bars.close_is("one", &accent, 1.0);
        bars.focus("two");
        assert!(bars.is_plain("one"), "{name}: the focus has left it");
    }
}

/// The focus is taken from the window while its close button is held.
// Mutation check: no accent without the focus, whatever the button is in.
#[test]
fn a_pressed_button_stays_what_it_is_without_the_focus() {
    let mut bars = Bars::new();
    let [_one, _two] = ["one", "two"].map(|app_id| bars.desk.map(app_id));
    bars.desk.place("two", (500, 300));
    bars.desk.place("one", (60, 60));
    let at = button_rects(bars.desk.frame("one"))[CLOSE];
    bars.desk.go((at.x + 10, at.y + 10));
    bars.desk.button(LEFT, true);
    let held = bars.button("one", CLOSE).0;
    bars.focus("two");
    assert_eq!(bars.button("one", CLOSE).0, held);
    assert!(!bars.is_plain("one"));
}

/// The pointer rests where a close button is, while the window goes from below it, is covered, or
/// comes there: the button has the accent only as long as it is under the pointer.
// Mutation checks: look only when the pointer moves; only while a button is hovered; only while
// none is.
#[test]
fn a_resting_pointer_is_on_what_is_below_it_now() {
    let mut bars = Bars::new();
    let accent = bars.set(&[]).accent;
    let [_below, _two, mut one] = ["below", "two", "one"].map(|app_id| bars.desk.map(app_id));
    for app_id in ["below", "one"] {
        bars.focus(app_id);
        bars.desk.place(app_id, (60, 60));
    }
    let at = button_rects(bars.desk.frame("one"))[CLOSE];
    // It covers the half of the button where the pointer is.
    let half = at.width / 2;
    bars.focus("two");
    bars.desk.place("two", (at.x + half, 30));
    let is_marked = |bars: &mut Bars, app_id: &str| {
        let [close, other] = [CLOSE, MINIMIZE].map(|index| bars.button(app_id, index).0);
        !is_same(close, other)
    };

    bars.focus("one");
    bars.desk.go((at.x + half + 10, at.y + 14));
    bars.close_is("one", &accent, 1.35);
    bars.focus("two");
    assert!(!is_marked(&mut bars, "one"), "it is covered there");
    bars.focus("one");
    bars.close_is("one", &accent, 1.35);

    // As by a shortcut.
    let id = bars.desk.id("one");
    bars.desk.send(DbCommand::Maximize(id, true));
    one.pump();
    bars.focus("two");
    assert!(!is_marked(&mut bars, "one"), "it has gone from there");
    bars.desk.send(DbCommand::Maximize(id, false));
    one.pump();
    bars.focus("one");
    bars.close_is("one", &accent, 1.35);

    bars.focus("below");
    bars.focus("one");
    bars.desk.send(DbCommand::Minimize(id, true));
    bars.close_is("below", &accent, 1.35);
}

/// A panel or a menu covers the half of a close button where the pointer is. The other half has
/// no accent then, whether the pointer moves on it or not, and has it again once that is gone.
// Mutation checks: go by the windows alone at the end of a turn; do not look again when a layer
// surface goes, or a popup.
#[test]
fn a_button_below_something_else_has_no_accent() {
    let mut bars = Bars::new();
    let [_two, mut one] = ["two", "one"].map(|app_id| bars.desk.map(app_id));
    bars.desk.place("one", (60, 60));
    bars.focus("two");
    bars.desk.place("two", (500, 300));
    let [minimize, _, close] = button_rects(bars.desk.frame("one"));
    let (upper, lower) = (close.y + 4, close.y + close.height - 4);
    let is_marked = |bars: &mut Bars, y: i32| {
        let frame = bars.screen.capture();
        let [close, other] = [close, minimize].map(|at| frame.rgb(at.x as usize + 2, y as usize));
        !is_same(close, other)
    };
    let x = close.x + close.width / 2;
    let hover = |bars: &mut Bars, y: i32, sees: i32| {
        bars.desk.go((x, y));
        assert!(is_marked(bars, sees), "control");
    };

    hover(&mut bars, upper, lower);
    let half = close.y + close.height / 2;
    let mut panel = TestClient::map_layer_cover(&bars.desk.comp.socket, half as u32);
    bars.desk.settle();
    assert!(!is_marked(&mut bars, lower), "a panel has come");
    bars.desk.go((x + 1, upper));
    assert!(!is_marked(&mut bars, lower), "on a panel");
    panel.unmap();
    panel.pump();
    bars.desk.settle();
    assert!(is_marked(&mut bars, lower), "the panel has gone");

    hover(&mut bars, lower, upper);
    let width = bars.desk.frame("one").width;
    let menu = PopupSpec::new(close.width, close.height / 2)
        .anchor_rect(width - close.width, 0, 1, 1)
        .anchor(PopupAnchor::TopLeft)
        .gravity(PopupGravity::TopRight);
    one.open_popup(menu);
    bars.desk.settle();
    assert!(!is_marked(&mut bars, upper), "a menu has come");
    bars.desk.go((x, lower));
    assert!(!is_marked(&mut bars, upper), "on a menu");
    one.unmap_popup();
    one.pump();
    bars.desk.settle();
    assert!(is_marked(&mut bars, upper), "the menu has gone");
}
