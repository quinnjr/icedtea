//! xdg-popup, end to end: a real `wayland-client` opening real popups on a
//! real headless compositor over a real socket.
//!
//! Everything asserted here is asserted from the **client** side. The D-Bus
//! `Snapshot` is toplevel-only by design (contract §9, "must not touch:
//! `Snapshot`/`WindowInfo`"), so a popup's placement is read back the way a
//! real client reads it: from `xdg_popup.configure`. Model-side state
//! (`popup_constraint_box`, `popup_at_point`, `popup_chain`) is unit-tested in
//! `compositor/src/state.rs`'s own `mod tests` instead.
//!
//! Contract: `docs/superpowers/plans/2026-08-27-m3-part0-contract.md` §2.4
//! fixes these twelve names and this order.
#![allow(dead_code)]

use std::time::Duration;

use icedtea_contract::{Event, Rectangle};
use icedtea_harness::{
    Compositor, InputMethodClient, LayerPanelClient, OutputChange, OutputManagerClient,
    PointerConstraintsClient, PopupAnchor, PopupConstraint, PopupGravity, PopupSpec,
    ScreencopyClient, SessionLockClient, ShortcutsInhibitClient, TestClient, TextInputClient,
    TouchClient, VirtualKeyboardClient, VirtualPointerClient,
};

/// `BTN_LEFT`, the only button the compositor's decoration path acts on.
const BTN_LEFT: u32 = 0x110;

/// The parent's **content** rect -- the origin of the `wl_surface` a popup's
/// coordinates are expressed against, which for a server-decorated window is
/// one title bar below the frame's top edge.
///
/// Read from the model's own snapshot rather than assumed, because the
/// compositor chooses the placement: a test that hardcoded a position would
/// silently stop testing constraint adjustment the day the layout changed.
fn content_rect_of(comp: &Compositor, app_id: &str) -> Rectangle {
    let geometry = comp
        .snapshot()
        .windows
        .iter()
        .find(|w| w.app_id == app_id)
        .unwrap_or_else(|| panic!("{app_id} is not in the model"))
        .geometry;
    icedtea_compositor::decoration::content_rect(geometry, true)
}

/// The `wlr` crate really does expose the xdg-popup API this part is written
/// against, and `wlr_xdg_positioner_rules` really does compute the geometry
/// every placement test below predicts.
///
/// This is the part's dependency check *and* its arithmetic oracle: the
/// anchor/gravity pair used throughout `popups.rs`
/// (`BottomLeft` + `BottomRight` on a `(10, 10, 20, 20)` anchor rect) is
/// pinned here against wlroots' own C implementation, so a placement test
/// that fails later is a compositor bug rather than a mis-derived expectation.
///
/// Mutation check: change the expected geometry's `y` from `30` to `10` and
/// this test fails — the call really reaches wlroots rather than returning a
/// default.
#[test]
fn the_wlr_crate_exposes_the_xdg_popup_api_part_2_is_written_against() {
    // Deviation D1: `PopupKey::for_test` cannot exist without these.
    let a = wlr::PopupId::dangling_nth_for_test(1);
    let b = wlr::PopupId::dangling_nth_for_test(2);
    assert_eq!(a, wlr::PopupId::dangling_nth_for_test(1));
    assert_ne!(a, b, "distinct n must produce distinct dangling popup ids");

    assert!(wlr::PopupParent::Popup(a).is_popup());
    assert!(!wlr::PopupParent::Toplevel(wlr::ToplevelId::dangling_nth_for_test(1)).is_popup());

    let rules = wlr::PositionerRules {
        anchor_rect: wlr::Box2D::new(10, 10, 20, 20),
        anchor: wlr::PositionerAnchor::BottomLeft,
        gravity: wlr::PositionerGravity::BottomRight,
        constraint_adjustment: wlr::ConstraintAdjustment::NONE,
        size: (64, 48),
        parent_size: None,
        offset: (0, 0),
        reactive: false,
        parent_configure_serial: None,
    };
    // Anchor BottomLeft of (10, 10, 20, 20) is (10, 30); gravity BottomRight
    // puts the surface's top-left corner on the anchor point.
    assert_eq!(
        rules.geometry(),
        wlr::Box2D::new(10, 30, 64, 48),
        "the anchor/gravity arithmetic every placement test in this file \
         predicts"
    );
    // Nothing to adjust: a constraint that already contains the geometry
    // leaves it exactly where the rules put it.
    assert_eq!(
        rules.unconstrain_box(&wlr::Box2D::new(-100, -100, 400, 400)),
        wlr::Box2D::new(10, 30, 64, 48)
    );
}

/// A popup under a toplevel is configured at exactly the geometry its
/// positioner asks for, when nothing constrains it.
///
/// `(10, 10, 20, 20)` anchored `BottomLeft` with gravity `BottomRight` puts
/// the popup's top-left corner at `(10, 30)` in the parent's window-geometry
/// coordinates -- the arithmetic
/// `the_wlr_crate_exposes_the_xdg_popup_api_part_2_is_written_against` pins
/// against wlroots itself. The window is nowhere near an output edge, so no
/// constraint adjustment can apply and the configure must be the raw geometry.
///
/// Mutation check: make `State::configure_popup_now` return early and the
/// popup is never configured, so `open_popup` times out waiting to map.
#[test]
fn a_popup_under_a_toplevel_is_configured_at_the_positioner_geometry() {
    let comp = Compositor::spawn();
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    assert!(
        a.wait_until(|c| c.last_configure().is_some()),
        "the parent never configured"
    );

    a.open_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(10, 10, 20, 20)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
    );

    assert_eq!(
        a.popup_configured(),
        Some((10, 30, 64, 48)),
        "the popup must be configured at the unconstrained positioner geometry"
    );
    assert_eq!(a.popup_depth(), 1);
    assert!(!a.popup_done(), "nothing dismissed this popup");

    a.destroy_popup();
    assert_eq!(a.popup_depth(), 0);
    a.detach();
}

/// A popup that would hang off the bottom of the output is flipped to the
/// other side of its anchor when the client allowed `FLIP_Y`.
///
/// The anchor rect sits 100px above the bottom of the usable area and the
/// popup is 200 tall, so the unadjusted placement overflows by 101. Flipping
/// swaps anchor `Bottom*` for `Top*` and gravity `Bottom*` for `Top*`, which
/// puts the popup's *bottom* on the anchor point: `y = anchor_y - height`.
///
/// Mutation check: pass `PopupConstraint::empty()` instead and the popup is
/// configured at `ay + 1` -- proving the assertion below really measures the
/// adjustment rather than the raw geometry.
#[test]
fn a_popup_that_would_leave_the_output_is_flipped_by_the_constraint_adjustment() {
    let comp = Compositor::spawn();
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    assert!(a.wait_until(|c| c.last_configure().is_some()));
    let content = content_rect_of(&comp, "popup.app");
    let (_ow, oh) = comp.output_size();

    const H: i32 = 200;
    // 100px of room left below the anchor point: the popup overflows by 101.
    let ay = oh - content.y - 100;
    assert!(
        ay > H,
        "this output ({oh}px tall, content at y = {}) is too short to \
         distinguish a flip from a clamp",
        content.y
    );

    a.open_popup(
        PopupSpec::new(64, H)
            .anchor_rect(0, ay, 1, 1)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight)
            .constraint(PopupConstraint::FlipY),
    );

    assert_eq!(
        a.popup_configured(),
        Some((0, ay - H, 64, H)),
        "a flipped popup puts its bottom edge on the anchor point"
    );
    a.detach();
}

/// A popup that cannot flip is slid back inside the usable area instead.
///
/// Same geometry as the flip test, with only `SLIDE_Y` allowed: the popup
/// keeps its size and its side of the anchor, and moves up just far enough to
/// fit. The assertions are the property `SLIDE_Y` promises -- "no longer
/// constrained, same size" -- rather than a hardcoded offset, so the test
/// measures the behaviour rather than one implementation's arithmetic.
///
/// Mutation check: pass `PopupConstraint::empty()` and the "fits" assertion
/// fails by exactly the 101px overflow.
#[test]
fn a_popup_that_cannot_flip_is_slid_back_inside_the_usable_area() {
    let comp = Compositor::spawn();
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    assert!(a.wait_until(|c| c.last_configure().is_some()));
    let content = content_rect_of(&comp, "popup.app");
    let (_ow, oh) = comp.output_size();

    const H: i32 = 200;
    let ay = oh - content.y - 100;
    assert!(ay > H, "output too short for this test");

    a.open_popup(
        PopupSpec::new(64, H)
            .anchor_rect(0, ay, 1, 1)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight)
            .constraint(PopupConstraint::SlideY),
    );

    let (px, py, pw, ph) = a.popup_configured().expect("the popup never configured");
    assert_eq!((pw, ph), (64, H), "a slid popup keeps its size");
    assert_eq!(px, 0, "nothing constrains x");
    assert!(
        py < ay + 1,
        "the popup must have moved up from the unadjusted {} to fit",
        ay + 1
    );
    // The constraint box's bottom edge, in the parent surface's coordinates.
    assert!(
        py + ph <= oh - content.y,
        "the slid popup must end up inside the usable area: y = {py}, \
         h = {ph}, bottom = {}",
        oh - content.y
    );
    a.detach();
}

/// A popup opened by a layer-shell panel is clamped to the same working area
/// windows get: the panel's own output `usable` rect, which the panel's
/// exclusive zone has already carved.
///
/// The panel is top-anchored with a 28px exclusive zone at the output origin,
/// so its surface origin is `(0, 0)` and the constraint box in its own
/// coordinates starts at `y = 28`. A popup anchored at `(0, 0, 1, 1)` would
/// land at `y = 1`, inside the panel's own strip; with `SLIDE_Y` it must be
/// pushed down to the usable area and stay entirely on the output.
///
/// Mutation check: make `State::popup_constraint_box` read
/// `outputs[..].geometry` instead of `.usable` and the `>= 28` assertion
/// fails -- the popup is allowed to sit under the panel.
#[test]
fn a_popup_under_a_layer_panel_is_constrained_to_the_same_output() {
    let comp = Compositor::spawn();
    let (_ow, oh) = comp.output_size();
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    assert!(
        panel.wait_until(|c| c.layer_configure().is_some()),
        "the panel never configured"
    );

    panel.open_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(0, 0, 1, 1)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight)
            .constraint(PopupConstraint::SlideY),
    );

    let (px, py, pw, ph) = panel
        .popup_configured()
        .expect("the panel's popup was never configured");
    assert_eq!((pw, ph), (64, 48), "the popup was slid, not resized");
    assert!(
        py >= 28,
        "the popup must be pushed below the panel's own exclusive zone, got \
         y = {py} (panel-surface coordinates, usable starts at 28)"
    );
    assert!(
        py + ph <= oh,
        "the popup must stay on the output: y = {py}, h = {ph}, output \
         height = {oh}"
    );
    assert_eq!(px, 0, "nothing constrains x, so it stays at the anchor");
}

/// Every level of a nested chain is configured against **its own parent**, not
/// against the chain's root.
///
/// A submenu's positioner is written in its parent popup's coordinates; if the
/// compositor answered in root coordinates instead, the second level here
/// would come back offset by the first level's `(10, 30)`.
///
/// Mutation check: resolve `PopupHost::Popup` to the chain root in
/// `new_popup` (drop the parent-scoped `new_popup` listener's answer and
/// re-parent everything to the root) and the inner assertion reports
/// `(15, 45, 32, 24)`.
#[test]
fn a_nested_popup_chain_configures_every_level_relative_to_its_parent() {
    let comp = Compositor::spawn();
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    assert!(a.wait_until(|c| c.last_configure().is_some()));

    a.open_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(10, 10, 20, 20)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
    );
    a.open_popup_from_popup(
        PopupSpec::new(32, 24)
            .anchor_rect(5, 5, 10, 10)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
    );

    assert_eq!(a.popup_depth(), 2);
    assert_eq!(a.popup_configured_at(0), Some((10, 30, 64, 48)));
    assert_eq!(
        a.popup_configured_at(1),
        Some((5, 15, 32, 24)),
        "the submenu is placed in its parent popup's coordinates"
    );
    assert!(!a.popup_done(), "nothing dismissed this chain");

    // Unwinds in the order xdg-shell requires, without a protocol error.
    a.destroy_popup();
    assert_eq!(a.popup_depth(), 1);
    a.destroy_popup();
    assert_eq!(a.popup_depth(), 0);
    a.detach();
}

/// `xdg_popup.reposition` re-runs placement and echoes the client's token
/// back through `xdg_popup.repositioned`.
///
/// The token is opaque and the compositor forges nothing: wlroots emits
/// `repositioned` off the configure the compositor's own re-placement
/// triggers, so an echoed token *is* the proof that placement re-ran.
///
/// Mutation check: make `State::popup_reposition` return before
/// `configure_popup_now` and neither the new geometry nor the token arrives.
#[test]
fn a_reposition_request_reconfigures_and_echoes_the_token() {
    let comp = Compositor::spawn();
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    assert!(a.wait_until(|c| c.last_configure().is_some()));

    a.open_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(10, 10, 20, 20)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
    );
    assert_eq!(a.popup_configured(), Some((10, 30, 64, 48)));
    assert_eq!(a.popup_repositioned(), None, "nothing has repositioned yet");

    const TOKEN: u32 = 0x1234_5678;
    a.reposition_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(50, 50, 20, 20)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
        TOKEN,
    );

    assert!(
        a.wait_until(|c| c.popup_repositioned() == Some(TOKEN)),
        "the reposition token was never echoed back"
    );
    assert_eq!(
        a.popup_configured(),
        Some((50, 70, 64, 48)),
        "the popup must be reconfigured at the new positioner's geometry"
    );

    a.detach();
}

