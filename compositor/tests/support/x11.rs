//! X11 clients of a compositor with a real Xwayland.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use icedtea_harness::Compositor;
use x11rb::COPY_DEPTH_FROM_PARENT;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::wrapper::ConnectionExt as _;

/// Serializes the real-Xwayland end-to-end tests. Each one boots a full
/// headless compositor *and* a lazily-spawned `Xwayland` process (plus, in some
/// cases, extra Wayland clients); running many of those concurrently under the
/// default multi-threaded test runner starves the slower boots and a window can
/// miss its poll deadline. These tests are inherently heavyweight and
/// integration-shaped, so serialize them here rather than relying on the caller
/// passing `--test-threads=1`: **every** test body takes this guard as its first
/// act (after the cheap `Xwayland`-on-`PATH` skip check, which touches no
/// compositor), so at most one compositor+Xwayland is ever live at a time
/// regardless of how many test threads the harness spawns. The guard is dropped
/// last (declared first), after each test's `Compositor` has been dropped and its
/// thread joined, so there is no teardown overlap between consecutive tests.
///
/// This makes the suite reliable under the stated gate
/// `cargo test -p icedtea-compositor --test xwayland` at any `--test-threads`.
/// The remaining sensitivity is to *cross-binary* CPU contention (a full
/// `cargo test -p icedtea-compositor` runs this binary alongside the others),
/// which only slows a boot, never corrupts one; the generous [`map_timeout`]
/// below absorbs that. Poisoning is ignored: a panicking test must not cascade
/// into spurious failures of the rest.
pub static X11_TEST_LOCK: Mutex<()> = Mutex::new(());

/// The deadline the heavyweight tests give a freshly-mapped X11 window to reach
/// the compositor's model. Deliberately generous (well past the ~1s a warm boot
/// needs): a real-Xwayland boot under cross-binary CPU contention — the other
/// `icedtea-compositor` test binaries running alongside this one during a
/// package-wide `cargo test` — can take several seconds, and a too-tight
/// deadline here is exactly what turned that slowness into the flaky
/// "the managed X11 window never entered the model" failures. Since the tests
/// are serialized (see [`X11_TEST_LOCK`]) only one boot is ever in flight, so a
/// long ceiling costs nothing on the happy path — a mapped window is observed in
/// well under a second — and only ever bites a genuinely stuck one. The
/// windows that used to miss even this deadline were stuck rather than slow:
/// wlroots left their `MapRequest` in libxcb's queue until other X traffic came
/// along, which the `wlr` crate now works around (its `xwm_wake` module).
/// `ICEDTEA_HARNESS_TIMEOUT_SECS` overrides the base budget, so a saturated
/// host (a whole-workspace `cargo test` with many binaries in flight) can be
/// given more room without editing the suite; the floor stays the historical
/// generous 30 s.
pub fn map_timeout() -> Duration {
    use std::sync::OnceLock;
    static ONCE: OnceLock<Duration> = OnceLock::new();
    *ONCE.get_or_init(|| {
        Duration::from_secs(
            std::env::var("ICEDTEA_HARNESS_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(30)
                .max(30),
        )
    })
}

pub fn x11_test_guard() -> MutexGuard<'static, ()> {
    X11_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The `WM_CLASS` "res_class" the test window sets — what the compositor maps
/// to a Wayland `app_id`.
pub const WINDOW_CLASS: &str = "IcedteaSpikeClass";

/// The `WM_CLASS` "res_name" (instance) — the `app_id` fallback.
pub const WINDOW_INSTANCE: &str = "icedtea-spike";

/// The window title (`WM_NAME`/`_NET_WM_NAME`).
pub const WINDOW_TITLE: &str = "Icedtea Spike Window";

/// Whether an `Xwayland` binary is on this host at all. A belt-and-braces
/// companion to the `DISPLAY == None` skip: if `Xwayland` is missing the
/// compositor never advertises a display anyway, but checking `PATH` first
/// gives a clearer skip message.
pub fn xwayland_on_path() -> bool {
    let present = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join("Xwayland").is_file()))
        .unwrap_or(false);
    // Review finding #10: every test in this file returns early (reported as a
    // green PASS) when the `Xwayland` binary is absent, so on a runner without
    // it the whole suite is a silent no-op that verifies none of the feature.
    // Set `REQUIRE_XWAYLAND=1` (in CI, where Xwayland IS installed) to turn that
    // silent skip into a loud failure, so a broken provisioning step can never
    // masquerade as a passing X11 suite.
    if !present && std::env::var_os("REQUIRE_XWAYLAND").is_some() {
        panic!(
            "REQUIRE_XWAYLAND is set but the `Xwayland` binary is not on PATH; \
             the X11 end-to-end suite cannot run and must not be reported as passing"
        );
    }
    present
}

