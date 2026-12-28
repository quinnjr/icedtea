//! The notification stack against a real compositor (B3 Task 2): what it
//! paints, where it takes the pointer, and what a click on a card asks the
//! daemon to do.
//!
//! The stack runs exactly as the shell runs it (`notif_view::build_app`, the
//! production `spec()` and sheet), over a recording `MockNotifier` in place
//! of the session bus. Beneath it sits a full-output `Background` layer
//! surface, so a click the stack lets through has somewhere visible to land.

mod support;

use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use icedtea_contract::{Icon, Notification, NotificationAction, Pixels, Urgency};
use icedtea_harness::VirtualPointerClient;
use icedtea_harness::{CapturedFrame, Compositor, LayerPanelClient, ScreencopyClient, TestClient};
use icedtea_shell::notif_client::{MockNotifier, NotifUpdate, mk_test_notification};
use icedtea_shell::notif_view::{self, EDGE_MARGIN, MAX_SHOWN, NotifMsg, NotifView, SURFACE_SIZE};
use icedtea_shell::style;
use icedtea_ui::gallery::Theme;
use icedtea_ui::icons::helper::Helper;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::{Inbox, InboxSender};
use support::TempDir;

fn timeout() -> Duration {
    let secs = std::env::var("ICEDTEA_HARNESS_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    Duration::from_secs(secs)
}

const POLL: Duration = Duration::from_millis(50);

/// The backdrop's colour: the harness fills every shm buffer with `0x80`.
const BACKDROP: (u8, u8, u8) = (0x80, 0x80, 0x80);

/// A box as the report gives it: `(x, y, w, h)`, rounded.
type Px = (i32, i32, i32, i32);

/// The card boxes a frame hook run covered (`None`: no stack laid out).
type Covered = Arc<Mutex<Option<Vec<Px>>>>;

/// One compositor, a backdrop beneath, and the stack on its own thread.
struct Stack {
    mock: Arc<MockNotifier>,
    /// The real bridge, as `main` wires it: cards reach the stack resolved
    /// on the test's thread, as on the forward one, and their icons from
    /// helpers.
    forwarder: notif_view::Forwarder,
    pointer: VirtualPointerClient,
    screencopy: ScreencopyClient,
    backdrop: LayerPanelClient,
    report: std::path::PathBuf,
    /// The card boxes the frame hook last ran on (surface coordinates,
    /// rounded as the report's are): the input region covers those. The
    /// report is written before the hook in a frame, so a layout can be in
    /// the report before its region is sent.
    region_for: Covered,
    output: (u32, u32),
    /// The height of the bar above it.
    bar: i32,
    _bar: Option<LayerPanelClient>,
    _dir: TempDir,
    _thread: JoinHandle<()>,
    // Dropped last: the clients above hold connections to it.
    _compositor: Compositor,
}

impl Stack {
    fn spawn(theme: Theme) -> Stack {
        Self::spawn_below(theme, 0)
    }

    /// Below a bar of that height.
    fn spawn_below(theme: Theme, bar: i32) -> Stack {
        let compositor = Compositor::spawn();
        let socket = compositor.socket.clone();
        let panel = (bar > 0).then(|| TestClient::map_layer_panel(&socket, bar));
        let socket_path = compositor.socket_path();
        let (ow, oh) = compositor.output_size();
        let backdrop = TestClient::map_layer_backdrop(&socket);
        let dir = TempDir::new(&format!("notif-{}", theme.name()));
        let report = dir.path().join("report");
        let mock = Arc::new(MockNotifier::default());
        let (handshake_tx, handshake_rx) = mpsc::channel::<InboxSender<NotifMsg>>();
        let thread_mock = mock.clone();
        let thread_report = report.clone();
        let region_for = Covered::default();
        let thread_region_for = region_for.clone();
        // Nothing works off the queue: the test delivers by hand.
        let (updates, _) = mpsc::channel();
        let helper = Helper::new(env!("CARGO_BIN_EXE_icedtea-shell"));
        let bridge = notif_view::Bridge::new(Arc::new(mock.clone()), updates).with_helper(helper);
        let thread_bridge = bridge.clone();
        let thread = std::thread::spawn(move || {
            let window = match icedtea_ui::window::Window::open_at_path(
                &socket_path,
                notif_view::spec(),
                style::notif_sheet_for(theme),
                FontDatabase::new(),
            ) {
                Ok(window) => window,
                Err(err) => panic!("the stack could not open its layer surface: {err}"),
            };
            let (inbox, tx) = Inbox::<NotifMsg>::new().expect("inbox");
            let to_self = tx.clone();
            if handshake_tx.send(tx).is_err() {
                return;
            }
            // No popup timeouts: a loaded run must not lose a card to its
            // clock between showing it and clicking it (the unit tests
            // cover the timers).
            let model = NotifView::new(Rc::new(thread_mock))
                .with_timeouts(|_| None)
                .with_icons(thread_bridge.icons());
            // The stack's own frame hook, recording which layout each run
            // covered.
            let mut hook = notif_view::frame_hook(move |laid| {
                let _ = to_self.send(NotifMsg::Laid(laid));
            });
            let _ = notif_view::build_app(model, inbox, |_| ())
                .on_frame(move |w| {
                    hook(w);
                    let n = |v: f32| v.round() as i32;
                    let covered = w.allocation("notifications").map(|_| {
                        notif_view::card_boxes(w)
                            .iter()
                            .map(|(_, b)| (n(b.x), n(b.y), n(b.width), n(b.height)))
                            .collect::<Vec<Px>>()
                    });
                    if let Ok(mut slot) = thread_region_for.lock() {
                        *slot = covered;
                    }
                })
                .with_probe_report(thread_report)
                .run(window);
        });
        let tx = handshake_rx
            .recv_timeout(timeout())
            .expect("the stack never opened its window");
        bridge
            .attach(tx)
            .expect("the bridge takes the stack's inbox");
        let mut stack = Stack {
            mock,
            forwarder: notif_view::Forwarder::new(bridge),
            pointer: VirtualPointerClient::spawn(&socket),
            screencopy: ScreencopyClient::spawn(&socket),
            backdrop,
            report,
            region_for,
            output: (ow as u32, oh as u32),
            bar,
            _bar: panel,
            _dir: dir,
            _thread: thread,
            _compositor: compositor,
        };
        stack.wait_for_alloc("notifications");
        stack.warm_pointer();
        stack
    }

    /// Move the pointer over the backdrop, far from the stack, until the
    /// backdrop sees it: a virtual pointer's first motions can reach the
    /// compositor before its device joins the seat, and are then dropped,
    /// which would cost a test its first click.
    fn warm_pointer(&mut self) {
        let corner = (20.0, f64::from(self.output.1) - 20.0);
        let deadline = Instant::now() + timeout();
        while Instant::now() < deadline {
            self.pointer
                .motion_absolute(corner.0, corner.1, self.output.0, self.output.1);
            self.pointer.frame();
            self.pointer.pump();
            std::thread::sleep(POLL);
            self.backdrop.pump();
            if self.backdrop.pointer_enters() > 0 || !self.backdrop.pointer_motions().is_empty() {
                return;
            }
        }
        panic!("the backdrop never saw the virtual pointer");
    }

    /// The surface's top-left corner in output coordinates, where the
    /// compositor puts it: [`EDGE_MARGIN`] in from the top right.
    fn origin(&self) -> (i32, i32) {
        (
            self.output.0 as i32 - EDGE_MARGIN - SURFACE_SIZE.0 as i32,
            self.bar + EDGE_MARGIN,
        )
    }

    /// Show `cards` as the daemon's live set.
    fn show(&mut self, cards: Vec<Notification>) {
        self.mock.set_active(cards);
        self.forwarder.deliver(NotifUpdate::Up);
    }

    fn report(&self) -> Vec<String> {
        icedtea_ui::report::read(&self.report)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The last frame block's `alloc` boxes, in output coordinates.
    fn allocations(&self) -> Vec<(String, (i32, i32, i32, i32))> {
        let lines = self.report();
        let start = lines
            .iter()
            .rposition(|l| l.starts_with("frame "))
            .map_or(0, |i| i + 1);
        let (ox, oy) = self.origin();
        lines[start..]
            .iter()
            .filter_map(|line| {
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() != 6 || f[0] != "alloc" {
                    return None;
                }
                let n = |s: &str| s.parse::<f32>().map_or(0, |v| v.round() as i32);
                Some((
                    f[1].to_string(),
                    (ox + n(f[2]), oy + n(f[3]), n(f[4]), n(f[5])),
                ))
            })
            .collect()
    }

    fn alloc(&self, id: &str) -> Option<(i32, i32, i32, i32)> {
        self.allocations()
            .into_iter()
            .find(|(found, _)| found == id)
            .map(|(_, rect)| rect)
    }

    fn wait_for_alloc(&self, id: &str) -> (i32, i32, i32, i32) {
        self.wait(|s| s.alloc(id), &format!("an allocation for {id}"))
    }

    /// Wait until the input region covers the cards as last reported.
    fn wait_for_region(&self) {
        let (ox, oy) = self.origin();
        self.wait(
            |s| {
                s.alloc("notifications")?;
                let reported: Vec<Px> = s
                    .allocations()
                    .into_iter()
                    .filter(|(id, _)| notif_view::card_id(id).is_some())
                    .map(|(_, (x, y, w, h))| (x - ox, y - oy, w, h))
                    .collect();
                let covered = s.region_for.lock().ok()?.clone()?;
                (covered == reported).then_some(())
            },
            "the input region following the reported cards",
        );
    }

    fn wait<T>(&self, probe: impl Fn(&Stack) -> Option<T>, what: &str) -> T {
        let deadline = Instant::now() + timeout();
        while Instant::now() < deadline {
            if let Some(found) = probe(self) {
                return found;
            }
            std::thread::sleep(POLL);
        }
        panic!(
            "{what} did not appear within {:?}; the report holds {:?}",
            timeout(),
            self.report()
        );
    }

    /// Rest the pointer at `(x, y)`, with the settle
    /// `support::Panel::click_button` documents (pointer focus follows motion
    /// asynchronously).
    fn point_at(&mut self, x: i32, y: i32) {
        self.wait_for_region();
        self.pointer
            .motion_absolute(f64::from(x), f64::from(y), self.output.0, self.output.1);
        self.pointer.frame();
        self.pointer.pump();
        for _ in 0..24 {
            std::thread::sleep(Duration::from_millis(25));
            self.pointer.pump();
        }
        // Again, in place: the compositor picks the surface under the
        // pointer on motion, and it may have read the first motion before
        // the stack's latest input region (they come over different
        // connections). This one lands after it.
        self.pointer
            .motion_absolute(f64::from(x), f64::from(y), self.output.0, self.output.1);
        self.pointer.frame();
        self.pointer.pump();
        std::thread::sleep(Duration::from_millis(50));
    }

    fn button(&mut self, pressed: bool) {
        self.pointer
            .button(icedtea_ui::window::pointer::BTN_LEFT, pressed);
        self.pointer.frame();
        self.pointer.pump();
        std::thread::sleep(Duration::from_millis(25));
    }

    /// Left-click at `(x, y)`.
    fn click(&mut self, x: i32, y: i32) {
        self.point_at(x, y);
        for pressed in [true, false] {
            self.button(pressed);
        }
        self.pointer.pump();
    }

    /// How many button events the backdrop has seen.
    fn backdrop_buttons(&mut self) -> usize {
        self.backdrop.pump();
        self.backdrop.pointer_buttons().len()
    }

    /// Wait until `id`'s box shows something other than the backdrop.
    fn wait_for_paint(&mut self, id: &str) {
        let rect = self.wait_for_alloc(id);
        let deadline = Instant::now() + timeout();
        while Instant::now() < deadline {
            let frame = self.screencopy.capture();
            if support::paints_something(&frame, rect, BACKDROP) {
                return;
            }
            std::thread::sleep(POLL);
        }
        panic!("{id} at {rect:?} never painted within {:?}", timeout());
    }

    fn capture_settled(&mut self) -> CapturedFrame {
        let deadline = Instant::now() + timeout();
        let mut previous = self.screencopy.capture();
        let mut streak = 1u32;
        while Instant::now() < deadline {
            std::thread::sleep(POLL);
            let next = self.screencopy.capture();
            if next.bytes == previous.bytes {
                streak += 1;
                if streak >= 10 {
                    return next;
                }
            } else {
                streak = 1;
            }
            previous = next;
        }
        panic!("the output never settled within {:?}", timeout());
    }
}

/// The fixture card plus a "Reply" button: `default` is the body's click,
/// never a button of its own.
fn with_reply(app: &str, id: u32) -> Notification {
    let mut n = mk_test_notification(app, id);
    n.actions.push(NotificationAction {
        key: "reply".into(),
        label: "Reply".into(),
    });
    n
}

fn critical(app: &str, id: u32) -> Notification {
    let mut n = mk_test_notification(app, id);
    n.urgency = Urgency::Critical;
    n.summary = "Battery critically low".into();
    n.body = "Plug in now, or the session <b>suspends</b> in 2 minutes.".into();
    n
}

fn plain(app: &str, id: u32) -> Notification {
    let mut n = mk_test_notification(app, id);
    n.actions.clear();
    n.icon = Icon::named("dialog-information");
    n.body.clear();
    n
}

/// A card whose icon is raw `image-data`: a solid red square.
fn with_pixels(app: &str, id: u32) -> Notification {
    let mut n = mk_test_notification(app, id);
    n.icon.pixels = Pixels::new(8, 8, [0xe0, 0x20, 0x20, 0xff].repeat(64));
    n
}

/// Every card, and every part of every card, paints over the backdrop: the
/// gallery gate's rule (spec §7), applied to the stack.
fn every_card_paints_at_rest(theme: Theme) {
    let mut stack = Stack::spawn(theme);
    let file = stack.report.with_file_name("icon.svg");
    std::fs::write(
        &file,
        r##"<svg xmlns="http://www.w3.org/2000/svg"><path fill="#2040e0" d="M0 0h99v99H0z"/></svg>"##,
    )
    .expect("written");
    let mut from_a_file = plain("Updates", 3);
    from_a_file.icon = Icon::named(&file.to_string_lossy());
    stack.show(vec![
        with_reply("Mail", 1),
        critical("Power", 2),
        from_a_file,
        with_pixels("Chat", 4),
    ]);
    for id in [
        "notif_1",
        "notif_2",
        "notif_3",
        "notif_close_1",
        "notif_action_1_0",
        "notif_icon_3",
        "notif_icon_4",
    ] {
        stack.wait_for_alloc(id);
    }
    // The report is written at layout, before the frame reaches the output:
    // wait for the cards themselves to show, then for the output to settle.
    // (The icon from a file comes in a later one.)
    stack.wait_for_paint("notif_1");
    let (ix, iy, iw, ih) = stack.alloc("notif_icon_3").expect("laid out");
    let deadline = Instant::now() + timeout();
    while Instant::now() < deadline {
        let frame = stack.screencopy.capture();
        let centre = support::pixel(&frame, (ix + iw / 2) as u32, (iy + ih / 2) as u32);
        if centre.is_some_and(|centre| support::same(centre, (0x20, 0x40, 0xe0))) {
            break;
        }
        std::thread::sleep(POLL);
    }
    let frame = stack.capture_settled();
    let background =
        support::pixel(&frame, 4, stack.output.1 - 4).expect("a backdrop pixel inside the frame");
    let mut blank = Vec::new();
    for (id, rect) in stack.allocations() {
        if !support::paints_something(&frame, rect, background) {
            blank.push(format!("{id} at {rect:?}"));
        }
    }
    assert!(
        blank.is_empty(),
        "{}: these painted nothing at rest: {blank:?}",
        theme.name()
    );

    // The text reads against the card: the summary's box holds pixels far
    // from the card's own colour (the light themes once painted dark text
    // on the dark card, which "paints something" but cannot be read).
    let card_bg = (28, 28, 34);
    let (tx, ty, tw, th) = stack.alloc("notif_body_1").expect("the first card's text");
    let contrast = (ty..ty + th)
        .flat_map(|y| (tx..tx + tw).map(move |x| (x, y)))
        .filter_map(|(x, y)| support::pixel(&frame, x as u32, y as u32))
        .map(|(r, g, b)| {
            let lum = |c: (u8, u8, u8)| {
                0.2126 * f32::from(c.0) + 0.7152 * f32::from(c.1) + 0.0722 * f32::from(c.2)
            };
            lum((r, g, b)) - lum(card_bg)
        })
        .fold(0.0f32, f32::max);
    assert!(
        contrast > 120.0,
        "{}: the card's text barely stands out from the card (best {contrast:.0})",
        theme.name()
    );

    // An icon draws its own pixels, not just the card behind it, whether it
    // came as pixels or through a helper from a file.
    for (id, colour) in [
        ("notif_icon_4", (0xe0, 0x20, 0x20)),
        ("notif_icon_3", (0x20, 0x40, 0xe0)),
    ] {
        let (ix, iy, iw, ih) = stack.alloc(id).expect("laid out");
        let centre = support::pixel(&frame, (ix + iw / 2) as u32, (iy + ih / 2) as u32)
            .expect("inside the frame");
        assert!(
            support::same(centre, colour),
            "{}: {id} painted {centre:?}, not {colour:?}",
            theme.name()
        );
    }

    // A card is as square as the windows and panels are.
    let colour = |(x, y): (i32, i32)| support::pixel(&frame, x as u32, y as u32);
    for id in ["notif_1", "notif_2"] {
        let (x, y, w, h) = stack.alloc(id).expect("laid out");
        let side = colour((x, y + h / 2)).expect("inside the frame");
        assert!(!support::same(side, background), "{id} has a border");
        let (right, bottom) = (x + w - 1, y + h - 1);
        for corner in [(x, y), (right, y), (x, bottom), (right, bottom)] {
            let got = colour(corner).expect("inside the frame");
            assert!(
                support::same(got, side),
                "{}: {id} has {got:?} in its corner at {corner:?}, not {side:?}",
                theme.name()
            );
        }
    }
    if let Some(dir) = std::env::var_os("ICEDTEA_PICTURES") {
        let name = format!("notifications-{}.ppm", theme.name());
        support::write_ppm(&frame, &std::path::Path::new(&dir).join(name));
    }

    // The surface is transparent beyond the stack: a point inside the
    // surface but below the last card shows the backdrop.
    let (sx, sy, sw, sh) = stack.wait_for_alloc("notifications");
    let (ox, oy) = stack.origin();
    assert_eq!(
        (sx, sy),
        (ox, oy),
        "the stack hangs from the surface's top edge"
    );
    let below = (sx + sw / 2, sy + sh + 20);
    assert!(
        below.1 < oy + SURFACE_SIZE.1 as i32,
        "the probe stays inside the surface"
    );
    assert!(below.0 > ox);
    let got = support::pixel(&frame, below.0 as u32, below.1 as u32).expect("inside the frame");
    assert!(
        support::same(got, background),
        "{}: the empty part of the surface painted {got:?} over the backdrop {background:?}",
        theme.name()
    );
}

#[test]
fn every_card_paints_at_rest_in_the_light_theme() {
    every_card_paints_at_rest(Theme::Light);
}

#[test]
fn every_card_paints_at_rest_in_the_dark_theme() {
    every_card_paints_at_rest(Theme::Dark);
}

#[test]
fn every_card_paints_at_rest_in_the_high_contrast_theme() {
    every_card_paints_at_rest(Theme::HighContrast);
}

/// The background of `rect` (its commonest colour) and the best contrast
/// ratio any of its pixels has against it (WCAG 2's formula: 21 is black on
/// white, 4.5 what body text needs).
fn background_and_contrast(frame: &CapturedFrame, rect: Px) -> ((u8, u8, u8), f32) {
    let (x0, y0, w, h) = rect;
    let mut counts = std::collections::HashMap::<(u8, u8, u8), usize>::new();
    for (x, y) in (y0..y0 + h).flat_map(|y| (x0..x0 + w).map(move |x| (x, y))) {
        if let Some(pixel) = support::pixel(frame, x as u32, y as u32) {
            *counts.entry(pixel).or_default() += 1;
        }
    }
    let luminance = |(r, g, b): (u8, u8, u8)| {
        let linear = |c: u8| {
            let c = f32::from(c) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    };
    let background = *counts
        .iter()
        .max_by_key(|(pixel, n)| (**n, **pixel))
        .expect("the box is on the output")
        .0;
    let under = luminance(background);
    let best = counts
        .keys()
        .map(|&pixel| {
            let over = luminance(pixel);
            (over.max(under) + 0.05) / (over.min(under) + 0.05)
        })
        .fold(1.0, f32::max);
    (background, best)
}

/// A card's text can be read under the pointer, and while pressed, as well as
/// at rest. Mutation check: drop the `button.flat:hover` rule from
/// `style.css`; the light themes put light text on their own light hover
/// background and this fails.
fn a_hovered_card_can_be_read(theme: Theme) {
    let mut stack = Stack::spawn(theme);
    stack.show(vec![mk_test_notification("Mail", 1)]);
    let (x, y, w, h) = stack.wait_for_alloc("notif_body_1");
    stack.wait_for_paint("notif_1");
    // Inside the button, clear of its rounded corners.
    let inner = (x + 6, y + 3, w - 12, h - 6);
    let frame = stack.capture_settled();
    let (rest, contrast) = background_and_contrast(&frame, inner);
    assert!(contrast >= 7.0, "{}: {contrast:.1} at rest", theme.name());
    stack.point_at(x + w / 2, y + h / 2);
    let mut last = rest;
    for state in ["hovered", "pressed"] {
        if state == "pressed" {
            stack.button(true);
        }
        let frame = stack.capture_settled();
        let (background, contrast) = background_and_contrast(&frame, inner);
        assert_ne!(
            background,
            last,
            "{}: nothing shows it {state}",
            theme.name()
        );
        assert!(
            contrast >= 7.0,
            "{}: text on {background:?} has a contrast of only {contrast:.1} while {state}",
            theme.name()
        );
        last = background;
    }
    stack.button(false);
}

#[test]
fn a_hovered_card_can_be_read_in_the_light_theme() {
    a_hovered_card_can_be_read(Theme::Light);
}

#[test]
fn a_hovered_card_can_be_read_in_the_dark_theme() {
    a_hovered_card_can_be_read(Theme::Dark);
}

#[test]
fn a_hovered_card_can_be_read_in_the_high_contrast_theme() {
    a_hovered_card_can_be_read(Theme::HighContrast);
}

/// The surface takes the pointer only where a card is: a click on its empty
/// part reaches the surface beneath, and a click on a card activates it.
#[test]
fn clicks_pass_through_everywhere_but_the_cards() {
    let mut stack = Stack::spawn(Theme::Dark);
    let (ox, oy) = stack.origin();
    let middle = (
        ox + SURFACE_SIZE.0 as i32 / 2,
        oy + SURFACE_SIZE.1 as i32 / 2,
    );

    // No cards: the whole surface is a hole.
    let before = stack.backdrop_buttons();
    stack.click(middle.0, middle.1);
    assert!(
        stack
            .backdrop
            .wait_until(|b| b.pointer_buttons().len() >= before + 2),
        "a click on the empty stack never reached the surface beneath"
    );

    // One card: a click on it is the stack's, and asks the daemon to close it.
    stack.show(vec![mk_test_notification("Mail", 7)]);
    let (bx, by, bw, bh) = stack.wait_for_alloc("notif_body_7");
    let before = stack.backdrop_buttons();
    stack.click(bx + bw / 2, by + bh / 2);
    let deadline = Instant::now() + timeout();
    while stack.mock.invoked().is_empty() && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    assert_eq!(
        stack.mock.invoked(),
        vec![(7, "default".to_string())],
        "a click on the body is the notification's default action"
    );
    stack.wait(
        |s| s.alloc("notif_7").is_none().then_some(()),
        "the activated card leaving the stack",
    );
    assert_eq!(
        stack.backdrop_buttons(),
        before,
        "a click on a card must not also reach the surface beneath"
    );

    // And below the card, the surface is still a hole.
    stack.show(vec![mk_test_notification("Mail", 8)]);
    let (cx, cy, cw, ch) = stack.wait_for_alloc("notif_8");
    let below = (cx + cw / 2, cy + ch + 40);
    let before = stack.backdrop_buttons();
    stack.click(below.0, below.1);
    assert!(
        stack
            .backdrop
            .wait_until(|b| b.pointer_buttons().len() >= before + 2),
        "a click below the card never reached the surface beneath"
    );

    // Two cards: the gap between them (the upper one's margin) is a hole too.
    stack.show(vec![
        mk_test_notification("Mail", 8),
        mk_test_notification("Chat", 9),
    ]);
    let upper = stack.wait_for_alloc("notif_9");
    let lower = stack.wait_for_alloc("notif_8");
    let (top, bottom) = if upper.1 < lower.1 {
        (upper, lower)
    } else {
        (lower, upper)
    };
    let gap = (top.1 + top.3, bottom.1);
    assert!(gap.1 - gap.0 >= 4, "the cards must have a gap, got {gap:?}");
    let before = stack.backdrop_buttons();
    stack.click(top.0 + top.2 / 2, (gap.0 + gap.1) / 2);
    assert!(
        stack
            .backdrop
            .wait_until(|b| b.pointer_buttons().len() >= before + 2),
        "a click between two cards never reached the surface beneath: cards {top:?} {bottom:?}, covered {:?}, origin {:?}",
        stack.region_for.lock().unwrap(),
        stack.origin()
    );
}

/// Short text begins where long text does, and the letter of an app without an icon is
/// in the middle of where the icon would be.
// Mutation check: leave the text of the card to be centred, or draw the letter as a
// label that is as large as the icon.
#[test]
fn short_text_and_a_missing_icon_are_where_they_belong() {
    let mut stack = Stack::spawn(Theme::Dark);
    let mut long = with_pixels("Files", 1);
    long.body = "A very long body that goes on and on. ".repeat(8);
    let mut short = mk_test_notification("Chat", 2);
    short.icon = Icon::default();
    short.body = "He is waiting".into();
    stack.show(vec![long, short]);
    let (x, _, w, _) = stack.wait_for_alloc("notif_text_1");
    let (short_x, _, short_w, _) = stack.wait_for_alloc("notif_text_2");
    assert_eq!((short_x, short_w), (x, w));

    let inside = |card: &str, part: &str| {
        let (cx, cy, ..) = stack.wait_for_alloc(card);
        let (x, y, w, h) = stack.wait_for_alloc(part);
        // Twice its middle, for an icon is as high as the header.
        (2 * (x - cx) + w, 2 * (y - cy) + h, w)
    };
    let icon = inside("notif_1", "notif_icon_1");
    assert_eq!(inside("notif_2", "notif_glyph_2"), icon);
    stack.wait_for_paint("notif_glyph_2");
    let (x, y, w, h) = stack.alloc("notif_glyph_2").expect("laid out");
    let frame = stack.capture_settled();
    if let Some(dir) = std::env::var_os("ICEDTEA_SHOTS") {
        support::write_ppm(
            &frame,
            &std::path::Path::new(&dir).join("notifications.ppm"),
        );
    }
    let bright = |x: i32, y: i32| {
        support::pixel(&frame, x as u32, y as u32).is_some_and(|(r, _, _)| r > 140)
    };
    let of = |list: Vec<i32>| (list[0], list[list.len() - 1]);
    let (top, bottom) = of((y..y + h)
        .filter(|&y| (x..x + w).any(|x| bright(x, y)))
        .collect());
    let (left, right) = of((x..x + w)
        .filter(|&x| (y..y + h).any(|y| bright(x, y)))
        .collect());
    let off = |from: i32, to: i32, start: i32, size: i32| (from + to + 1 - 2 * start - size).abs();
    assert!(off(top, bottom, y, h) <= 5, "{top}..{bottom} in {y}+{h}");
    assert!(off(left, right, x, w) <= 4, "{left}..{right} in {x}+{w}");
}

/// The stack keeps its distance from the output's corner, by what is drawn:
/// the first pixels of a card, from the top and from the right, are
/// [`EDGE_MARGIN`] in.
///
/// Mutation check: ask for no margin in `notif_view::spec`.
#[test]
fn the_stack_stands_off_the_outputs_edges() {
    let mut stack = Stack::spawn(Theme::Dark);
    stack.show(vec![mk_test_notification("Mail", 7)]);
    let (x, y, w, h) = stack.wait_for_alloc("notif_7");
    stack.wait_for_paint("notif_7");
    let frame = stack.capture_settled();
    let (width, _) = stack.output;
    let clear =
        |x: u32, y: u32| support::pixel(&frame, x, y).is_some_and(|p| support::same(p, BACKDROP));
    let above = (0..stack.output.1)
        .take_while(|&down| clear((x + w / 2) as u32, down))
        .count();
    let beside = (0..width)
        .take_while(|&across| clear(width - 1 - across, (y + h / 2) as u32))
        .count();
    assert_eq!(
        (above, beside),
        (EDGE_MARGIN as usize, EDGE_MARGIN as usize)
    );
}

/// The rule under "Presses" in `notif_view`, with a real pointer: what becomes
/// of a button held down on a part of a card while something happens to it.
///
/// Mutation check: have the parts' keys in `notif_view` go by `key.seq`, or by
/// the id alone; or leave `stayed` out of the toolkit's button.
#[test]
fn a_press_counts_if_what_was_pressed_is_still_there_at_the_release() {
    const ACTION: &str = "notif_action_9_0";
    const BODY: &str = "notif_body_9";
    const CLOSE: &str = "notif_close_9";
    type Change = fn(&mut Notification);
    let updated: Change = |_| ();
    let relabelled: Change = |n| {
        for action in &mut n.actions {
            action.label = "Delete the whole mailbox".into();
        }
    };
    let taken: Change = |n| n.app_name = "Bank".into();
    let mut stack = Stack::spawn(Theme::Dark);
    let mut seq = with_reply("Mail", 9).key.seq;
    // What happens: to the card; whether another is above it by then, so that
    // the update moves it up from under the pointer; whether it goes.
    for (what, change, moves, goes) in [
        ("an update", updated, false, false),
        ("an update that moves it", updated, true, false),
        ("other actions", relabelled, false, false),
        ("another app's card", taken, false, false),
        ("its end", updated, false, true),
    ] {
        for part in [CLOSE, BODY, ACTION] {
            // Never one that was up before: that is no news to the stack.
            seq += 10;
            let mut card = with_reply("Mail", 9);
            card.key.seq = seq;
            let mut above = mk_test_notification("Chat", 10);
            above.key.seq = seq + 1;
            let above = moves.then_some(above);
            let with = |card: Option<&Notification>| {
                let cards = card.into_iter().chain(above.as_ref());
                cards.cloned().collect::<Vec<_>>()
            };
            stack.show(with(Some(&card)));
            if moves {
                stack.wait_for_alloc("notif_10");
            }
            let place = stack.wait_for_alloc(part);
            let (x, y) = (place.0 + place.2 / 2, place.1 + place.3 / 2);
            stack.point_at(x, y);
            stack.button(true);
            // The press has to be in before the change is.
            let before = stack.capture_settled();
            let clicks = (stack.mock.invoked().len(), stack.mock.dismissed().len());
            change(&mut card);
            card.summary = "Another".into();
            card.body = "50%".into();
            card.key.seq = seq + 2;
            if goes {
                // Said by the daemon: a card that a snapshot merely lacks stays
                // under the pointer.
                stack.mock.set_active(with(None));
                stack.forwarder.deliver(NotifUpdate::Removed(card.key));
            } else {
                stack.show(with(Some(&card)));
            }
            let deadline = Instant::now() + timeout();
            while stack.screencopy.capture().bytes == before.bytes {
                assert!(Instant::now() < deadline, "no change ({what}, {part})");
                std::thread::sleep(POLL);
            }
            if moves {
                stack.wait(
                    |s| {
                        s.alloc(part)
                            .is_some_and(|now| now.1 < place.1)
                            .then_some(())
                    },
                    "the card to move up",
                );
            }
            stack.button(false);
            // Away from the card.
            stack.point_at(20, stack.output.1 as i32 - 20);
            let counts = match (what, part) {
                ("an update" | "an update that moves it", _) => true,
                ("other actions", part) => part == CLOSE,
                _ => false,
            };
            if counts {
                stack.wait(
                    |s| (s.mock.clicked().len() > clicks.0 + clicks.1).then_some(()),
                    &format!("the click ({what}, {part})"),
                );
            }
            // One that should not count would be in by the time the cards go.
            stack.show(Vec::new());
            stack.wait(
                |s| (s.alloc("notif_9").is_none() && s.alloc("notif_10").is_none()).then_some(()),
                "the cards going",
            );
            let (invoked, dismissed) = (&stack.mock.invoked(), &stack.mock.dismissed());
            let told = (&invoked[clicks.0..], &dismissed[clicks.1..]);
            let action = |name: &str| vec![(9, name.to_string())];
            let expected = match part {
                _ if !counts => (vec![], vec![]),
                CLOSE => (vec![], vec![9]),
                BODY => (action("default"), vec![]),
                _ => (action("reply"), vec![]),
            };
            assert_eq!(told, (&expected.0[..], &expected.1[..]), "{what}, {part}");
            if counts {
                assert_eq!(stack.mock.clicked().last(), Some(&card.key), "as it is now");
            }
        }
    }
}

/// No click is lost, or counts twice, when it is faster than a frame and the
/// card is updated before, during and after it.
///
/// Mutation check: have a part's key in `card` go by the whole notification
/// key.
#[test]
fn a_click_faster_than_a_frame_counts_while_updates_come_in() {
    let mut stack = Stack::spawn(Theme::Dark);
    let mut card = with_reply("Mail", 9);
    for round in 0..12 {
        let part = ["notif_close_9", "notif_body_9", "notif_action_9_0"][round % 3];
        card.key.seq += 1;
        stack.show(vec![card.clone()]);
        let (x, y, w, h) = stack.wait_for_alloc(part);
        stack.point_at(x + w / 2, y + h / 2);
        let before = stack.mock.clicked().len();
        for (step, pressed) in [Some(true), Some(false), None].into_iter().enumerate() {
            card.key.seq += 1;
            card.summary = format!("{} %", card.key.seq);
            stack.show(vec![card.clone()]);
            // Another part of a frame each time.
            std::thread::sleep(Duration::from_millis((round * (step + 5) % 23) as u64));
            if let Some(pressed) = pressed {
                stack
                    .pointer
                    .button(icedtea_ui::window::pointer::BTN_LEFT, pressed);
                stack.pointer.frame();
                stack.pointer.pump();
            }
        }
        stack.wait(
            |s| (s.mock.clicked().len() > before).then_some(()),
            &format!("the click ({round}, {part})"),
        );
        stack.show(Vec::new());
        stack.wait(
            |s| s.alloc("notif_9").is_none().then_some(()),
            "the card going",
        );
        let mut clicked = stack.mock.clicked().split_off(before);
        // An update that comes right after a dismissal has it told again, as the
        // daemon may not have heard of it when it sent that.
        if part == "notif_close_9" {
            clicked.dedup();
        }
        assert_eq!(clicked.len(), 1, "{round}, {part}: {clicked:?}");
    }
}

/// An action button invokes its own action through the daemon and closes
/// the card; the `default` action has no button.
#[test]
fn an_action_button_invokes_its_action() {
    let mut stack = Stack::spawn(Theme::Dark);
    stack.show(vec![with_reply("Mail", 9)]);
    let (x, y, w, h) = stack.wait_for_alloc("notif_action_9_0");
    assert!(
        stack.alloc("notif_action_9_1").is_none(),
        "one button only: `default` is the body's click"
    );
    stack.click(x + w / 2, y + h / 2);
    let deadline = Instant::now() + timeout();
    while stack.mock.invoked().is_empty() && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    assert_eq!(stack.mock.invoked(), vec![(9, "reply".to_string())]);
    // The daemon closes a non-resident card after its action; the stack
    // sends no close of its own.
    assert!(stack.mock.dismissed().is_empty());
}

/// The close button dismisses.
#[test]
fn the_close_button_dismisses() {
    let mut stack = Stack::spawn(Theme::Dark);
    stack.show(vec![mk_test_notification("Mail", 5)]);
    let (x, y, w, h) = stack.wait_for_alloc("notif_close_5");
    stack.click(x + w / 2, y + h / 2);
    stack.wait(
        |s| (!s.mock.dismissed().is_empty()).then_some(()),
        "a dismissal",
    );
    assert_eq!(stack.mock.dismissed(), vec![5]);
}

/// A link in a body takes its own click; it must still activate the card.
#[test]
fn a_link_in_the_body_still_activates_the_card() {
    let mut stack = Stack::spawn(Theme::Dark);
    let mut card = mk_test_notification("Web", 6);
    card.actions.clear();
    card.body = "<a href=\"https://example.invalid\">open the page</a>".into();
    stack.show(vec![card]);
    let (x, y, _, h) = stack.wait_for_alloc("notif_text_6");
    // Inside the link's own text, at its left end.
    stack.click(x + 12, y + h / 2);
    stack.wait(
        |s| (!s.mock.dismissed().is_empty()).then_some(()),
        "the link click activating the card",
    );
    assert_eq!(stack.mock.dismissed(), vec![6]);
}

/// The longest cards the stack can be handed are as wide as the surface and
/// whole, as many as fit: three where [`MAX_SHOWN`] with a line of text each
/// do.
///
/// Mutation check: lay a capped root out for the height there is, in
/// `layout_tree`.
#[test]
fn the_tallest_cards_are_whole() {
    let mut stack = Stack::spawn(Theme::Dark);
    let cards: Vec<Notification> = (1..=MAX_SHOWN as u32)
        .map(|id| {
            let mut n = with_reply(
                &format!("App{id} {}", "with a very long name ".repeat(12)),
                id,
            );
            n.actions[1].label = "A button label that goes on and on ".repeat(6);
            n.summary = "A summary long enough to wrap onto more lines than it may take ".repeat(4);
            n.body = "<span size='90'><b>A body long enough</b> to wrap <i>many</i> times over. \
                      </span>"
                .repeat(40);
            n
        })
        .collect();
    stack.show(cards);
    let up = stack.wait_for_cards(&[4, 3, 2]);
    let (ox, oy) = stack.origin();
    for id in 2..=MAX_SHOWN {
        let (cx, _, cw, _) = stack.alloc(&format!("notif_{id}")).expect("laid out");
        assert!(
            cx >= ox && cx + cw <= ox + SURFACE_SIZE.0 as i32,
            "card {id} spans {cx}..{} past the surface's {ox}..{}; too wide: {:?}",
            cx + cw,
            ox + SURFACE_SIZE.0 as i32,
            stack
                .allocations()
                .into_iter()
                .filter(|(_, r)| r.2 > SURFACE_SIZE.0 as i32)
                .collect::<Vec<_>>()
        );
    }
    // Each card holds all it has: a stack squeezed into the surface would
    // shrink its cards and spill their text over the next one instead.
    for (&(_, cy, _, ch), id) in up.iter().zip([4, 3, 2]) {
        assert!(cy + ch <= oy + SURFACE_SIZE.1 as i32, "{up:?}");
        let (_, ty, _, th) = stack.wait_for_alloc(&format!("notif_text_{id}"));
        let (_, by, _, bh) = stack.wait_for_alloc(&format!("notif_action_{id}_0"));
        assert!(
            cy < ty && ty + th <= by && by + bh <= cy + ch,
            "card {id} ({cy}..{}): text {ty}..{}, button {by}..{}",
            cy + ch,
            ty + th,
            by + bh
        );
    }
    let usual = |id| with_reply(&format!("app{id}"), id);
    stack.show((11..=14).map(usual).collect());
    stack.wait_for_cards(&[14, 13, 12, 11]);
}

/// A card with all the lines and the button there can be.
fn tall(id: u32) -> Notification {
    let mut n = with_reply(&format!("App{id}"), id);
    n.summary = "A summary long enough to wrap onto more lines ".repeat(4);
    n.body = "A body long enough to wrap many times over. ".repeat(20);
    n
}

impl Stack {
    /// Where the cards on screen are, once they are `ids`, newest first.
    fn wait_for_cards(&self, ids: &[u32]) -> Vec<Px> {
        let cards = |s: &Stack| -> Vec<(u32, Px)> {
            let all = s.allocations().into_iter();
            all.filter_map(|(id, r)| Some((notif_view::card_id(&id)?, r)))
                .collect()
        };
        let what = format!("cards {ids:?} on screen");
        self.wait(
            |s| {
                let (shown, boxes): (Vec<u32>, Vec<Px>) = cards(s).into_iter().unzip();
                (shown == ids).then_some(boxes)
            },
            &what,
        )
    }
}

/// On an output with room for fewer cards only those are up, whole. The next
/// comes up when one goes, and more do as the room grows.
///
/// Mutation check: have `NotifView::fitting` count to `MAX_SHOWN`.
#[test]
fn only_cards_that_fit_the_output_are_up() {
    let probe = Compositor::spawn().output_size().1;
    // Two of these fit what is left, and not a third.
    let mut stack = Stack::spawn_below(Theme::Dark, probe - 430);
    let bottom = stack.output.1 as i32;
    stack.show((1..=4).map(tall).collect());
    let up = stack.wait_for_cards(&[4, 3]);
    assert!(
        up.iter().all(|&(_, y, _, h)| h > 100 && y + h <= bottom),
        "{up:?}"
    );
    let (_, y, _, h) = up[1];
    assert!(y + h + h > bottom, "there was no room for a third: {up:?}");
    stack.wait_for_region();
    let (x, y, w, h) = stack.wait_for_alloc("notif_close_4");
    stack.click(x + w / 2, y + h / 2);
    stack.wait(|s| (s.mock.dismissed() == [4]).then_some(()), "a dismissal");
    stack.wait_for_cards(&[3, 2]);
    let mut holds = stack.mock.holds();
    // The pointer is on the first card, whichever that is.
    holds.retain(|(id, _)| *id < 3);
    assert_eq!(holds, [(1, true), (2, true), (2, false)]);
    // The bar goes.
    stack._bar = None;
    stack.bar = 0;
    stack.wait_for_cards(&[3, 2, 1]);
}

/// A card taller than the output is there by itself, and can be closed.
///
/// Mutation check: have `fitting` leave out a first card that does not fit.
#[test]
fn a_card_taller_than_the_output_can_still_be_closed() {
    let probe = Compositor::spawn().output_size().1;
    let mut stack = Stack::spawn_below(Theme::Dark, probe - 90);
    let bottom = stack.output.1 as i32;
    stack.show(vec![tall(1), tall(2)]);
    let up = stack.wait_for_cards(&[2]);
    assert!(up[0].1 + up[0].3 > bottom, "{up:?}");
    stack.wait_for_region();
    let (x, y, w, h) = stack.wait_for_alloc("notif_close_2");
    assert!(y + h < bottom);
    stack.click(x + w / 2, y + h / 2);
    stack.wait_for_cards(&[1]);
}

/// A word too long for a line goes on over the lines there are, as other text
/// does, instead of ending at the first.
///
/// Mutation check: wrap the labels with `WrapMode::Word`.
#[test]
fn a_long_word_takes_the_lines_there_are() {
    let mut stack = Stack::spawn(Theme::Dark);
    let mut height = |id: u32, summary: &str, body: &str| {
        let mut n = with_reply("app", id);
        (n.summary, n.body) = (summary.into(), body.into());
        stack.show(vec![n]);
        stack.wait_for_alloc(&format!("notif_{id}"));
        stack.wait(
            |s| {
                s.alloc(&format!("notif_{id}"))
                    .filter(|r| r.3 > 0)
                    .map(|r| r.3)
            },
            "laid out",
        )
    };
    let words = height(1, &"word ".repeat(40), &"word ".repeat(70));
    let one = height(2, &"w".repeat(200), &"w".repeat(350));
    assert_eq!(one, words, "all the lines of both");
    let short = height(3, "word", "word");
    assert!(short < words, "{short} {words}");
}