/// Move the pointer to `point`, press and release `BTN_LEFT`.
fn click_at(comp: &Compositor, vp: &mut VirtualPointerClient, point: (i32, i32)) {
    let (ow, oh) = comp.output_size();
    vp.motion_absolute(point.0 as f64, point.1 as f64, ow as u32, oh as u32);
    vp.frame();
    vp.button(BTN_LEFT, true);
    vp.frame();
    vp.button(BTN_LEFT, false);
    vp.frame();
}

/// Press and release inside `client`'s surface at `point`, and return the
/// serial the press minted -- the serial an `xdg_popup.grab` must cite.
///
/// Waits for the client's own `enter` and `button` rather than sleeping: the
/// serial does not exist until the press has actually been delivered.
fn mint_pointer_serial(
    comp: &Compositor,
    vp: &mut VirtualPointerClient,
    client: &mut TestClient,
    point: (i32, i32),
) -> u32 {
    let (ow, oh) = comp.output_size();
    let enters = client.pointer_enters();
    vp.motion_absolute(point.0 as f64, point.1 as f64, ow as u32, oh as u32);
    vp.frame();
    assert!(
        client.wait_until(|c| c.pointer_enters() > enters),
        "the client never got wl_pointer.enter at {point:?}"
    );
    let buttons = client.pointer_buttons().len();
    vp.button(BTN_LEFT, true);
    vp.frame();
    assert!(
        client.wait_until(|c| c.pointer_buttons()[buttons..].contains(&(BTN_LEFT, true))),
        "the client never got the press that mints the grab serial"
    );
    let serial = client
        .last_pointer_serial()
        .expect("the press just delivered a serial");
    let buttons = client.pointer_buttons().len();
    vp.button(BTN_LEFT, false);
    vp.frame();
    assert!(
        client.wait_until(|c| c.pointer_buttons()[buttons..].contains(&(BTN_LEFT, false))),
        "the client never got the release"
    );
    serial
}

/// Press and release where the pointer is, in `client`, for another serial.
fn mint_pointer_serial_again(vp: &mut VirtualPointerClient, client: &mut TestClient) -> u32 {
    let buttons = client.pointer_buttons().len();
    vp.button(BTN_LEFT, true);
    vp.frame();
    assert!(client.wait_until(|c| c.pointer_buttons().len() > buttons));
    let serial = client.last_pointer_serial().expect("pressed");
    vp.button(BTN_LEFT, false);
    vp.frame();
    assert!(client.wait_until(|c| c.pointer_buttons().len() > buttons + 1));
    serial
}

/// The `app_id` of whatever the model currently says is focused.
fn focused_app_id(comp: &Compositor) -> Option<String> {
    comp.snapshot()
        .windows
        .iter()
        .find(|w| w.focused)
        .map(|w| w.app_id.clone())
}

/// Poll the model's focus for up to `window`, returning whether it ever became
/// `app_id`. A generous bound, not a wall-clock pin: focus changes here are
/// driven by deferred handler events, so the only honest assertion is
/// "eventually".
fn wait_for_focus(comp: &Compositor, app_id: &str, window: Duration) -> bool {
    let deadline = std::time::Instant::now() + window;
    loop {
        if focused_app_id(comp).as_deref() == Some(app_id) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Poll the model until it holds exactly `count` windows, or `window`
/// elapses. Returns whether it ever did.
fn wait_for_window_count(comp: &Compositor, count: usize, window: Duration) -> bool {
    let deadline = std::time::Instant::now() + window;
    loop {
        if comp.snapshot().windows.len() == count {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One click outside a grabbing chain dismisses the **whole** chain, not just
/// its topmost level.
///
/// wlroots owns this: the compositor installs no grab of its own (contract
/// §1.6), so what is under test is that the compositor still does the two
/// things the popup grab needs from it -- clearing pointer focus on an
/// out-of-client enter, and notifying the button -- with its own implicit
/// pointer grab in the way.
///
/// Mutation check: skip `notify_button` under an explicit grab and
/// `popup_done` never arrives. (This is the same mutation
/// `client_protocol.rs`'s grab regression test records; re-run it here after
/// the popup actually maps, since a mapped popup takes a different pointer
/// focus path than the never-mapped one that test used to open.)
#[test]
fn a_grabbing_popup_chain_is_dismissed_whole_by_a_click_outside_it() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    assert!(a.wait_until(|c| c.last_configure().is_some()));

    let content = content_rect_of(&comp, "popup.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);

    a.open_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(10, 10, 20, 20)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight)
            .grab(serial),
    );
    a.open_popup_from_popup(
        PopupSpec::new(32, 24)
            .anchor_rect(5, 5, 10, 10)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
    );
    assert_eq!(a.popup_depth(), 2, "both levels mapped");
    assert!(!a.popup_done(), "nothing has dismissed the chain yet");

    // Bare desktop: outside every surface this client owns.
    let (ow, oh) = comp.output_size();
    let outside = (ow - 2, oh - 2);
    let frame = comp
        .snapshot()
        .windows
        .iter()
        .find(|w| w.app_id == "popup.app")
        .expect("the parent must be in the model")
        .geometry;
    assert!(
        !frame.contains(outside.0, outside.1),
        "{outside:?} is inside the parent {frame:?}, so the click would not \
         be outside the popup's client"
    );
    click_at(&comp, &mut vp, outside);

    assert!(
        a.wait_until(|c| c.popup_done()),
        "the chain was never dismissed by a click outside it"
    );
    // *Which* levels were told, recorded rather than assumed. wlroots owns
    // this path, and what it actually does (observed on the wire) is send
    // `popup_done` on the **grabbing root only** -- twice, once from ending
    // the grab and once from destroying the popup -- while the nested level's
    // role is destroyed with its parent, silently. The chain does come down
    // whole; the client simply never hears about depth 1. So this test cannot
    // speak to teardown *order*, and does not pretend to:
    // `destroying_a_parent_destroys_its_popup_chain_without_a_double_free` is
    // where deepest-first is pinned, on the compositor's own
    // `Runtime::dismiss_popup` path.
    assert!(
        a.popup_done_depths().iter().all(|depth| *depth == 0),
        "a grabbing chain's popup_done is addressed to its root, not to the \
         nested level; got depths {:?}",
        a.popup_done_depths()
    );

    // The client still owns both proxies; destroying them in reverse order
    // after a popup_done must not be a protocol error.
    a.destroy_popup();
    a.destroy_popup();
    a.detach();
}

/// When a grabbing chain ends, keyboard focus goes back to the chain's
/// **parent**, not to whatever the dismissing click landed on.
///
/// Spec §2: "on destroy, focus returns to the parent, not the pointer
/// position." The click that dismisses a menu here lands on a *second*
/// window, so the compositor's own click-to-focus moves model focus to `b`
/// first; `restore_focus_after_popups` is what puts it back on `a`.
///
/// Mutation check: delete the `restore_focus_after_popups()` call from
/// `State::popup_destroyed` and the final assertion reports `b.app`.
#[test]
fn keyboard_focus_returns_to_the_parent_when_a_grabbing_chain_ends() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    assert!(a.wait_until(|c| c.last_configure().is_some()));
    let mut b = TestClient::map_toplevel(&comp.socket, "b.app", "b");
    assert!(b.wait_until(|c| c.last_configure().is_some()));

    let a_frame = comp
        .snapshot()
        .windows
        .iter()
        .find(|w| w.app_id == "a.app")
        .expect("a must be in the model")
        .geometry;
    let b_content = content_rect_of(&comp, "b.app");
    // A point on `b` that `a`'s frame does not cover. The compositor cascades
    // new windows by a fixed step, so this strip exists; assert it rather than
    // assume it, and say why if it ever stops existing.
    let on_b = (
        a_frame.x + a_frame.width + 4,
        b_content.y + b_content.height / 2,
    );
    assert!(
        b_content.contains(on_b.0, on_b.1) && !a_frame.contains(on_b.0, on_b.1),
        "{on_b:?} must be inside b's content {b_content:?} and outside a's \
         frame {a_frame:?} -- the window cascade no longer leaves a strip of \
         b uncovered, so this test needs a different outside point"
    );

    // Click into `a` to focus it and mint the grab serial. `b` cascades on
    // top of `a` and is large enough to cover `a`'s content center, so the
    // press has to land in the strip of `a` that `b`'s frame does not
    // cover -- the same reasoning `on_b` above uses in the other direction.
    let b_frame = comp
        .snapshot()
        .windows
        .iter()
        .find(|w| w.app_id == "b.app")
        .expect("b must be in the model")
        .geometry;
    let a_content = content_rect_of(&comp, "a.app");
    let on_a = (a_content.x + 4, a_content.y + a_content.height / 2);
    assert!(
        a_content.contains(on_a.0, on_a.1) && !b_frame.contains(on_a.0, on_a.1),
        "{on_a:?} must be inside a's content {a_content:?} and outside b's \
         frame {b_frame:?} -- the window cascade no longer leaves a strip of \
         a uncovered, so this test needs a different point to click into a"
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, on_a);
    assert!(
        wait_for_focus(&comp, "a.app", Duration::from_secs(5)),
        "clicking into a must focus it"
    );

    a.open_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(10, 10, 20, 20)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight)
            .grab(serial),
    );

    click_at(&comp, &mut vp, on_b);
    assert!(
        a.wait_until(|c| c.popup_done()),
        "the click on b never dismissed the chain"
    );
    // `popup_done` only *asks* the client to tear down; wlroots' own grab
    // does not forcibly free the `wlr_xdg_popup` (contract §1.6 -- it is not
    // this compositor's grab to force), so the destroy signal that drives
    // `restore_focus_after_popups` does not fire until the client actually
    // sends `xdg_popup.destroy`, exactly as a real client is required to do
    // the moment it receives `popup_done`. `a_grabbing_popup_chain_is_
    // dismissed_whole_by_a_click_outside_it` above takes the same two-step
    // shape (`wait_until(popup_done)` then `destroy_popup`); this test
    // reconciles the same way so the focus check below is observing real
    // destroy-driven restore rather than a race with an object that is
    // still alive server-side.
    a.destroy_popup();

    assert!(
        wait_for_focus(&comp, "a.app", Duration::from_secs(5)),
        "focus must return to the popup's parent, not follow the pointer to \
         b -- currently focused: {:?}",
        focused_app_id(&comp)
    );

    a.detach();
    b.detach();
}

/// A non-grabbing popup -- a tooltip, a non-modal popover -- never moves
/// keyboard focus, at either end of its life.
///
/// Focus rule 2, and contract deviation D3's reason for existing: rule 3's
/// restore must not fire for a chain that never took focus, or opening a
/// tooltip on an unfocused window would steal the keyboard when the tooltip
/// closed.
///
/// Mutation check: drop the `grabbing &&` guard in `State::record_popup` and
/// the closing assertion reports `a.app`.
#[test]
fn a_non_grabbing_popup_never_moves_keyboard_focus() {
    let comp = Compositor::spawn();
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    assert!(a.wait_until(|c| c.last_configure().is_some()));
    let mut b = TestClient::map_toplevel(&comp.socket, "b.app", "b");
    assert!(b.wait_until(|c| c.last_configure().is_some()));
    assert!(
        wait_for_focus(&comp, "b.app", Duration::from_secs(5)),
        "the most recently mapped window holds focus"
    );

    // `a` -- which is *not* focused -- opens a popup with no grab.
    a.open_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(10, 10, 20, 20)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
    );
    assert!(a.popup_configured().is_some(), "the popup never configured");
    assert!(
        !wait_for_focus(&comp, "a.app", Duration::from_millis(300)),
        "opening a non-grabbing popup must not move keyboard focus"
    );
    assert_eq!(focused_app_id(&comp).as_deref(), Some("b.app"));

    a.destroy_popup();
    assert!(
        !wait_for_focus(&comp, "a.app", Duration::from_millis(300)),
        "closing a non-grabbing popup must not move keyboard focus either"
    );
    assert_eq!(focused_app_id(&comp).as_deref(), Some("b.app"));

    a.detach();
    b.detach();
}