/// Poll the X server's own record of `win`'s geometry (updated by the xwm when
/// the compositor configures the surface) until `pred` holds or the timeout
/// elapses. This is what makes the SSD and maximize assertions non-vacuous:
/// the geometry the client actually ended up with, not just the model's.
pub fn poll_x_geometry(
    conn: &impl Connection,
    win: u32,
    timeout: Duration,
    pred: impl Fn(&x11rb::protocol::xproto::GetGeometryReply) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(cookie) = conn.get_geometry(win)
            && let Ok(reply) = cookie.reply()
            && pred(&reply)
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Connect an X11 client to `display`, retrying briefly to absorb the lazy
/// `Xwayland` exec. Panics with a clear message if it never comes up.
pub fn connect_with_retry(display: &str) -> (x11rb::rust_connection::RustConnection, usize) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last_err = None;
    while Instant::now() < deadline {
        match x11rb::connect(Some(display)) {
            Ok(pair) => return pair,
            Err(err) => {
                last_err = Some(format!("{err:?}"));
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    panic!("could not connect an X11 client to {display}: {last_err:?}");
}

/// Poll the compositor snapshot until it holds a managed window, returning it.
pub fn poll_for_window(
    comp: &Compositor,
    timeout: Duration,
) -> Option<icedtea_contract::WindowInfo> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(window) = comp.snapshot().windows.into_iter().next() {
            return Some(window);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

/// Create, identify (WM_CLASS/WM_NAME) and map one managed (non-override-
/// redirect) top-level X11 window of `w`x`h`, returning its X id. The class is
/// a non-CSD one, so `decoration::has_ssd` decorates it -- the same setup the
/// M1/M2 tests use, factored out for the arm-specific tests below.
pub fn map_managed_x11(
    conn: &impl Connection,
    screen: &x11rb::protocol::xproto::Screen,
    w: u16,
    h: u16,
) -> u32 {
    map_managed_x11_asking(conn, screen, w, h, &[])
}

/// [`map_managed_x11`], of a window whose `_NET_WM_STATE` is `state` from before it
/// is mapped: that is how an X11 client asks to start out maximized, say.
pub fn map_managed_x11_asking(
    conn: &impl Connection,
    screen: &x11rb::protocol::xproto::Screen,
    w: u16,
    h: u16,
    state: &[&[u8]],
) -> u32 {
    let win = conn.generate_id().expect("generate X11 window id");
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        win,
        screen.root,
        0,
        0,
        w,
        h,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new().background_pixel(screen.white_pixel),
    )
    .expect("create X11 window");
    let wm_class = format!("{WINDOW_INSTANCE}\0{WINDOW_CLASS}\0");
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        wm_class.as_bytes(),
    )
    .expect("set WM_CLASS");
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        WINDOW_TITLE.as_bytes(),
    )
    .expect("set WM_NAME");
    if !state.is_empty() {
        let state: Vec<Atom> = state.iter().map(|name| intern(conn, name)).collect();
        let property = intern(conn, b"_NET_WM_STATE");
        conn.change_property32(PropMode::REPLACE, win, property, AtomEnum::ATOM, &state)
            .expect("set _NET_WM_STATE");
    }
    conn.map_window(win).expect("map X11 window");
    conn.flush().expect("flush");
    win
}

/// Intern an atom, panicking with a clear message on failure.
pub fn intern(conn: &impl Connection, name: &[u8]) -> Atom {
    conn.intern_atom(false, name)
        .expect("intern_atom request")
        .reply()
        .expect("intern_atom reply")
        .atom
}

/// Create and map one override-redirect X11 window of `w`x`h` at root
/// coordinates `(x, y)` — an unmanaged pop-up (menu/tooltip/combo). The
/// `override_redirect` attribute is what tells the xwm to leave it unmanaged.
pub fn map_override_redirect_x11(
    conn: &impl Connection,
    screen: &x11rb::protocol::xproto::Screen,
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    of: Option<u32>,
) -> u32 {
    let win = conn.generate_id().expect("generate OR window id");
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        win,
        screen.root,
        x,
        y,
        w,
        h,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(screen.white_pixel)
            .override_redirect(1),
    )
    .expect("create OR window");
    if let Some(of) = of {
        conn.change_property32(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            &[of],
        )
        .expect("say whose it is");
    }
    conn.map_window(win).expect("map OR window");
    conn.flush().expect("flush OR map");
    win
}