/// A **reactive** popup is re-placed when its parent moves.
///
/// The popup is anchored so that it overflows the bottom of the usable area
/// and has to slide: how far it slides is a pure function of where the parent
/// surface sits, so dragging the parent upward must change the configured `y`.
/// A non-reactive popup would keep the placement it was given, which is why
/// `reconstrain_popups` filters on the flag.
///
/// Mutation check: delete the `reconstrain_popups(PopupRoot::Window(id))` call
/// from `State::sync_window_to_scene` and the `wait_until` below times out --
/// the popup keeps its original `y` for the whole drag.
///
/// **Reconciliation (Task 10, P2).** Two departures from the plan's text,
/// both about *when* the move becomes observable rather than about what is
/// asserted. First, the assertion is made after the button comes back up:
/// the compositor commits an interactive move's geometry on release, not on
/// every intermediate motion (`State::handle_pointer_release`'s
/// `DragResult::Moved` arm is the only `set_geometry` call on this path), so
/// the reconfigure cannot be observed mid-drag. Second, `DRAG` is 20 rather
/// than 120, which is all the slide needs: the configured `y` moves by
/// exactly the drag distance (492 -> 512 here), and a shorter drag keeps the
/// pointer inside the parent for the whole gesture.
///
/// An earlier round of this task read the mid-drag silence as a `wlr` bug and
/// shipped the test `#[ignore]`d; it is not one. With the release in place the
/// second `wlr_xdg_popup_unconstrain_from_box` re-sends a genuinely different
/// configure, and the named mutation below has been run and does kill the
/// test with its own message.
#[test]
fn a_reactive_popup_is_reconfigured_when_its_parent_moves() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    assert!(a.wait_until(|c| c.last_configure().is_some()));

    let content = content_rect_of(&comp, "popup.app");
    let (ow, oh) = comp.output_size();

    const H: i32 = 200;
    const DRAG: i32 = 20;
    let ay = oh - content.y - 100;
    assert!(
        ay > H && content.y > DRAG,
        "this output ({ow}x{oh}, content at y = {}) leaves no room to drag \
         the parent upward and still overflow",
        content.y
    );

    a.open_popup(
        PopupSpec::new(64, H)
            .anchor_rect(0, ay, 1, 1)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight)
            .constraint(PopupConstraint::SlideY)
            .reactive(true),
    );
    let (_, before, _, _) = a
        .popup_configured()
        .expect("the reactive popup never configured");

    // Press and hold inside the parent, then drive an interactive move: the
    // button must still be down when `xdg_toplevel.move` arrives.
    let start = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let enters = a.pointer_enters();
    vp.motion_absolute(start.0 as f64, start.1 as f64, ow as u32, oh as u32);
    vp.frame();
    assert!(a.wait_until(|c| c.pointer_enters() > enters));
    let buttons = a.pointer_buttons().len();
    vp.button(BTN_LEFT, true);
    vp.frame();
    assert!(a.wait_until(|c| c.pointer_buttons()[buttons..].contains(&(BTN_LEFT, true))));
    let serial = a.last_pointer_serial().expect("the press minted a serial");

    a.request_move(serial);
    comp.settle();
    vp.motion_absolute(
        start.0 as f64,
        (start.1 - DRAG) as f64,
        ow as u32,
        oh as u32,
    );
    vp.frame();

    // The compositor commits an interactive move's geometry on release, not
    // on every intermediate motion event (`State::handle_pointer_release`'s
    // `DragResult::Moved` arm is the only `set_geometry` call on this path) --
    // so the reconfigure this test is after cannot be observed until the
    // button comes back up.
    vp.button(BTN_LEFT, false);
    vp.frame();
    comp.settle();

    assert!(
        a.wait_until(|c| c.popup_configured().map(|g| g.1) != Some(before)),
        "a reactive popup must be re-placed when its parent moves; it kept \
         y = {before}"
    );

    let moved = content_rect_of(&comp, "popup.app");
    assert!(
        moved.y < content.y,
        "the drag must actually have moved the parent up: {} -> {}",
        content.y,
        moved.y
    );
    let (_, after, _, ph) = a.popup_configured().expect("still configured");
    assert!(
        after + ph <= oh - moved.y,
        "the re-placed popup must still fit inside the usable area: \
         y = {after}, h = {ph}, bottom = {}",
        oh - moved.y
    );

    a.destroy_popup();
    a.detach();
}

/// A popup on a window the lock screen is covering receives no input at all
/// while the session is locked.
///
/// The isolation is the library's -- its hit test is rooted at the lock band
/// while locked, so a popup on a hidden window is unreachable by construction
/// (contract §1.5) -- and the compositor adds no second gate. This test is the
/// executable proof of that claim, with its own positive controls on both
/// sides of the lock so it cannot pass by the popup simply never having taken
/// input.
///
/// Mutation check: the guard lives in `wlr`'s `Runtime::leaf_surface_at`.
/// Deleting its lock branch makes the middle assertion fail. The two controls
/// are what make that mutation the *only* way this test can pass.
#[test]
fn a_popup_on_a_hidden_window_receives_no_input_while_the_session_is_locked() {
    let comp = Compositor::spawn();
    let mut vp = comp.pointer();
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    assert!(a.wait_until(|c| c.last_configure().is_some()));

    let content = content_rect_of(&comp, "popup.app");
    a.open_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(10, 10, 20, 20)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
    );
    let (px, py, pw, ph) = a.popup_configured().expect("the popup never configured");
    // The popup's centre, in output coordinates.
    let on_popup = (content.x + px + pw / 2, content.y + py + ph / 2);

    // Control 1: unlocked, the popup takes clicks.
    let buttons = a.pointer_buttons().len();
    click_at(&comp, &mut vp, on_popup);
    assert!(
        a.wait_until(|c| c.pointer_buttons().len() > buttons),
        "the popup never took a click even before the lock -- the rest of \
         this test would be vacuous"
    );

    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "session never reported locked");
    assert!(
        comp.session_locked(),
        "compositor is_session_locked() is false"
    );

    // The load-bearing assertion: nothing reaches the popup while locked.
    let buttons = a.pointer_buttons().len();
    click_at(&comp, &mut vp, on_popup);
    assert!(
        !a.wait_until_timeout(Duration::from_millis(300), |c| c.pointer_buttons().len()
            > buttons),
        "a popup behind the lock screen received a click"
    );

    // Control 2: unlocking restores it, so the silence above was the lock and
    // not the popup having quietly gone away.
    locker.unlock();
    assert!(!comp.session_locked(), "still locked after unlock");
    let buttons = a.pointer_buttons().len();
    click_at(&comp, &mut vp, on_popup);
    assert!(
        a.wait_until(|c| c.pointer_buttons().len() > buttons),
        "the popup did not take clicks again after unlocking"
    );

    a.destroy_popup();
    a.detach();
}

/// A popup chain comes down whole, deepest-first, whichever end tears it down
/// -- the **compositor** hiding the parent, or the parent's client dying.
///
/// Half 1 (the compositor end). Minimizing a window takes it off screen, and
/// `State::dismiss_popups_of_hidden_roots` closes the menus hanging off it:
/// the popup's scene subtree would otherwise merely go invisible while the
/// client still believed its menu was open. This is the only path in this
/// compositor that reaches `wlr::Runtime::dismiss_popup`, whose deepest-first
/// rule this half is what pins -- `xdg_popup.destroy` on a popup with live
/// children is an xdg-shell protocol error, so a shallow-first teardown is a
/// real bug, not a style preference. The `wlr` crate's own
/// `dismissal_is_deepest_first` (`runtime.rs`) is `#[ignore]`d and names
/// *this* test as its replacement, so these assertions are the whole of that
/// claim's backing.
///
/// **The dismissed count, not the event order, is what catches a shallow-first
/// dismissal**, and that is a fact about wlroots rather than a choice: it
/// frees a popup's children before the popup itself, so the two
/// `xdg_popup.popup_done` events reach the wire deepest-first however
/// `dismiss_popup` iterated (verified on the wire with `WAYLAND_DEBUG=1`
/// against a `.rev()`-less build). What a shallow-first caller loses is
/// *rows*: destroying the outer popup sweeps the inner one out of the
/// library's registry, so the next iteration misses and the call reports 1
/// instead of 2. Both are asserted below -- the order because a client
/// observing anything else would be seeing a protocol violation, the count
/// because it is the half that can actually fail.
///
/// Mutation checks for half 1, both run. `wlr`: drop the `.rev()` from
/// `Runtime::dismiss_popup` and `comp.popups_dismissed()` reports 1, not 2
/// (the depths are unchanged, per the paragraph above). `icedtea`: delete the
/// `dismiss_popups_of_hidden_roots()` call from `handle_command`'s `Minimize`
/// arm and no `popup_done` arrives at all.
///
/// Half 2 (the client end). A client that dies with a live popup chain takes
/// the whole chain down with it, and the compositor survives.
///
/// The client is dropped without destroying anything -- `wayland-client` 0.31
/// proxies send no destroy on drop, so this is a bare socket close, which is
/// the shape a crashed application has. wlroots then frees the parent's scene
/// tree, and every popup subtree hanging off it, recursively; a compositor
/// that also destroyed a popup's own tree would double-free here (contract
/// §1.5's rule, which `forget_toplevel`'s own doc in the `wlr` crate
/// explains).
///
/// Mutation checks, one per repo. `wlr`: reintroduce a
/// `wlr_scene_node_destroy` on the popup's tree in `forget_popup` and the
/// compositor aborts, so every assertion below times out. `icedtea`: delete
/// the `forget_popups_of_root` call from `State::forget_toplevel` and
/// `a_dying_root_prunes_every_popup_under_it` (state.rs's own unit test)
/// fails -- this e2e cannot see the model's popup map, which is exactly why
/// that unit test exists alongside it.
#[test]
fn destroying_a_parent_destroys_its_popup_chain_without_a_double_free() {
    let comp = Compositor::spawn();

    // --- Half 1: the compositor hides the parent -------------------------
    let mut hidden = TestClient::map_toplevel(&comp.socket, "hidden.app", "hidden");
    assert!(hidden.wait_until(|c| c.last_configure().is_some()));
    hidden.open_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(10, 10, 20, 20)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
    );
    hidden.open_popup_from_popup(
        PopupSpec::new(32, 24)
            .anchor_rect(5, 5, 10, 10)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
    );
    assert_eq!(hidden.popup_depth(), 2, "both levels mapped");
    assert!(
        hidden.popup_done_depths().is_empty(),
        "nothing has dismissed this chain yet"
    );

    let hidden_id = comp
        .snapshot()
        .windows
        .iter()
        .find(|w| w.app_id == "hidden.app")
        .expect("the parent must be in the model")
        .id;
    comp.send(icedtea_compositor::dbus::DbCommand::Minimize(
        hidden_id, true,
    ));

    assert!(
        hidden.wait_until(|c| c.popup_done_depths().len() == 2),
        "minimizing the parent did not dismiss its whole popup chain (got \
         popup_done for depths {:?})",
        hidden.popup_done_depths()
    );
    assert_eq!(
        hidden.popup_done_depths(),
        [1, 0],
        "the chain must reach the client deepest-first -- a shallow-first \
         destroy is an xdg-shell protocol error"
    );
    assert_eq!(
        comp.popups_dismissed(),
        2,
        "the compositor must have closed both levels; 1 means dismissal ran \
         shallow-first and lost the row it had already swept"
    );
    // The client still owns both proxies; destroying them topmost-first after
    // a popup_done must not be a protocol error.
    hidden.destroy_popup();
    hidden.destroy_popup();
    hidden.detach();
    assert!(wait_for_window_count(&comp, 0, Duration::from_secs(5)));

    // --- Half 2: the parent's client dies --------------------------------
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    assert!(a.wait_until(|c| c.last_configure().is_some()));

    a.open_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(10, 10, 20, 20)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
    );
    a.open_popup_from_popup(
        PopupSpec::new(32, 24)
            .anchor_rect(5, 5, 10, 10)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
    );
    assert_eq!(a.popup_depth(), 2);
    assert!(wait_for_window_count(&comp, 1, Duration::from_secs(5)));

    // No `detach`, no `destroy_popup`: the socket just closes.
    drop(a);

    assert!(
        wait_for_window_count(&comp, 0, Duration::from_secs(5)),
        "the compositor never dropped the dead client's window -- it is \
         wedged or gone"
    );

    // Still alive and still serving: a fresh client maps, opens its own popup,
    // and is configured.
    let mut b = TestClient::map_toplevel(&comp.socket, "after.app", "after");
    assert!(
        b.wait_until(|c| c.last_configure().is_some()),
        "the compositor no longer configures toplevels after the teardown"
    );
    b.open_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(10, 10, 20, 20)
            .anchor(PopupAnchor::BottomLeft)
            .gravity(PopupGravity::BottomRight),
    );
    assert_eq!(b.popup_configured(), Some((10, 30, 64, 48)));
    b.detach();
}

/// `KEY_A`.
const KEY_A: u32 = 30;
/// evdev `KEY_LEFTSHIFT`.
const KEY_LEFTSHIFT: u32 = 42;
/// evdev `KEY_RIGHT`.
const KEY_RIGHT: u32 = 106;
/// evdev `KEY_LEFTMETA`.
const KEY_LEFTMETA: u32 = 125;

/// A menu: small, below its parent's top-left corner, and grabbing.
fn menu(serial: u32) -> PopupSpec {
    PopupSpec::new(64, 48)
        .anchor_rect(10, 10, 20, 20)
        .anchor(PopupAnchor::BottomLeft)
        .gravity(PopupGravity::BottomRight)
        .grab(serial)
}

/// "The top most grabbing popup will always have keyboard focus", as
/// xdg-shell puts it, and it goes back down the chain as the chain closes.
///
/// wlroots' own popup grab only holds the focus where it is, on the parent;
/// moving it is up to the compositor.
#[test]
fn the_topmost_grabbing_popup_has_the_keyboard() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let mut vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    let content = content_rect_of(&comp, "popup.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));

    a.open_popup(menu(serial));
    assert!(
        a.wait_until(|c| c.popup_has_keyboard(0)),
        "the menu has no keyboard"
    );
    let before = a.key_events();
    vk.key_press(KEY_A);
    assert!(a.wait_until(|c| c.key_events() >= before + 2));
    assert!(a.popup_has_keyboard(0), "a key moved the focus");

    a.open_popup_from_popup(menu(serial));
    assert!(
        a.wait_until(|c| c.popup_has_keyboard(1)),
        "the submenu has no keyboard"
    );
    a.destroy_popup();
    assert!(
        a.wait_until(|c| c.popup_has_keyboard(0)),
        "the menu did not get the keyboard back from its submenu"
    );
    a.destroy_popup();
    assert!(
        a.wait_until(TestClient::toplevel_has_keyboard),
        "the window did not get the keyboard back from its menu"
    );
    a.detach();
}

/// A panel that takes no keyboard itself can still open a popup that does: a
/// search box, say. Typing goes there and not into the focused window, which
/// has the keyboard back once the popup is gone.
#[test]
fn a_panels_popup_borrows_the_keyboard_from_the_focused_window() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let mut vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));

    click_at(&comp, &mut vp, (40, 14));
    assert!(panel.wait_until(|p| p.pointer_buttons().len() == 2));
    let serial = panel.last_pointer_serial().expect("a click has a serial");
    panel.open_popup(menu(serial));
    assert!(
        panel.wait_until(|p| p.popup_has_keyboard()),
        "the panel's popup has no keyboard"
    );

    let before = a.key_events();
    vk.key_press(KEY_A);
    assert!(panel.wait_until(|p| p.key_events() == 2));
    assert!(
        !a.wait_until_timeout(Duration::from_millis(200), |c| c.key_events() > before),
        "what was typed into the popup reached the window behind it"
    );

    panel.destroy_popup();
    assert!(
        a.wait_until(TestClient::toplevel_has_keyboard),
        "the window did not get the keyboard back"
    );
    assert!(panel.wait_until(|p| !p.popup_has_keyboard()));
    assert!(!panel.panel_has_keyboard(), "the panel kept the keyboard");
    a.detach();
}

/// An input method's candidates go next to the caret in a popup's text field,
/// wherever the popup is in its window.
#[test]
fn input_method_candidates_follow_the_caret_into_a_popup() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut im = InputMethodClient::spawn(&comp.socket);
    let mut ti = TextInputClient::spawn(&comp.socket);
    assert!(ti.wait_until(|c| c.entered() >= 1));
    let window = comp.snapshot().windows[0].clone();
    let content = content_rect_of(&comp, &window.app_id);
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );

    let serial = mint_pointer_serial(&comp, &mut vp, ti.client(), inside);
    ti.client().open_popup(menu(serial));
    assert!(ti.client().wait_until(|c| c.popup_has_keyboard(0)));
    let (px, py, _, _) = ti.client().popup_configured().expect("a configured popup");
    ti.enable();
    ti.commit_with("q", 1, 1, (5, 6, 2, 16));
    assert!(im.wait_until(|s| s.activates() >= 1), "IME never activated");
    im.create_popup();

    let below_the_caret = (content.x + px + 5, content.y + py + 6 + 16);
    comp.wait_until_popup_position(|at| at == Some(below_the_caret));
    assert_eq!(comp.input_popup_position(), Some(below_the_caret));

    // A shadow around the popup moves its surface, and the caret with it, up
    // and left by as much; one around the window makes no difference. The caret
    // is told anew to have the candidates placed again.
    ti.client()
        .set_margins((4, (content.width, content.height)), (8, (64, 48)));
    ti.commit_with("q", 1, 1, (7, 6, 2, 16));
    let below_the_caret = (below_the_caret.0 + 2 - 8, below_the_caret.1 - 8);
    comp.wait_until_popup_position(|at| at == Some(below_the_caret));
    assert_eq!(comp.input_popup_position(), Some(below_the_caret));
}

/// So they do when that is all that moves: a panel at the bottom that grows has its field further
/// up, and at the same place in the panel, of which nobody is told anything. And they stay on
/// screen, and off the text, as there are more of them.
// Mutation checks: place them only as the program or the input method says something; go by the
// size that they had at first.
#[test]
fn input_method_candidates_follow_a_field_that_moves_with_its_panel() {
    const CARET: (i32, i32, i32, i32) = (10, 20, 2, 16);
    let comp = Compositor::spawn();
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut im = InputMethodClient::spawn(&comp.socket);
    let mut panel = LayerPanelClient::map_for(&comp.socket, "panel");
    assert!(panel.wait_until(LayerPanelClient::panel_has_keyboard));
    panel.write_at(CARET);
    assert!(im.wait_until(|s| s.activates() >= 1), "IME never activated");
    im.create_popup();
    let (_, bottom) = comp.output_size();
    let is_at = |place| {
        comp.wait_until_popup_position(|at| at == Some(place));
        assert_eq!(comp.input_popup_position(), Some(place));
    };
    is_at((10, bottom - 200 + 36));

    panel.set_height(300);
    is_at((10, bottom - 300 + 36));
    im.set_popup_size(120, 280);
    is_at((10, bottom - 300 + 20 - 280));
    im.set_popup_size(120, 80);
    is_at((10, bottom - 300 + 36));
}

/// While a window holds back the shortcuts, a popup of something else has them work: what is
/// typed goes to that one. A menu of the window itself leaves them held back.
// Mutation checks: go by the focused window alone; let no popup leave them held back.
#[test]
fn an_inhibitor_does_not_count_while_a_popup_of_something_else_has_the_keyboard() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    let mut holder = ShortcutsInhibitClient::spawn(&comp.socket);
    let has = |inhibited: bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while comp.snapshot().shortcuts_inhibited != inhibited {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    };
    assert!(
        holder
            .window()
            .wait_until(TestClient::toplevel_has_keyboard)
    );
    holder.inhibit();
    assert!(has(true));

    click_at(&comp, &mut vp, (40, 14));
    assert!(panel.wait_until(|p| p.pointer_buttons().len() == 2));
    let serial = panel.last_pointer_serial().expect("a click has a serial");
    panel.open_popup(menu(serial));
    assert!(panel.wait_until(|p| p.popup_has_keyboard()));
    assert!(has(false), "the keys are the popup's");
    panel.destroy_popup();
    assert!(has(true), "and the window's again");

    let content = content_rect_of(&comp, "icedtea-harness-shortcuts-inhibit");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let window = holder.window();
    let serial = mint_pointer_serial(&comp, &mut vp, window, inside);
    window.open_popup(menu(serial));
    assert!(window.wait_until(|c| c.popup_has_keyboard(0)));
    std::thread::sleep(Duration::from_millis(100));
    assert!(comp.snapshot().shortcuts_inhibited, "it is its own menu");
    window.destroy_popup();
}

/// A popup that asked for no grab, a tooltip say, leaves the keyboard alone,
/// also when it hangs off one that did.
#[test]
fn a_popup_without_a_grab_gets_no_keyboard() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    // Without one the seat has no keyboard to give.
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    let content = content_rect_of(&comp, "popup.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    let tooltip = PopupSpec {
        grab: None,
        ..menu(serial)
    };
    let brief = Duration::from_millis(200);
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));

    a.open_popup(tooltip);
    assert!(!a.wait_until_timeout(brief, |c| !c.toplevel_has_keyboard()));
    a.destroy_popup();

    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
    a.open_popup_from_popup(tooltip);
    assert!(!a.wait_until_timeout(brief, |c| !c.popup_has_keyboard(0)));
    a.destroy_popup();
    a.destroy_popup();
    a.detach();
}

/// Locking the session takes the keyboard away from an open menu. A password
/// typed at the lock screen must not go to the application behind it.
#[test]
fn locking_takes_the_keyboard_from_an_open_menu() {
    let comp = Compositor::spawn();
    let mut vp = comp.pointer();
    let mut vk = comp.keyboard();
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    let content = content_rect_of(&comp, "popup.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));

    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "the session never locked");
    let before = a.key_events();
    vk.key_press(KEY_A);
    assert!(
        !a.wait_until_timeout(Duration::from_millis(300), |c| c.key_events() > before),
        "a key typed at the lock screen reached the application behind it"
    );
    assert_eq!(locker.key_events(), 2, "the lock screen got no key");
    assert!(
        a.wait_until(|c| c.popup_done()),
        "the menu was not told that it is over"
    );

    a.destroy_popup();
    locker.unlock();
    assert!(
        a.wait_until(TestClient::toplevel_has_keyboard),
        "the window did not get the keyboard back after the lock"
    );
    a.detach();
}

/// A launcher opened over a menu gets the keyboard: the menu closes, and its
/// window does not take the keyboard back. Nor does locking the session, which
/// returns it when it is unlocked.
#[test]
fn a_launcher_takes_the_keyboard_from_a_menu_and_has_it_back_after_a_lock() {
    let comp = Compositor::spawn();
    let mut vp = comp.pointer();
    let _vk = comp.keyboard();
    let mut launcher = TestClient::map_layer_panel(&comp.socket, 28);
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    let content = content_rect_of(&comp, "popup.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));

    launcher.set_takes_keyboard(true);
    assert!(
        launcher.wait_until(|l| l.panel_has_keyboard()),
        "the launcher has no keyboard"
    );
    assert!(a.wait_until(|c| c.popup_done()), "the menu stayed open");
    a.destroy_popup();
    let brief = Duration::from_millis(200);
    assert!(!a.wait_until_timeout(brief, TestClient::toplevel_has_keyboard));

    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "the session never locked");
    assert!(launcher.wait_until(|l| !l.panel_has_keyboard()));
    locker.unlock();
    assert!(
        launcher.wait_until(|l| l.panel_has_keyboard()),
        "the launcher did not get the keyboard back after the lock"
    );

    launcher.set_takes_keyboard(false);
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));
    a.detach();
}

/// An input method that has grabbed the keyboard sees no key typed at the lock
/// screen, and has its grab again afterwards.
#[test]
fn an_input_method_does_not_see_what_is_typed_at_the_lock_screen() {
    let comp = Compositor::spawn();
    let mut vk = comp.keyboard();
    let mut im = InputMethodClient::spawn(&comp.socket);
    let mut ti = TextInputClient::spawn(&comp.socket);
    assert!(ti.wait_until(|c| c.entered() >= 1));
    im.grab_keyboard();
    // The two connections race, so keep pressing until the grab is up.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while im.grab_key_events() == 0 {
        assert!(std::time::Instant::now() < deadline, "no keyboard grab");
        vk.key_press(KEY_A);
        vk.pump();
        im.pump();
    }

    vk.key_down(KEY_LEFTSHIFT);
    assert!(im.wait_until(|im| im.grab_held() == (&[KEY_LEFTSHIFT], 1)));

    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "the session never locked");
    vk.key_up(KEY_LEFTSHIFT);
    vk.pump();
    assert!(
        im.wait_until(|im| im.grab_held() == (&[], 0)),
        "the input method takes Shift to be down still"
    );
    let before = im.grab_key_events();
    vk.key_press(KEY_A);
    vk.pump();
    assert_eq!(locker.key_events(), 3, "the lock screen got no key");
    im.pump();
    assert_eq!(im.grab_key_events(), before, "the input method read a key");
    vk.key_down(KEY_LEFTSHIFT);
    vk.pump();
    im.regrab_keyboard();
    im.pump();
    assert_eq!(im.grab_held(), (&[][..], 0), "a new grab tells of Shift");
    vk.key_up(KEY_LEFTSHIFT);
    vk.pump();

    locker.unlock();
    vk.key_press(KEY_A);
    assert!(im.wait_until(|im| im.grab_key_events() > before));
}

/// A button held down when the session locks does not keep the pointer on the
/// window it was pressed in.
#[test]
fn locking_takes_the_pointer_from_a_window_with_a_button_held() {
    let comp = Compositor::spawn();
    let mut vp = comp.pointer();
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    let content = content_rect_of(&comp, "popup.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    vp.button(BTN_LEFT, true);
    vp.frame();
    assert!(a.wait_until(|c| c.pointer_buttons().len() == 3));

    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "the session never locked");
    assert!(a.wait_until(|c| c.pointer_leaves() > 0), "no leave");
    let moves = a.pointer_motions().len();
    let (ow, oh) = comp.output_size();
    for step in 1..5 {
        let (x, y) = (f64::from(inside.0 + step), f64::from(inside.1));
        vp.motion_absolute(x, y, ow as u32, oh as u32);
        vp.frame();
    }
    vp.button(BTN_LEFT, false);
    vp.frame();
    let brief = Duration::from_millis(200);
    assert!(
        !a.wait_until_timeout(brief, |c| {
            c.pointer_motions().len() > moves || c.pointer_buttons().len() > 3
        }),
        "the window went on seeing the pointer"
    );
    a.detach();
}

/// A window has the keyboard back as soon as its menu has no use for it: when
/// it closes under a tooltip that stays, when it is only taken off screen, and
/// when a click elsewhere ends its grab and its client is slow to close it.
#[test]
fn a_window_has_the_keyboard_back_without_all_its_popups_closing() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let mut vk = VirtualKeyboardClient::spawn(&comp.socket);
    let _panel = TestClient::map_layer_panel(&comp.socket, 28);
    let mut a = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    let content = content_rect_of(&comp, "popup.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(PopupSpec::new(32, 16).anchor_rect(100, 10, 20, 20));

    a.open_popup_from_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(1)));
    a.destroy_popup();
    assert!(
        a.wait_until(TestClient::toplevel_has_keyboard),
        "a tooltip kept the window from getting the keyboard back"
    );

    a.open_popup_from_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(1)));
    a.unmap_popup();
    vk.key_press(KEY_A);
    assert!(
        a.wait_until(TestClient::toplevel_has_keyboard),
        "a menu that is off screen kept the keyboard"
    );
    a.destroy_popup();
    a.destroy_popup();

    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
    click_at(&comp, &mut vp, (40, 14));
    assert!(a.wait_until(|c| c.popup_done()));
    vk.key_press(KEY_A);
    assert!(
        a.wait_until(TestClient::toplevel_has_keyboard),
        "a dismissed menu went on getting the keys"
    );
    a.destroy_popup();
    a.detach();
}

/// A launcher that is open has the keyboard back when a panel's popup closes.
#[test]
fn a_launcher_has_the_keyboard_back_after_a_panels_popup() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    let mut launcher = TestClient::map_layer_panel(&comp.socket, 28);
    launcher.set_takes_keyboard(true);
    assert!(launcher.wait_until(|l| l.panel_has_keyboard()));

    click_at(&comp, &mut vp, (40, 14));
    assert!(panel.wait_until(|p| p.pointer_buttons().len() == 2));
    let serial = panel.last_pointer_serial().expect("a click has a serial");
    panel.open_popup(menu(serial));
    assert!(panel.wait_until(|p| p.popup_has_keyboard()));
    assert!(launcher.wait_until(|l| !l.panel_has_keyboard()));
    panel.destroy_popup();
    assert!(
        launcher.wait_until(|l| l.panel_has_keyboard()),
        "the launcher did not get the keyboard back"
    );
}

/// Nor one that takes the keyboard only on demand, which comes up meanwhile.
#[test]
fn a_launcher_keeps_the_keyboard_from_what_comes_up_during_its_menu() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut note = TestClient::map_layer_panel(&comp.socket, 28);
    let mut launcher = TestClient::map_layer_panel(&comp.socket, 28);
    launcher.set_takes_keyboard(true);
    assert!(launcher.wait_until(|l| l.panel_has_keyboard()));
    note.set_takes_keyboard_on_demand();
    note.unmap();
    click_at(&comp, &mut vp, (40, 14));
    assert!(launcher.wait_until(|l| l.pointer_buttons().len() == 2));
    let serial = launcher
        .last_pointer_serial()
        .expect("a click has a serial");
    launcher.open_popup(menu(serial));
    assert!(launcher.wait_until(|l| l.popup_has_keyboard()));

    assert!(note.remap());
    note.pump();
    launcher.destroy_popup();
    assert!(
        launcher.wait_until(|l| l.panel_has_keyboard()),
        "the launcher did not get the keyboard back"
    );
    note.pump();
    assert!(!note.panel_has_keyboard());
}

/// What has the keyboard as a window opens.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Holder {
    Menu,
    Launcher,
    LockScreen,
    Fullscreen,
}

/// A window that is shown again takes the keyboard from what a new one takes it from, and from
/// nothing else.
// Mutation checks: focus it on the seat whatever has the keyboard; do not keep it back behind the
// lock.
#[test]
fn a_window_that_is_shown_again_takes_the_keyboard_as_a_new_one() {
    use Holder::{Fullscreen, Launcher, LockScreen, Menu};
    for holder in [Menu, Launcher, LockScreen, Fullscreen] {
        let [new, again] = [false, true].map(|is_shown_again| {
            let what = format!("{holder:?}, shown again: {is_shown_again}");
            let comp = Compositor::spawn();
            let mut vp = comp.pointer();
            let _vk = comp.keyboard();
            let hidden = is_shown_again.then(|| {
                let mut hidden = TestClient::map_toplevel(&comp.socket, "it.app", "it");
                comp.settle();
                hidden.pump();
                hidden.unmap();
                comp.settle();
                hidden
            });
            let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
            assert!(a.wait_until(TestClient::toplevel_has_keyboard), "{what}");
            let content = content_rect_of(&comp, "a.app");
            let mut launcher = None;
            let mut locker = None;
            match holder {
                Menu => {
                    let inside = (content.x + 100, content.y + 100);
                    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
                    a.open_popup(menu(serial));
                    assert!(a.wait_until(|c| c.popup_has_keyboard(0)), "{what}");
                }
                Launcher => {
                    let mut it = TestClient::map_layer_panel(&comp.socket, 28);
                    it.set_takes_keyboard(true);
                    assert!(it.wait_until(|l| l.panel_has_keyboard()), "{what}");
                    launcher = Some(it);
                }
                LockScreen => {
                    let mut it = SessionLockClient::spawn(&comp.socket);
                    it.lock();
                    assert!(it.wait_locked(), "{what}");
                    locker = Some(it);
                }
                Fullscreen => {
                    a.request_fullscreen(true);
                    assert!(a.wait_until(|c| c.last_configure() == Some((1280, 720))));
                }
            }
            let mut it = match hidden {
                Some(mut hidden) => {
                    hidden.remap();
                    hidden
                }
                None => TestClient::map_toplevel(&comp.socket, "it.app", "it"),
            };
            comp.settle();
            it.pump();
            a.pump();
            let during = (it.toplevel_has_keyboard(), a.popup_has_keyboard(0));
            if let Some(launcher) = &mut launcher {
                launcher.pump();
                assert!(launcher.panel_has_keyboard(), "{what}");
                launcher.set_takes_keyboard(false);
            }
            if let Some(locker) = &mut locker {
                locker.unlock();
            }
            if holder == Menu {
                a.destroy_popup();
            }
            comp.settle();
            it.pump();
            a.pump();
            let after = (it.toplevel_has_keyboard(), a.toplevel_has_keyboard());
            it.detach();
            a.detach();
            (during, after)
        });
        assert_eq!(again, new, "{holder:?}");
        assert_eq!(again.0.0, holder == Fullscreen, "{holder:?}: {again:?}");
        let is_kept_back = holder == LockScreen;
        assert_eq!(again.1, (!is_kept_back, is_kept_back), "{holder:?}");
    }
}

/// The window that has the focus gets the keyboard back from the menu of one
/// that goes away, or off screen.
#[test]
fn the_focused_window_has_the_keyboard_after_a_menu_whose_window_goes() {
    for destroy in [true, false] {
        let comp = Compositor::spawn();
        let mut vp = VirtualPointerClient::spawn(&comp.socket);
        let _vk = VirtualKeyboardClient::spawn(&comp.socket);
        let mut b = TestClient::map_toplevel(&comp.socket, "b.app", "b");
        let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
        let windows = comp.snapshot().windows;
        let b_id = windows.iter().find(|w| w.app_id == "b.app").expect("b").id;
        let content = content_rect_of(&comp, "a.app");
        let inside = (
            content.x + content.width / 2,
            content.y + content.height / 2,
        );
        let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
        a.open_popup(menu(serial));
        assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
        comp.send(icedtea_compositor::dbus::DbCommand::Focus(b_id));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let b_focused = |comp: &Compositor| {
            let windows = comp.snapshot().windows;
            windows.iter().any(|w| w.id == b_id && w.focused)
        };
        while !b_focused(&comp) {
            assert!(std::time::Instant::now() < deadline, "b is not focused");
            std::thread::sleep(Duration::from_millis(20));
        }
        if destroy {
            a.destroy_toplevel();
        } else {
            a.unmap();
        }
        assert!(
            b.wait_until(TestClient::toplevel_has_keyboard),
            "the keyboard is on nothing (destroyed: {destroy})"
        );
        b.detach();
    }
}

/// What changed about an unfocused window behind the lock screen shows when
/// it comes off.
///
/// Mutation check: sync only the focused window in `session_lock_changed` and
/// the title bar keeps its old title.
#[test]
fn an_unlock_redraws_every_title_bar() {
    let comp = Compositor::spawn();
    let mut a = TestClient::map_decorated_toplevel(&comp.socket, "a.app", "");
    let at = comp.snapshot().windows[0].geometry;
    let _b = TestClient::map_toplevel(&comp.socket, "b.app", "b");
    let mut screen = ScreencopyClient::spawn(&comp.socket);
    // Where the title starts, right of any icon, which `b` leaves clear.
    let mut title = || {
        let frame = screen.capture();
        let rows = at.y + 2..at.y + 22;
        rows.flat_map(|y| (at.x + 28..at.x + 68).map(move |x| (x, y)))
            .map(|(x, y)| frame.rgb(x as usize, y as usize))
            .collect::<Vec<_>>()
    };
    comp.settle();
    let before = title();
    assert!(before.iter().all(|px| *px == before[0]), "nothing there");

    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "the session is not locked");
    a.set_title("MMMM");
    comp.wait_event(|e| {
        matches!(e, Event::WindowUpdated { update, .. }
            if update.title.as_deref() == Some("MMMM"))
    });
    locker.unlock();
    comp.settle();
    assert!(!comp.session_locked());
    assert_ne!(title(), before, "the title came while locked");
}

/// A window that unmapped is not to be configured until its client commits to
/// it again (wlroots aborts on it), whatever happens to it or around it: here
/// its own state, every window's (a workspace switch, a reload) and an unlock.
///
/// Mutation check: drop the `mapped` test from `State::sync_window_to_scene`
/// and the compositor is gone at the first step.
#[test]
fn nothing_configures_an_unmapped_window() {
    use icedtea_compositor::dbus::DbCommand;
    let comp = Compositor::spawn();
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let id = comp.snapshot().windows[0].id;
    a.open_popup(
        PopupSpec::new(64, 48)
            .anchor_rect(10, 10, 20, 20)
            .reactive(true),
    );
    a.unmap();
    // The calls for it are of no use by now. Its client's still are.
    a.request_maximize(true);
    a.request_fullscreen(true);
    a.request_fullscreen(false);
    comp.wait_event(|e| matches!(e, Event::WindowClosed(closed) if *closed == id));
    for command in [
        DbCommand::Maximize(id, true),
        DbCommand::Fullscreen(id, true),
        DbCommand::Fullscreen(id, false),
        DbCommand::Minimize(id, true),
        DbCommand::Focus(id),
        DbCommand::MoveToWorkspace(id, 1),
        DbCommand::SetWorkspace(1),
        DbCommand::ReloadConfig,
    ] {
        let what = format!("{command:?}");
        comp.send(command);
        comp.settle();
        assert_eq!(comp.snapshot().windows, [], "after {what}");
    }
    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "the session is not locked");
    locker.unlock();
    comp.settle();
    assert_eq!(comp.snapshot().windows, [], "after an unlock");
    a.detach();
}

/// A client that nobody did anything in cannot take the keyboard from the one
/// being typed in by opening a menu: wlroots lets it have the grab.
#[test]
fn an_uninvited_popup_does_not_get_the_keyboard() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let mut vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut thief = TestClient::map_toplevel(&comp.socket, "thief.app", "thief");
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));
    vk.key_press(KEY_A);
    assert!(a.wait_until(|c| c.key_events() == 2));

    thief.open_popup(menu(1));
    vk.key_press(KEY_A);
    assert!(
        a.wait_until(|c| c.key_events() == 4),
        "the window typed in lost its keys"
    );
    assert!(!thief.popup_has_keyboard(0));
    assert!(
        thief.wait_until(|c| c.popup_done()),
        "a popup that may not have a grab stays open"
    );

    // Nor does its window, once the popup is over.
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    click_at(&comp, &mut vp, inside);
    vk.key_press(KEY_A);
    assert!(a.wait_until(|c| c.key_events() == 6));
    thief.destroy_popup();
    vk.key_press(KEY_A);
    assert!(a.wait_until(|c| c.key_events() == 8));
    assert_eq!(focused_app_id(&comp).as_deref(), Some("a.app"));
    thief.detach();
    a.detach();
}

/// Not even when nothing else has the keyboard.
#[test]
fn an_uninvited_popup_does_not_get_a_keyboard_nobody_has() {
    let comp = Compositor::spawn();
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    panel.open_popup(menu(1));
    assert!(panel.wait_until(|p| p.popup_done()));
    assert!(!panel.popup_has_keyboard());
}

/// It does not keep another client's menus from the keyboard either.
#[test]
fn a_menu_gets_the_keyboard_back_in_spite_of_an_uninvited_popup() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut thief = TestClient::map_toplevel(&comp.socket, "thief.app", "thief");
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));
    a.open_popup_from_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(1)));

    thief.open_popup(menu(1));
    assert!(thief.wait_until(|c| c.popup_done()));
    a.destroy_popup();
    assert!(
        a.wait_until(|c| c.popup_has_keyboard(0)),
        "the menu did not get the keyboard back from its submenu"
    );
    thief.detach();
    a.detach();
}

/// Sliding from one menu of a panel to the next opens that without a click.
#[test]
fn a_panels_next_menu_gets_the_keyboard_without_a_click() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));
    click_at(&comp, &mut vp, (40, 14));
    assert!(panel.wait_until(|p| p.pointer_buttons().len() == 2));
    let serial = panel.last_pointer_serial().expect("a click has a serial");
    for _ in 0..3 {
        panel.open_popup(menu(serial));
        assert!(panel.wait_until(|p| p.popup_has_keyboard()));
        panel.destroy_popup();
        assert!(a.wait_until(TestClient::toplevel_has_keyboard));
        assert!(panel.wait_until(|p| !p.popup_has_keyboard()));
    }
    a.detach();
}

/// A client can keep its menu and show it again.
#[test]
fn a_menu_that_is_shown_again_gets_the_keyboard_again() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
    a.unmap_popup();
    let serial = mint_pointer_serial_again(&mut vp, &mut a);
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));
    a.remap_popup(serial);
    assert!(
        a.wait_until(|c| c.popup_has_keyboard(0)),
        "the menu has no keyboard the second time"
    );
    a.destroy_popup();
    a.detach();
}

/// After a lock the window under the pointer has it, without it having moved.
#[test]
fn a_window_has_the_pointer_back_after_a_lock_without_a_move() {
    let comp = Compositor::spawn();
    let mut vp = comp.pointer();
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    let (enters, leaves) = (a.pointer_enters(), a.pointer_leaves());

    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "the session never locked");
    assert!(a.wait_until(|c| c.pointer_leaves() > leaves));
    vp.button(BTN_LEFT, true);
    vp.frame();
    vp.button(BTN_LEFT, false);
    vp.frame();
    vp.pump();
    assert_eq!(locker.pointer_buttons(), 2, "the lock screen got no click");
    locker.unlock();
    assert!(
        a.wait_until(|c| c.pointer_enters() > enters),
        "the window under the pointer does not have it"
    );
    a.detach();
}

/// Who pressed a key decides who sees its release: one pressed at the lock
/// screen is not the input method's, nor is it held for ever in the window.
#[test]
fn a_key_held_through_an_unlock_is_released_in_the_window() {
    let comp = Compositor::spawn();
    let mut vk = comp.keyboard();
    let mut im = InputMethodClient::spawn(&comp.socket);
    let mut ti = TextInputClient::spawn(&comp.socket);
    assert!(ti.wait_until(|c| c.entered() >= 1));
    im.grab_keyboard();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while im.grab_key_events() == 0 {
        assert!(std::time::Instant::now() < deadline, "no keyboard grab");
        vk.key_press(KEY_A);
        vk.pump();
        im.pump();
    }
    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "the session never locked");
    vk.key_down(KEY_A);
    vk.pump();
    assert_eq!(locker.key_events(), 1);
    locker.unlock();
    assert!(ti.client().wait_until(TestClient::toplevel_has_keyboard));
    im.pump();
    let (composed, typed) = (im.grab_key_events(), ti.client().key_events());
    vk.key_up(KEY_A);
    assert!(
        ti.client().wait_until(|c| c.key_events() == typed + 1),
        "the window takes the key to be down still"
    );
    im.pump();
    assert_eq!(im.grab_key_events(), composed);
}

/// Nor does a menu get in the way of the lock screen: the first input ends it.
#[test]
fn a_popup_opened_while_locked_is_closed() {
    let comp = Compositor::spawn();
    let mut vp = comp.pointer();
    let mut vk = comp.keyboard();
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "the session never locked");

    a.open_popup(menu(1));
    click_at(&comp, &mut vp, (200, 200));
    assert!(
        a.wait_until(|c| c.popup_done()),
        "the menu has its grab yet"
    );
    assert_eq!(
        locker.pointer_buttons(),
        2,
        "the click was not the locker's"
    );
    vk.key_press(KEY_A);
    vk.pump();
    assert_eq!(locker.key_events(), 2);
    a.detach();
}

/// Not even without any input, as when a fingerprint unlocks.
#[test]
fn a_popup_opened_while_locked_does_not_keep_the_keyboard_after() {
    let comp = Compositor::spawn();
    let _vk = comp.keyboard();
    let mut thief = TestClient::map_toplevel(&comp.socket, "thief.app", "thief");
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "the session never locked");
    assert!(a.wait_until(|c| !c.toplevel_has_keyboard()));

    thief.open_popup(menu(1));
    locker.unlock();
    assert!(
        a.wait_until(TestClient::toplevel_has_keyboard),
        "the window did not get the keyboard back after the lock"
    );
    thief.detach();
    a.detach();
}

/// A game that had the pointer locked has it again after the session was,
/// without a click.
#[test]
fn a_locked_pointer_works_again_after_a_session_lock() {
    let comp = Compositor::spawn();
    let mut vp = comp.pointer();
    let mut game = PointerConstraintsClient::spawn(&comp.socket);
    let content = content_rect_of(&comp, "icedtea-harness-pointer-constraints");
    let (x, y) = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let (ow, oh) = comp.output_size();
    vp.motion_absolute(f64::from(x), f64::from(y), ow as u32, oh as u32);
    vp.frame();
    vp.pump();
    game.pump();
    game.lock_pointer();
    game.pump();
    let moves = |vp: &mut VirtualPointerClient, game: &mut PointerConstraintsClient| {
        let before = game.relative_motion_events();
        for _ in 0..3 {
            vp.motion(3.0, 3.0);
            vp.frame();
            vp.pump();
            game.pump();
        }
        game.relative_motion_events() - before
    };
    assert_eq!(moves(&mut vp, &mut game), 3);

    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "the session never locked");
    assert_eq!(moves(&mut vp, &mut game), 0, "it sees the lock screen's");
    locker.unlock();
    moves(&mut vp, &mut game);
    assert_eq!(moves(&mut vp, &mut game), 3, "the pointer is dead");
}

/// Locking ends a drag for its source too, and takes touch points from the
/// window they are on.
#[test]
fn locking_cancels_drags_and_touches() {
    let comp = Compositor::spawn();
    let mut vp = comp.pointer();
    let mut source = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    let content = content_rect_of(&comp, "popup.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    mint_pointer_serial(&comp, &mut vp, &mut source, inside);
    let buttons = source.pointer_buttons().len();
    vp.button(BTN_LEFT, true);
    vp.frame();
    assert!(source.wait_until(|c| c.pointer_buttons().len() > buttons));
    let serial = source.last_pointer_serial().expect("pressed");
    source.start_drag_text("text/plain", b"dragged", serial);
    source.pump();
    assert_eq!(source.source_cancels(), 0);

    let mut touched = TouchClient::spawn(&comp.socket, "touch.app", "touch");
    let touch = content_rect_of(&comp, "touch.app");
    let at = (f64::from(touch.x + 20), f64::from(touch.y + 20));
    comp.inject_touch_down(at.0, at.1, 1, 0).expect("a touch");
    assert!(touched.wait_until(|c| c.touch_downs().len() == 1));

    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(locker.wait_locked(), "the session never locked");
    assert!(
        source.wait_until(|c| c.source_cancels() == 1),
        "the source takes the drag to be going on"
    );
    assert!(touched.wait_until(|c| c.touch_cancels() == 1));
    source.start_drag_text("text/plain", b"late", serial);
    assert!(
        source.wait_until(|c| c.source_cancels() == 2),
        "the source of a drag that came too late waits for its end"
    );
    let moves = touched.touch_motions().len();
    comp.inject_touch_motion(at.0 + 9.0, at.1 + 9.0, 1, 10);
    touched.pump();
    assert_eq!(touched.touch_motions().len(), moves);
    comp.inject_touch_up(1, 20);
    source.detach();
}

/// A window that goes with its menu open leaves the keyboard to the next one.
#[test]
fn closing_a_window_under_its_menu_hands_the_keyboard_on() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut b = TestClient::map_toplevel(&comp.socket, "b.app", "b");
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
    assert!(b.wait_until(|c| !c.toplevel_has_keyboard()));
    a.destroy_toplevel();
    assert!(
        b.wait_until(TestClient::toplevel_has_keyboard),
        "the keyboard went with the window"
    );
    b.detach();
}

/// A notification that can take keys does not close the menu that is open.
#[test]
fn a_layer_that_takes_keys_on_demand_waits_for_the_menu_to_close() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut note = TestClient::map_layer_panel(&comp.socket, 28);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));

    note.set_takes_keyboard_on_demand();
    note.pump();
    let brief = Duration::from_millis(200);
    assert!(
        !a.wait_until_timeout(brief, |c| c.popup_done()),
        "the menu was closed"
    );
    assert!(a.popup_has_keyboard(0));
    a.destroy_popup();
    assert!(note.wait_until(|p| p.panel_has_keyboard()));
    a.detach();
}

/// A panel that asks for the keyboard as it opens its menu keeps the menu, and
/// has the keyboard after it.
#[test]
fn a_panel_can_ask_for_the_keyboard_with_its_own_menu_open() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    click_at(&comp, &mut vp, (40, 14));
    assert!(panel.wait_until(|p| p.pointer_buttons().len() == 2));
    let serial = panel.last_pointer_serial().expect("a click has a serial");
    panel.open_popup(menu(serial));
    assert!(panel.wait_until(|p| p.popup_has_keyboard()));

    panel.set_takes_keyboard(true);
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(50));
        panel.pump();
        assert!(!panel.popup_done(), "the panel's own menu was closed");
    }
    assert!(panel.popup_has_keyboard());
    panel.destroy_popup();
    assert!(panel.wait_until(|p| p.panel_has_keyboard()));
}

/// A client that is slow to close a dismissed menu does not keep the keyboard
/// from the window of the next one.
#[test]
fn a_dismissed_menu_that_stays_open_does_not_count_for_the_next() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let mut vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let mut b = TestClient::map_toplevel(&comp.socket, "b.app", "b");
    let a_at = content_rect_of(&comp, "a.app");
    let b_at = content_rect_of(&comp, "b.app");
    let in_a = (a_at.x + 5, a_at.y + 5);
    let in_b = (b_at.x + b_at.width - 5, b_at.y + b_at.height - 5);
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, in_a);
    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
    click_at(&comp, &mut vp, in_b);
    assert!(a.wait_until(|c| c.popup_done()));
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));
    click_at(&comp, &mut vp, in_b);
    assert!(b.wait_until(TestClient::toplevel_has_keyboard));

    let serial = mint_pointer_serial_again(&mut vp, &mut b);
    b.open_popup(menu(serial));
    assert!(b.wait_until(|c| c.popup_has_keyboard(0)));
    b.destroy_popup();
    let before = b.key_events();
    vk.key_press(KEY_A);
    assert!(
        b.wait_until(|c| c.key_events() == before + 2),
        "the dismissed menu keeps the keyboard"
    );
    assert!(b.toplevel_has_keyboard());
    a.detach();
    b.detach();
}

/// A click in a popup is not one on the window that is behind it.
#[test]
fn a_click_in_a_panels_popup_does_not_focus_the_window_behind_it() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    let mut behind = TestClient::map_toplevel(&comp.socket, "behind.app", "behind");
    behind.request_maximize(true);
    assert!(behind.wait_until(|c| c.last_configure().is_some_and(|(w, _)| w > 1000)));
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));

    click_at(&comp, &mut vp, (40, 14));
    assert!(panel.wait_until(|p| p.pointer_buttons().len() == 2));
    assert_eq!(focused_app_id(&comp).as_deref(), Some("a.app"));
    let serial = panel.last_pointer_serial().expect("a click has a serial");
    panel.open_popup(menu(serial).anchor_rect(1100, 10, 20, 20));
    assert!(panel.wait_until(|p| p.popup_has_keyboard()));
    let at = (1120, 60);
    let windows = comp.snapshot().windows;
    let hit = windows.iter().filter(|w| w.geometry.contains(at.0, at.1));
    let hit: Vec<&str> = hit.map(|w| w.app_id.as_str()).collect();
    assert_eq!(
        hit,
        ["behind.app"],
        "the popup is not over that window only"
    );

    click_at(&comp, &mut vp, at);
    assert!(panel.wait_until(|p| p.pointer_buttons().len() >= 4));
    assert_eq!(focused_app_id(&comp).as_deref(), Some("a.app"));
    panel.destroy_popup();
    assert!(
        a.wait_until(TestClient::toplevel_has_keyboard),
        "the window did not get the keyboard back"
    );
    a.detach();
    behind.detach();
}

/// A drag ends the grab of the menu that it started in, and the menu's client
/// is told.
#[test]
fn a_menu_is_told_that_a_drag_from_it_ended_its_grab() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (content.x + 100, content.y + 5);
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));

    let (ow, oh) = comp.output_size();
    let item = (content.x + 20, content.y + 40);
    vp.motion_absolute(f64::from(item.0), f64::from(item.1), ow as u32, oh as u32);
    vp.frame();
    let buttons = a.pointer_buttons().len();
    vp.button(BTN_LEFT, true);
    vp.frame();
    assert!(a.wait_until(|c| c.pointer_buttons().len() > buttons));
    let serial = a.last_pointer_serial().expect("pressed");
    a.start_drag_text_from_popup("text/plain", b"dragged", serial);
    assert!(!a.popup_done());
    vp.button(BTN_LEFT, false);
    vp.frame();
    assert!(
        a.wait_until(|c| c.popup_done()),
        "the menu takes its grab to be there still"
    );
    a.destroy_popup();
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));
    a.detach();
}

/// The user went to another window while the menu was open, so its client is
/// not the one that they are using any more.
#[test]
fn a_window_that_was_left_with_its_menu_open_cannot_take_the_keyboard_back() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut b = TestClient::map_toplevel(&comp.socket, "b.app", "b");
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));

    let windows = comp.snapshot().windows;
    let other = windows.iter().find(|w| w.app_id == "b.app").expect("b");
    comp.send(icedtea_compositor::dbus::DbCommand::Focus(other.id));
    assert!(wait_for_focus(&comp, "b.app", Duration::from_secs(5)));
    a.destroy_popup();
    assert!(b.wait_until(TestClient::toplevel_has_keyboard));

    a.open_popup(menu(serial));
    assert!(
        a.wait_until(|c| c.popup_done()),
        "the popup was let have it"
    );
    assert!(!a.popup_has_keyboard(0));
    assert!(b.wait_until(TestClient::toplevel_has_keyboard));
    a.detach();
    b.detach();
}

/// A popup has its grab as soon as it asks, shown or not, and nobody else could
/// be given the keyboard.
#[test]
fn an_uninvited_popup_that_is_never_shown_does_not_freeze_the_focus() {
    let comp = Compositor::spawn();
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut thief = TestClient::map_toplevel(&comp.socket, "thief.app", "thief");
    let mut b = TestClient::map_toplevel(&comp.socket, "b.app", "b");
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));

    let windows = comp.snapshot().windows;
    let id_of = |app: &str| windows.iter().find(|w| w.app_id == app).expect("it").id;
    thief.request_popup(1);
    assert!(thief.wait_until(|c| c.popup_done()));
    comp.send(icedtea_compositor::dbus::DbCommand::Focus(id_of("b.app")));
    assert!(
        b.wait_until(TestClient::toplevel_has_keyboard),
        "the focus does not move"
    );

    thief.request_orphan_popup(1);
    comp.send(icedtea_compositor::dbus::DbCommand::Focus(id_of("a.app")));
    assert!(b.wait_until(|c| !c.toplevel_has_keyboard()));
    assert!(
        a.wait_until(TestClient::toplevel_has_keyboard),
        "a popup without a parent freezes the focus"
    );
    thief.detach();
    a.detach();
    b.detach();
}

/// Nor does it close a menu that is about to show.
#[test]
fn an_uninvited_popup_does_not_close_a_menu_still_to_come() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut thief = TestClient::map_toplevel(&comp.socket, "thief.app", "thief");
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.request_popup(serial);
    thief.request_popup(1);
    assert!(thief.wait_until(|c| c.popup_done()));
    assert!(
        !a.wait_until_timeout(Duration::from_millis(200), |c| c.popup_done()),
        "the menu was closed"
    );
    drop(a);
    thief.detach();
}

/// wlroots goes round in circles for ever at a popup that asks twice.
#[test]
fn a_popup_that_asks_for_its_grab_twice_only_ends_its_client() {
    let comp = Compositor::spawn();
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut b = TestClient::map_toplevel(&comp.socket, "b.app", "b");
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));
    assert!(b.wait_until(|c| !c.toplevel_has_keyboard()));
    a.request_popup_twice(1, false);
    assert!(
        b.wait_until(TestClient::toplevel_has_keyboard),
        "its client is there yet"
    );
    b.detach();
}

/// Nor does that take the pointer from a menu that is open.
#[test]
fn a_menu_keeps_the_pointer_when_another_asks_for_its_grab_twice() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut thief = TestClient::map_toplevel(&comp.socket, "thief.app", "thief");
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
    thief.request_popup_twice(1, true);
    assert!(
        wait_for_window_count(&comp, 1, Duration::from_secs(5)),
        "the client is there yet"
    );
    let before = a.pointer_buttons().len();
    click_at(&comp, &mut vp, inside);
    assert!(
        a.wait_until(|c| c.popup_done() || c.pointer_buttons().len() >= before + 2),
        "the click went nowhere"
    );
    assert!(!a.popup_done(), "the click closed the menu");
    a.destroy_popup();
    a.detach();
}

/// A key typed while a panel's menu is open does not close the next submenu.
#[test]
fn a_submenu_opens_after_a_key_in_the_menu() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let mut vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
    let before = a.key_events();
    vk.key_press(KEY_A);
    assert!(a.wait_until(|c| c.key_events() >= before + 2));
    a.open_popup_from_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(1)));
    a.destroy_popup();
    a.destroy_popup();
    a.detach();
}

/// The grab is judged as the menu asks for it: what is typed until it shows
/// does not undo that.
#[test]
fn a_key_before_a_panels_menu_shows_does_not_close_it() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let mut vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));
    click_at(&comp, &mut vp, (40, 14));
    assert!(panel.wait_until(|p| p.pointer_buttons().len() == 2));
    let serial = panel.last_pointer_serial().expect("a click has a serial");
    for parent_late in [false, true] {
        panel.open_popup_after(menu(serial), parent_late, |_| {
            let before = a.key_events();
            vk.key_press(KEY_A);
            assert!(a.wait_until(|c| c.key_events() >= before + 2));
        });
        assert!(
            panel.wait_until(|p| p.popup_has_keyboard()),
            "no keyboard (parent late: {parent_late})"
        );
        panel.destroy_popup();
        assert!(a.wait_until(TestClient::toplevel_has_keyboard));
        assert!(panel.wait_until(|p| !p.popup_has_keyboard()));
        click_at(&comp, &mut vp, (40, 14));
        assert!(panel.wait_until(|p| p.pointer_buttons().len() >= 4));
    }
    a.detach();
}

/// A panel can close one menu after the next has asked for the grab.
#[test]
fn a_panels_menu_can_replace_the_one_before() {
    for parent_late in [false, true] {
        let comp = Compositor::spawn();
        let mut vp = VirtualPointerClient::spawn(&comp.socket);
        let _vk = VirtualKeyboardClient::spawn(&comp.socket);
        let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
        let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
        assert!(a.wait_until(TestClient::toplevel_has_keyboard));
        click_at(&comp, &mut vp, (40, 14));
        assert!(panel.wait_until(|p| p.pointer_buttons().len() == 2));
        let serial = panel.last_pointer_serial().expect("a click has a serial");
        panel.open_popup(menu(serial));
        assert!(panel.wait_until(|p| p.popup_has_keyboard()));
        panel.open_popup_after(menu(serial), parent_late, |p| {
            p.destroy_popup();
            assert!(p.wait_until(|p| !p.popup_has_keyboard()));
        });
        assert!(
            panel.wait_until(|p| p.popup_has_keyboard()),
            "no keyboard (parent late: {parent_late})"
        );
        panel.destroy_popup();
        a.detach();
    }
}

/// A popup may ask for its grab until it is shown.
#[test]
fn a_popup_that_asks_for_its_grab_late_gets_the_keyboard() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(PopupSpec::new(40, 40).grab_late(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
    a.destroy_popup();
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));
    a.detach();
}

/// A launcher closes such a popup too, if it comes up before that shows.
#[test]
fn a_launcher_closes_a_menu_that_asked_for_its_grab_late() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    let mut launcher = TestClient::map_layer_panel(&comp.socket, 28);
    click_at(&comp, &mut vp, (40, 14));
    assert!(panel.wait_until(|p| p.pointer_buttons().len() == 2));
    let serial = panel.last_pointer_serial().expect("a click has a serial");
    let late = PopupSpec::new(40, 40).grab_late(serial);
    panel.open_popup_after(late, false, |_| {
        launcher.set_takes_keyboard(true);
        launcher.pump();
    });
    assert!(
        launcher.wait_until(|p| p.panel_has_keyboard()),
        "the launcher has no keyboard"
    );
    assert!(!panel.popup_has_keyboard());
}

/// A window that had a menu, and lost the focus since, does not leave the
/// keyboard open to what was clicked in between.
#[test]
fn a_restored_window_ends_what_a_click_in_a_panel_allows() {
    use icedtea_compositor::dbus::DbCommand;
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let id = comp.snapshot().windows[0].id;
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
    comp.send(DbCommand::Minimize(id, true));
    a.destroy_popup();
    assert!(a.wait_until(|c| !c.toplevel_has_keyboard() && !c.popup_has_keyboard(0)));
    click_at(&comp, &mut vp, (40, 14));
    assert!(panel.wait_until(|p| p.pointer_buttons().len() == 2));
    let serial = panel.last_pointer_serial().expect("a click has a serial");
    comp.send(DbCommand::Focus(id));
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));
    panel.open_popup(menu(serial));
    assert!(panel.wait_until(|p| p.popup_done()));
    assert!(!panel.popup_has_keyboard());
    assert!(a.toplevel_has_keyboard());
    a.detach();
}

/// Press in `source` at `from` and start a drag, which goes on.
fn begin_drag(
    comp: &Compositor,
    vp: &mut VirtualPointerClient,
    source: &mut TestClient,
    from: (i32, i32),
) {
    mint_pointer_serial(comp, vp, source, from);
    let buttons = source.pointer_buttons().len();
    vp.button(BTN_LEFT, true);
    vp.frame();
    assert!(source.wait_until(|c| c.pointer_buttons().len() > buttons));
    let serial = source.last_pointer_serial().expect("pressed");
    source.start_drag_text("text/plain", b"dragged", serial);
}

/// "Copy here, move here": the menu is of the window that the user dropped
/// something on, not of the one they pressed in.
#[test]
fn a_window_can_open_a_menu_for_what_was_dropped_on_it() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut target = TestClient::map_toplevel(&comp.socket, "target.app", "target");
    let mut source = TestClient::map_toplevel(&comp.socket, "source.app", "source");
    let from = content_rect_of(&comp, "source.app");
    let to = content_rect_of(&comp, "target.app");
    begin_drag(&comp, &mut vp, &mut source, (from.x + 60, from.y + 60));
    let at = (to.x + 3, to.y + 3);
    assert!(!from.contains(at.0, at.1), "the source covers the target");
    let (ow, oh) = comp.output_size();
    vp.motion_absolute(f64::from(at.0), f64::from(at.1), ow as u32, oh as u32);
    vp.frame();
    assert!(target.wait_until(|c| c.has_drag_offer()));
    target.pump();
    source.pump();
    vp.button(BTN_LEFT, false);
    vp.frame();
    assert!(target.wait_until(|c| c.got_drop()));

    target.open_popup(menu(1));
    assert!(
        target.wait_until(|c| c.popup_has_keyboard(0)),
        "the menu was denied the keyboard"
    );
    target.detach();
    source.detach();
}

/// A launcher that comes up in the middle of a drag has the keyboard after it.
#[test]
fn a_launcher_opened_during_a_drag_gets_the_keyboard_after_it() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let mut vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut launcher = TestClient::map_layer_panel(&comp.socket, 28);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    begin_drag(&comp, &mut vp, &mut a, (content.x + 60, content.y + 60));
    launcher.set_takes_keyboard(true);
    launcher.pump();
    assert!(!launcher.panel_has_keyboard());

    vp.button(BTN_LEFT, false);
    vp.frame();
    assert!(
        launcher.wait_until(|p| p.panel_has_keyboard()),
        "the launcher waits for a key"
    );
    let before = a.key_events();
    vk.key_press(KEY_A);
    assert!(
        launcher.wait_until(|p| p.key_events() == 2),
        "the launcher has no keyboard"
    );
    a.pump();
    assert_eq!(a.key_events(), before, "the window behind it got the key");
    a.detach();
}

/// A click outside a menu also ends the grab of a submenu that is not on screen
/// yet, so that one is not waited for.
#[test]
fn a_submenu_still_to_come_does_not_keep_the_keyboard_on_a_dismissed_menu() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
    a.request_popup(serial);

    let (ow, oh) = comp.output_size();
    click_at(&comp, &mut vp, (ow - 5, oh - 5));
    assert!(
        a.wait_until(TestClient::toplevel_has_keyboard),
        "the dismissed menu has the keyboard yet"
    );
}

/// A menu that is hidden gives the keyboard back at once, also if its client
/// keeps it.
#[test]
fn a_hidden_menu_gives_the_keyboard_back_without_a_key() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let mut a = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let content = content_rect_of(&comp, "a.app");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
    a.open_popup(menu(serial));
    assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
    a.unmap_popup();
    assert!(a.wait_until(TestClient::toplevel_has_keyboard));
    a.destroy_popup();
    a.detach();
}

/// A press on a window, on a popup of one, on the desktop, or on a layer below the windows is
/// told of, whichever button it is, and once. One on a panel or on a popup of it is not, nor is
/// one with another button held, a release, or any while the screen is locked.
// Mutation checks: tell of each; go by the panel alone, or by any layer; take a window's popup
// for a panel's; tell of releases; do not look at what is held; tell while locked.
#[test]
fn a_press_outside_the_panels_is_told_of() {
    const BTN_RIGHT: u32 = 0x111;
    let comp = Compositor::spawn();
    let mut vp = comp.pointer();
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    let mut window = TestClient::map_toplevel(&comp.socket, "a.app", "a");
    let told = |vp: &mut VirtualPointerClient| {
        vp.pump();
        // It has been through all of it by the time it answers.
        comp.settle();
        let events = comp.events.try_iter();
        events
            .filter(|it| it.event == Event::PressedOutside)
            .count()
    };
    let popup = |x: i32, y: i32| {
        PopupSpec::new(64, 48)
            .anchor_rect(x, y, 1, 1)
            .anchor(PopupAnchor::BottomRight)
            .gravity(PopupGravity::BottomRight)
    };
    panel.open_popup(popup(900, 10));
    window.open_popup(popup(20, 20));
    let on = content_rect_of(&comp, "a.app");
    let desktop = (1200, 600);
    let points = [
        ((40, 14), 0, "the panel"),
        ((920, 30), 0, "its popup"),
        ((on.x + 5, on.y + 5), 1, "the window"),
        ((on.x + 40, on.y + 40), 1, "the window's popup"),
        (desktop, 1, "the desktop"),
    ];
    for (point, expected, on) in points {
        told(&mut vp);
        click_at(&comp, &mut vp, point);
        assert_eq!(told(&mut vp), expected, "{on}");
        for (is_pressed, expected) in [(true, expected), (false, 0)] {
            vp.button(BTN_RIGHT, is_pressed);
            vp.frame();
            assert_eq!(told(&mut vp), expected, "{on}: {is_pressed}");
        }
    }
    // Whichever is first.
    for (is_pressed, expected) in [(true, 1), (false, 0)] {
        vp.button(BTN_RIGHT, is_pressed);
        assert_eq!(told(&mut vp), expected, "the right one: {is_pressed}");
        for is_pressed in [is_pressed, false] {
            vp.button(BTN_LEFT, is_pressed);
        }
        vp.frame();
        assert_eq!(told(&mut vp), 0, "the left one while it is held");
    }
    let _backdrop = TestClient::map_layer_backdrop(&comp.socket);
    vp.button(BTN_LEFT, true);
    vp.frame();
    assert_eq!(told(&mut vp), 1, "a wallpaper");
    vp.button(BTN_RIGHT, true);
    vp.button(BTN_RIGHT, false);
    vp.button(BTN_LEFT, false);
    vp.frame();
    assert_eq!(told(&mut vp), 0, "another button is held");
    let mut locker = SessionLockClient::spawn(&comp.socket);
    locker.lock();
    assert!(comp.session_locked());
    told(&mut vp);
    click_at(&comp, &mut vp, desktop);
    assert_eq!(told(&mut vp), 0, "it is locked");
    window.detach();
}

/// The click that closes a menu gives nothing the focus for good, be it on the title bar of
/// another window or on its edge.
// Mutation check: leave a press on an edge out of what the menu's end goes by.
#[test]
fn a_window_has_the_focus_back_after_a_press_on_the_edge_of_another() {
    let comp = Compositor::spawn();
    let mut vp = VirtualPointerClient::spawn(&comp.socket);
    let _vk = VirtualKeyboardClient::spawn(&comp.socket);
    let b = TestClient::map_decorated_toplevel(&comp.socket, "b.app", "b");
    let mut a = TestClient::map_decorated_toplevel(&comp.socket, "a.app", "a");
    let other = content_rect_of(&comp, "b.app");
    let content = content_rect_of(&comp, "a.app");
    assert!(content.x > other.x + 20, "the left of the other one shows");
    let inside = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let title = (other.x + 10, other.y - 10);
    let edge = (other.x + 10, other.y + other.height + 2);
    for (at, cursor) in [(title, "Default"), (edge, "SwResize")] {
        let serial = mint_pointer_serial(&comp, &mut vp, &mut a, inside);
        a.open_popup(menu(serial));
        assert!(a.wait_until(|c| c.popup_has_keyboard(0)));
        click_at(&comp, &mut vp, at);
        vp.pump();
        comp.settle();
        assert_eq!(comp.cursor_shape(), cursor, "control: {at:?}");
        assert!(a.wait_until(|c| c.popup_done()));
        a.destroy_popup();
        assert!(
            a.wait_until(TestClient::toplevel_has_keyboard),
            "{at:?}: the keyboard is not back"
        );
        comp.settle();
        assert_eq!(focused_app_id(&comp).as_deref(), Some("a.app"), "{at:?}");
    }
    a.detach();
    b.detach();
}

/// A panel's clock ticks, and its open popup is not placed anew for that: its client would paint
/// it each time. Once there is less room it is.
// Mutation checks: configure it whenever a layer surface commits; never.
#[test]
fn a_panels_reactive_popup_is_only_placed_anew_for_a_reason() {
    let comp = Compositor::spawn();
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    let spec = PopupSpec::new(64, 48).anchor_rect(200, 0, 20, 28);
    panel.open_popup(spec.reactive(true));
    comp.settle();
    panel.pump();
    let placed = panel.popup_configure_count();
    for _ in 0..5 {
        panel.commit();
        comp.settle();
    }
    panel.pump();
    assert_eq!(panel.popup_configure_count(), placed, "nothing has changed");
    let _second = TestClient::map_layer_panel(&comp.socket, 28);
    assert!(panel.wait_until(|it| it.popup_configure_count() > placed));
}

/// A reactive popup of a popup follows that where its client puts it.
// Mutation check: take no notice of the parent.
#[test]
fn a_popup_is_placed_anew_after_the_one_it_hangs_on() {
    let comp = Compositor::spawn();
    let mut window = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    assert!(window.wait_until(|c| c.last_configure().is_some()));
    let at = |x| {
        PopupSpec::new(64, 48)
            .anchor_rect(x, 100, 1, 1)
            .reactive(true)
    };
    window.open_popup(at(100));
    window.open_popup_from_popup(at(10));
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    comp.settle();
    window.pump();
    panel.commit();
    comp.settle();
    window.pump();
    let placed = window.popup_configure_count(1);
    panel.commit();
    comp.settle();
    window.pump();
    assert_eq!(window.popup_configure_count(1), placed);
    window.reposition_parent_popup(at(160), 1);
    assert!(window.wait_until(|c| c.popup_repositioned() == Some(1)));
    window.commit_parent_popup();
    comp.settle();
    panel.commit();
    assert!(window.wait_until(|c| c.popup_configure_count(1) > placed));
    window.detach();
}

/// What gives a menu less room on the same output.
#[derive(Clone, Copy, Debug)]
enum LessRoom {
    LargerScale,
    SnappedRight,
}

/// A popup at the right edge of a window whose own part is `content`, or in its left part.
fn popup_in(content: Rectangle, at_edge: bool) -> PopupSpec {
    let x = if at_edge { content.width - 1 } else { 100 };
    PopupSpec::new(200, 48)
        .anchor_rect(x, 10, 1, 1)
        .anchor(PopupAnchor::BottomRight)
        .gravity(PopupGravity::BottomRight)
}

/// A maximized window whose popup opens at its right edge, or in the middle of its left part.
/// With a grab it has the keyboard. Returns where the window's own part is, too.
fn maximized_with_popup(
    comp: &Compositor,
    at_edge: bool,
    has_grab: bool,
    constraint: PopupConstraint,
) -> (TestClient, Rectangle) {
    let mut pointer = VirtualPointerClient::spawn(&comp.socket);
    let mut window = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    window.request_maximize(true);
    window.pump();
    comp.settle();
    let content = content_rect_of(comp, "popup.app");
    assert!(comp.snapshot().windows[0].maximized);
    let middle = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    let serial = mint_pointer_serial(comp, &mut pointer, &mut window, middle);
    assert!(window.wait_until(TestClient::toplevel_has_keyboard));
    let spec = popup_in(content, at_edge).constraint(constraint);
    if has_grab {
        window.open_popup(spec.grab(serial));
        assert!(window.wait_until(|w| w.popup_has_keyboard(0)));
    } else {
        window.open_popup(spec);
    }
    comp.settle();
    (window, content)
}

/// Give the output a larger scale, and with that less room.
fn make_larger(comp: &Compositor) {
    let outputs = OutputManagerClient::outputs(&comp.socket);
    let scale = OutputChange::Scale(1.5);
    OutputManagerClient::apply(&comp.socket, &outputs[0].name, scale);
}

/// A menu that is not reactive stays where it is on its window. If that is off the screen now it
/// closes, and the window has the keyboard. One that fits stays, and so does a popup without a
/// grab.
// Mutation checks: close none; close what has no grab as well; close what still fits.
#[test]
fn a_menu_closes_once_it_has_no_room_on_its_own_output() {
    for change in [LessRoom::LargerScale, LessRoom::SnappedRight] {
        for (at_edge, has_grab) in [(true, true), (false, true), (true, false)] {
            let case = format!("{change:?}, at the edge {at_edge}, grab {has_grab}");
            let comp = Compositor::spawn();
            let mut keyboard = VirtualKeyboardClient::spawn(&comp.socket);
            let (mut window, before) =
                maximized_with_popup(&comp, at_edge, has_grab, PopupConstraint::SlideX);
            match change {
                LessRoom::LargerScale => {
                    make_larger(&comp);
                }
                LessRoom::SnappedRight => {
                    keyboard.key_down(KEY_LEFTMETA);
                    keyboard.key_press(KEY_RIGHT);
                    keyboard.key_up(KEY_LEFTMETA);
                    keyboard.pump();
                }
            }
            comp.settle();
            let after = content_rect_of(&comp, "popup.app");
            assert!(after.width < before.width, "{case}: {after:?}");
            window.pump();
            if at_edge && has_grab {
                assert_eq!(comp.popups_dismissed(), 1, "{case}");
                assert!(window.wait_until(TestClient::popup_done), "{case}");
                assert!(
                    window.wait_until(TestClient::toplevel_has_keyboard),
                    "{case}: the window has the keyboard"
                );
            } else {
                assert_eq!(comp.popups_dismissed(), 0, "{case}");
                assert!(!window.popup_done(), "{case}");
                assert_eq!(window.popup_has_keyboard(0), has_grab, "{case}");
            }
            window.detach();
        }
    }
}

/// A client may open its menu partly off the screen, and the next tick of a panel's clock is no
/// reason to close that.
// Mutation check: do not ask whether anything is another than when it was placed.
#[test]
fn a_menu_that_opened_partly_off_the_screen_stays_open() {
    let comp = Compositor::spawn();
    let _keyboard = VirtualKeyboardClient::spawn(&comp.socket);
    let mut panel = TestClient::map_layer_panel(&comp.socket, 28);
    let (mut window, content) = maximized_with_popup(&comp, true, true, PopupConstraint::empty());
    let (x, _, width, _) = window.popup_configured().expect("placed");
    let right = content.x + x + width;
    assert!(right > comp.output_size().0, "it is partly off the screen");
    for _ in 0..3 {
        panel.commit();
        comp.settle();
    }
    window.pump();
    assert_eq!(comp.popups_dismissed(), 0);
    assert!(!window.popup_done());
    assert!(window.popup_has_keyboard(0));
    window.detach();
}

/// Whether a menu has room is about where its client has moved it, not where it opened.
// Mutation check: go by where it was when it was mapped or its client asked for another place.
#[test]
fn a_menu_that_its_client_moved_has_room_or_not_where_it_is_now() {
    for to_edge in [false, true] {
        let comp = Compositor::spawn();
        let _keyboard = VirtualKeyboardClient::spawn(&comp.socket);
        let (mut window, content) =
            maximized_with_popup(&comp, !to_edge, true, PopupConstraint::SlideX);
        let opened = window.popup_configured().expect("placed");
        let place = popup_in(content, to_edge).constraint(PopupConstraint::SlideX);
        window.reposition_popup(place, 1);
        assert!(window.wait_until(|w| w.popup_repositioned() == Some(1)));
        assert_ne!(window.popup_configured(), Some(opened), "it moves");
        window.commit_parent_popup();
        comp.settle();
        assert_eq!(comp.popups_dismissed(), 0);

        make_larger(&comp);
        comp.settle();
        window.pump();
        let dismissed = usize::from(to_edge);
        assert_eq!(comp.popups_dismissed(), dismissed, "to the edge {to_edge}");
        if to_edge {
            assert!(window.wait_until(TestClient::popup_done));
            assert!(window.wait_until(TestClient::toplevel_has_keyboard));
        } else {
            assert!(!window.popup_done());
            assert!(window.popup_has_keyboard(0));
        }
        window.detach();
    }
}

/// A menu that is not shown yet is nowhere, and is not closed for being off the screen as its
/// window's corner gets there.
// Mutation check: do not ask whether it is mapped.
#[test]
fn a_menu_that_is_not_shown_yet_is_not_out_of_place() {
    let comp = Compositor::spawn();
    let mut pointer = VirtualPointerClient::spawn(&comp.socket);
    let mut window = TestClient::map_toplevel(&comp.socket, "popup.app", "popup");
    let content = content_rect_of(&comp, "popup.app");
    let start = (
        content.x + content.width / 2,
        content.y + content.height / 2,
    );
    mint_pointer_serial(&comp, &mut pointer, &mut window, start);
    let buttons = window.pointer_buttons().len();
    pointer.button(BTN_LEFT, true);
    pointer.frame();
    assert!(window.wait_until(|w| w.pointer_buttons().len() > buttons));
    let serial = window.last_pointer_serial().expect("of the press");
    window.request_popup(serial);
    window.request_move(serial);
    comp.settle();
    let (width, height) = comp.output_size();
    let x = start.0 - content.x - 50;
    pointer.motion_absolute(
        f64::from(x),
        f64::from(start.1),
        width as u32,
        height as u32,
    );
    pointer.frame();
    pointer.button(BTN_LEFT, false);
    pointer.frame();
    pointer.pump();
    comp.settle();
    let moved = content_rect_of(&comp, "popup.app");
    assert!(moved.x < 0, "its corner is off the screen: {moved:?}");
    window.pump();
    assert_eq!(comp.popups_dismissed(), 0);
    assert!(!window.popup_done());
    window.detach();
}
