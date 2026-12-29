//! Shared scaffolding for `icedtea-shell`'s integration tests: one compositor,
//! one real panel on its own thread, recording mocks behind the two command
//! traits, and a pointer to click with.
//!
//! Not every test uses every helper, hence the blanket `dead_code` allow: this
//! module is compiled once per test binary that declares it.

#![allow(
    dead_code,
    reason = "shared test-support module compiled per test binary; not every binary uses every helper"
)]

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use icedtea_contract::{
    ClipEntry, ClipKind, Rectangle, ScreenLayout, Snapshot, WindowId, WindowInfo, WorkspaceInfo,
};
use icedtea_harness::{
    CapturedFrame, Compositor, OutputChange, OutputManagerClient, ScreencopyClient,
    VirtualPointerClient,
};
use icedtea_shell::app_icon::{BarIcons, IconWorker};
use icedtea_shell::clip_client::ClipCommands;
use icedtea_shell::compositor_client::CompositorCommands;
use icedtea_shell::panel::{self, Msg, PanelModel};
use icedtea_shell::style;
use icedtea_shell::system_client::{Setting, SystemCommands, Task};
use icedtea_shell::tray_items::Order;
use icedtea_ui::gallery::Theme;
use icedtea_ui::icons::desktop::AppIcons;
use icedtea_ui::icons::helper::{Helper, install};
use icedtea_ui::report;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::{App, Inbox, InboxSender};

/// How long any wait in this module gives the compositor and the panel, in
/// seconds.
///
/// A generous complexity bound, never a timing pin: the panel has to connect,
/// take a configure, lay out and paint before its first report exists.
/// `ICEDTEA_HARNESS_TIMEOUT_SECS` overrides the 30s default — the same knob
/// `harness/src/lib.rs` reads, for the same reason: a saturated host (several
/// test binaries built and run at once) can miss a budget that normally holds
/// by milliseconds.
const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// The override knob's parsed value, or [`DEFAULT_TIMEOUT_SECS`].
fn harness_timeout_secs() -> u64 {
    use std::sync::OnceLock;
    static ONCE: OnceLock<u64> = OnceLock::new();
    *ONCE.get_or_init(|| {
        std::env::var("ICEDTEA_HARNESS_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
    })
}

/// The default wait for "the compositor did a thing".
fn timeout() -> Duration {
    Duration::from_secs(harness_timeout_secs())
}

const POLL: Duration = Duration::from_millis(50);

/// A recording `CompositorCommands`, shared with the panel's thread.
///
/// `Arc<Mutex<_>>`, unlike `panel.rs`'s unit-test mock: the panel runs on its
/// own thread here and the assertions read from the test's.
///
/// One of four `MockWm`s (the others: `shell/tests/launcher.rs`,
/// `shell/src/launcher_view.rs`'s unit tests, `shell/src/panel.rs`'s unit
/// tests — threading genuinely differs, so no structural unification).
/// Each must implement every `CompositorCommands` method: `focus_window`,
/// `close_window`, `set_workspace`, `spawn_app`.
#[derive(Clone, Default)]
pub struct MockWm {
    pub calls: Arc<Mutex<Vec<(String, u32)>>>,
    pub spawns: Arc<Mutex<Vec<String>>>,
}

impl CompositorCommands for MockWm {
    fn focus_window(&self, id: u32) {
        self.calls
            .lock()
            .expect("wm calls")
            .push(("focus".into(), id));
    }
    fn minimize_window(&self, id: u32) {
        self.calls
            .lock()
            .expect("wm calls")
            .push(("minimize".into(), id));
    }
    fn close_window(&self, id: u32) {
        self.calls
            .lock()
            .expect("wm calls")
            .push(("close".into(), id));
    }
    fn set_workspace(&self, id: u32) {
        self.calls
            .lock()
            .expect("wm calls")
            .push(("workspace".into(), id));
    }
    fn spawn_app(&self, app_id: &str) -> bool {
        self.spawns
            .lock()
            .expect("wm spawn calls")
            .push(app_id.to_string());
        true
    }
    fn open_settings(&self, page: &str) -> bool {
        self.spawn_app(&format!("settings:{page}"))
    }
}

/// What the devices were told to do, and the passphrases that they were given for it.
#[derive(Clone, Default)]
pub struct MockSystem(pub Arc<Mutex<Vec<String>>>, pub Arc<Mutex<Vec<String>>>);

impl SystemCommands for MockSystem {
    fn set(&self, setting: Setting, value: u32) {
        self.0
            .lock()
            .expect("lock")
            .push(format!("{setting:?} {value}"));
    }

    fn run(&self, row: &str, task: Task) {
        if let Task::Join { passphrase, .. } = &task {
            let given = passphrase.expose().to_string();
            self.1.lock().expect("lock").push(given);
        }
        self.0
            .lock()
            .expect("lock")
            .push(format!("[{row}] {task:?}"));
    }

    fn order(&self, name: &str, order: Order) {
        self.0
            .lock()
            .expect("lock")
            .push(format!("{name} {order:?}"));
    }
}

/// A recording `ClipCommands`, shared with the panel's thread.
///
/// Records `(op, id, on)`: the `on` flag carries `pin`'s direction so a gate
/// can assert it; non-pin calls use `false` as a sentinel.
#[derive(Clone, Default)]
pub struct MockClip(pub Arc<Mutex<Vec<(String, u64, bool)>>>);

impl ClipCommands for MockClip {
    fn activate(&self, id: u64) {
        self.0
            .lock()
            .expect("clip calls")
            .push(("activate".into(), id, false));
    }
    fn pin(&self, id: u64, on: bool) {
        self.0
            .lock()
            .expect("clip calls")
            .push(("pin".into(), id, on));
    }
    fn remove(&self, id: u64) {
        self.0
            .lock()
            .expect("clip calls")
            .push(("remove".into(), id, false));
    }
    fn clear(&self) {
        self.0
            .lock()
            .expect("clip calls")
            .push(("clear".into(), 0, false));
    }
}

/// A directory removed when the test ends, however it ends.
///
/// Hand-rolled rather than `tempfile`: contract §3.5 keeps shell's
/// dev-dependencies as they are, and this is ten lines.
pub struct TempDir(PathBuf);

impl TempDir {
    #[must_use]
    pub fn new(tag: &str) -> TempDir {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let n = COUNT.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("icedtea-shell-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).expect("temp dir");
        TempDir(path)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Wait until `commits` has stood still for much longer than a frame takes, and
/// return it.
///
/// How long that is is measured, as a debug build can take seconds to paint the
/// launcher: a pause between two frames is not the end of them.
///
/// # Panics
///
/// If it never does: whatever counts there repaints with nothing to show.
#[must_use]
pub fn settled(commits: &AtomicU64) -> u64 {
    let start = Instant::now();
    let (mut seen, mut at) = (commits.load(Ordering::Relaxed), start);
    let mut slowest = Duration::from_millis(200);
    loop {
        std::thread::sleep(Duration::from_millis(20));
        let now = commits.load(Ordering::Relaxed);
        if now != seen {
            slowest = slowest.max(at.elapsed());
            (seen, at) = (now, Instant::now());
        } else if seen > 0 && at.elapsed() > slowest * 3 {
            return seen;
        }
        assert!(
            start.elapsed() < timeout() * 2,
            "still committing: {seen} so far"
        );
    }
}

/// Wait for a commit past the `before` there were, then until it is settled:
/// for something that changes what is shown, which a busy host may take longer
/// to get to than [`settled`] waits for another frame.
///
/// # Panics
///
/// If nothing is committed, or it never settles.
#[must_use]
pub fn settled_past(commits: &AtomicU64, before: u64) -> u64 {
    let start = Instant::now();
    while commits.load(Ordering::Relaxed) == before {
        assert!(start.elapsed() < timeout(), "nothing was committed");
        std::thread::sleep(Duration::from_millis(20));
    }
    settled(commits)
}

/// What the panel is told of the layout: its compositor is not on a bus here.
#[derive(Clone, Default)]
pub struct MockLayout {
    /// The answer to each question; `None` is that of a compositor that does not know it.
    pub answer: Arc<Mutex<Option<ScreenLayout>>>,
    /// Whether the compositor hangs.
    pub hangs: Arc<AtomicBool>,
    pub asked: Arc<AtomicU64>,
}

impl MockLayout {
    fn ask(&self, tx: &InboxSender<Msg>) {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if !self.hangs.load(Ordering::SeqCst) {
            let answer = self.answer.lock().expect("the answer").clone();
            let _ = tx.send(Msg::ScreenLayout(answer));
        }
    }
}

/// One compositor, one running panel, one pointer and one screencopy client.
pub struct Panel {
    pub wm: MockWm,
    pub clip: MockClip,
    pub system: MockSystem,
    pub layout: MockLayout,
    /// How many clicks on the clipboard button the panel has heard of.
    clip_clicks: Arc<AtomicU64>,
    tx: InboxSender<Msg>,
    commits: Arc<AtomicU64>,
    pointer: VirtualPointerClient,
    screencopy: ScreencopyClient,
    report: PathBuf,
    /// The open popover's own probe lines, written anew each time beside `report`
    /// (see `panel::write_popup_report` for why it is a separate, current-state
    /// file rather than an append to `report`).
    popup_report: PathBuf,
    output: (u32, u32),
    background: (u8, u8, u8),
    _dir: TempDir,
    _panel: JoinHandle<()>,
    // Dropped last: killing the compositor first would take the panel's
    // connection out from under it mid-assertion.
    pub compositor: Compositor,
}

impl Panel {
    /// Boot a compositor and run the real panel against it under `theme`.
    ///
    /// # Panics
    ///
    /// If the compositor advertises no output or screencopy, or if the panel
    /// never publishes its first report.
    #[must_use]
    pub fn spawn(theme: Theme) -> Panel {
        Self::spawn_scaled(theme, 1.0)
    }

    /// [`Self::spawn`], on an output of that scale.
    ///
    /// # Panics
    ///
    /// As [`Self::spawn`] does.
    #[must_use]
    pub fn spawn_scaled(theme: Theme, scale: f64) -> Panel {
        Self::spawn_at("top", theme, scale)
    }

    /// [`Self::spawn_scaled`], with the bar at that edge. What the report says of the bar is
    /// from the bar's corner.
    ///
    /// # Panics
    ///
    /// As [`Self::spawn`] does.
    #[must_use]
    pub fn spawn_at(edge: &'static str, theme: Theme, scale: f64) -> Panel {
        let compositor = Compositor::spawn();
        let _ = compositor.output_size();
        if scale != 1.0 {
            let socket = &compositor.socket;
            let name = &OutputManagerClient::outputs(socket)[0].name;
            OutputManagerClient::apply(socket, name, OutputChange::Scale(scale));
        }
        // The panel connects by the compositor's *absolute* socket path, not
        // by a bare `$WAYLAND_DISPLAY` name resolved against the process
        // environment. That path already lives under the harness's private
        // runtime dir, so the panel joins this compositor and never the
        // developer's live session — the effect the settings harness gets by
        // setting `XDG_RUNTIME_DIR` on the child it spawns, achieved here
        // without touching the process-global environment the way an
        // `unsafe set_var` would (P5 Task 12 reconciliation).
        let socket = compositor.socket.clone();
        let socket_path = compositor.socket_path();
        let (ow, oh) = compositor.output_size();
        let output = (ow as u32, oh as u32);

        let dir = TempDir::new(theme.name());
        let report = dir.path().join("report");
        let popup_report = report.with_extension("popups");

        let wm = MockWm::default();
        let clip = MockClip::default();
        let system = MockSystem::default();
        let thread_system = system.clone();
        let (handshake_tx, handshake_rx) = mpsc::channel::<(InboxSender<Msg>, Arc<AtomicU64>)>();

        let layout = MockLayout::default();
        let thread_layout = layout.clone();
        let thread_wm = wm.clone();
        let thread_clip = clip.clone();
        let clip_clicks = Arc::<AtomicU64>::default();
        let clicked = Arc::clone(&clip_clicks);
        let thread_report = report.clone();
        let panel_thread = std::thread::spawn(move || {
            let window = match icedtea_ui::window::Window::open_at_path(
                &socket_path,
                // Top-anchored, not the config default: `Panel::point` reads
                // window coordinates as output coordinates with no offset
                // arithmetic, which holds only when the surface origin is the
                // output origin. The bottom-anchored production path is pinned
                // by `spec_anchors_the_configured_edge_...` instead, and by those that ask
                // for it.
                panel::spec(edge),
                style::sheet_for(theme),
                FontDatabase::new(),
            ) {
                Ok(window) => window,
                Err(err) => panic!("the panel could not open its layer surface: {err}"),
            };
            let (inbox, tx) = Inbox::<Msg>::new().expect("inbox");
            let width_tx = tx.clone();
            let layout_tx = tx.clone();
            let icons_tx = tx.clone();
            if handshake_tx.send((tx, window.commits())).is_err() {
                return;
            }
            let mut model = PanelModel::new(
                Rc::new(thread_wm) as Rc<dyn CompositorCommands>,
                Rc::new(thread_clip) as Rc<dyn ClipCommands>,
            );
            model.commands = Arc::new(thread_system);
            model.switcher.ask = Some(Rc::new(move || thread_layout.ask(&layout_tx)));
            // For pictures to look at: with the icons that the environment has.
            if std::env::var_os("ICEDTEA_SHOTS").is_some() {
                install(Helper::new(env!("CARGO_BIN_EXE_icedtea-shell")));
                let worker = IconWorker::new(AppIcons::from_env);
                model.icons = BarIcons::new(worker.client(move |found| {
                    let _ = icons_tx.send(Msg::IconsResolved(found));
                }));
                panel::sync_icons(&mut model);
            } else {
                // Words, as nothing would draw them.
                model.tray.borrow_mut().has_images = false;
            }
            // The exact `App::on_frame` hook the binary installs, from the one
            // shared factory (`panel::frame_hook`, M5 finding #3) so this path
            // cannot drift from `main.rs`'s. The window's own `probe`/`alloc`
            // report is written by `App::run` (P5 Task 11 moved it there from a
            // panel-owned hook), so the harness still names its path with
            // `with_probe_report`; the hook only publishes the anchor rect, the
            // popover's own probe lines, and the surface-width message.
            let boxes = model.boxes();
            let open_popover = model.open_popover_cell.clone();
            let dismissed = model.dismissed_popover.clone();
            let bar_width = model.bar_width;
            let bar_height = model.bar_height.clone();
            // The popover's own probe lines go beside the probe report (which
            // `App::run` owns, append-only, for the window's own lines).
            let popup_report = thread_report.with_extension("popups");
            let update = move |model: &mut PanelModel, msg: Msg| {
                if matches!(msg, Msg::ClipButtonClicked) {
                    clicked.fetch_add(1, Ordering::SeqCst);
                }
                panel::update(model, msg)
            };
            let _ = App::new(model, update, panel::view)
                .with_inbox(inbox)
                .on_popup(panel::popup_hook(dismissed))
                .on_frame(panel::frame_hook(
                    boxes,
                    open_popover,
                    Some(popup_report),
                    width_tx,
                    bar_width,
                    bar_height,
                ))
                .with_probe_report(thread_report)
                .run(window);
        });

        let (tx, commits) = handshake_rx
            .recv_timeout(timeout())
            .expect("the panel never opened its window");
        let screencopy = ScreencopyClient::spawn(&socket);
        let pointer = VirtualPointerClient::spawn(&socket);

        let mut panel = Panel {
            wm,
            clip,
            system,
            layout,
            clip_clicks,
            tx,
            commits,
            pointer,
            screencopy,
            report,
            popup_report,
            output,
            // Replaced below, before this constructor returns: `background`
            // is never read with this placeholder still in it.
            background: (0, 0, 0),
            _dir: dir,
            _panel: panel_thread,
            compositor,
        };
        // Settled, not merely shown: the first frame lays the bar out before
        // it knows how wide the output is, and a gate that reads a button's
        // place from that one clicks where the button no longer is.
        panel.wait_until(
            |lines| {
                let bar = lines.iter().rev().find(|l| l.starts_with("alloc bar "));
                bar.and_then(|line| line.split_whitespace().nth(4)?.parse::<f32>().ok())
                    .is_some_and(|width| (width - output.0 as f32).abs() <= 2.0)
            },
            "the bar spanned the output",
        );

        // The panel's own chrome colour, sampled *inside* the layer surface —
        // never a point outside it. `output.0 - 3, output.1 - 3` (the bottom
        // right corner) used to stand in for "background", but the bar only
        // occupies the output's top `BAR_HEIGHT` pixels: that corner is
        // desktop wallpaper, not the panel's own `#bar` background-color, so
        // a widget that painted nothing but inherited the bar's own
        // background would still read as "painted something" by differing
        // from the wallpaper underneath it. This is the exact lesson
        // `settings/tests/support/displays.rs::background` already learned,
        // applied here to a bar instead of a page.
        //
        // Reconciliation (P5 Task 16): a point just inside `#windows`'s own
        // right edge (this constructor's first attempt) is not safe — live
        // capture showed `#bar`'s three children (`#workspaces`, `#windows`,
        // `#clip`) packed as one horizontally-*centred* cluster rather than
        // spread taskbar-style across the bar (`#windows`'s own
        // `.hexpand(true)` does not reach taffy here, the same per-child
        // `ChildLayout` gap `style.css`'s `#bar` rule already documents one
        // level up), so a point derived from `#windows`'s edge lands right
        // next to -- sometimes inside -- `#clip`, sampling *its* background
        // instead of the bar's plain chrome. `#bar` itself does span the
        // whole output (`the_bar_spans_the_output_and_fits_its_surface`), and
        // that centred cluster is far narrower than a real output, so a
        // point pinned to the bar's own far-left edge stays outside it
        // regardless of how many buttons the cluster ever grows to hold.
        let (bx, by, _, bh) = panel.allocation("bar");
        let frame = panel.capture();
        let sample_x = (bx + 10).max(0) as u32;
        let sample_y = (by + bh / 2) as u32;
        panel.background =
            pixel(&frame, sample_x, sample_y).expect("the background probe is inside the frame");
        panel
    }

    /// How many buffers the panel has committed.
    #[must_use]
    pub fn commits(&self) -> &AtomicU64 {
        &self.commits
    }

    /// Push a message onto the panel's inbox — what a D-Bus worker does.
    pub fn send(&self, msg: Msg) {
        self.tx.send(msg).expect("the panel is still running");
    }

    #[must_use]
    pub fn wm_calls(&self) -> Vec<(String, u32)> {
        self.wm.calls.lock().expect("wm calls").clone()
    }

    /// App ids recorded via `CompositorCommands::spawn_app`.
    #[must_use]
    pub fn spawn_calls(&self) -> Vec<String> {
        self.wm.spawns.lock().expect("wm spawn calls").clone()
    }

    #[must_use]
    pub fn clip_calls(&self) -> Vec<(String, u64, bool)> {
        self.clip.0.lock().expect("clip calls").clone()
    }

    /// Every line of the panel's current report, followed by the open
    /// popover's `popup <label> <x> <y>` lines.
    ///
    /// The window's `probe`/`alloc` lines are append-only across frames (see
    /// `wait_for`); the popover's lines are the *current* state of a separate
    /// file that is written anew (`panel::write_popup_report`), so a dismissal or
    /// a replacement shows up as those `popup ` lines simply being gone — the
    /// current-state semantics the gate reads with a whole-report scan.
    #[must_use]
    pub fn report(&self) -> Vec<String> {
        let mut lines: Vec<String> = report::read(&self.report)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        lines.extend(self.popup_report());
        lines
    }

    /// The open popover's current probe lines, or empty when it is closed.
    #[must_use]
    pub fn popup_report(&self) -> Vec<String> {
        report::read(&self.popup_report)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The output-space centre of a probe point inside the open popover.
    ///
    /// The popover's own lines already carry output coordinates
    /// (`panel::popup_report_lines` adds the compositor-assigned popup
    /// position), so a gate clicks a row exactly as it clicks a bar button.
    ///
    /// # Panics
    ///
    /// If the popover exposes no such point within [`timeout()`].
    #[must_use]
    pub fn popup_point(&self, label: &str) -> (i32, i32) {
        let line = self.wait_for(&format!("popup {label} "));
        let fields: Vec<&str> = line.split_whitespace().collect();
        (
            fields[2].parse().expect("popup x"),
            fields[3].parse().expect("popup y"),
        )
    }

    /// Poll the report until a line starting with `prefix` appears, and return
    /// the **most recent** such line.
    ///
    /// The report is append-only across frames (`ui/src/view/app.rs` writes a
    /// fresh `frame N` block each time the geometry changes), so a coordinate
    /// evolves down the file as the surface is configured and clicked. The
    /// last matching line is the one that describes what is on screen now —
    /// the same "latest wins" `settings/tests/support/mod.rs` reads with
    /// `.rev().find`.
    ///
    /// # Panics
    ///
    /// If no such line appears within [`timeout()`]; the message lists what the
    /// report does hold, which is what makes a renamed id a readable failure.
    pub fn wait_for(&self, prefix: &str) -> String {
        let deadline = Instant::now() + timeout();
        while Instant::now() < deadline {
            if let Some(line) = self
                .report()
                .into_iter()
                .rev()
                .find(|l| l.starts_with(prefix))
            {
                return line;
            }
            std::thread::sleep(POLL);
        }
        panic!(
            "no report line starting with {prefix:?} within {:?}; report holds {:?}",
            timeout(),
            self.report()
        );
    }

    /// Poll the report until `want` accepts it.
    ///
    /// # Panics
    ///
    /// If it does not within [`timeout()`].
    pub fn wait_until(&self, want: impl Fn(&[String]) -> bool, what: &str) {
        let deadline = Instant::now() + timeout();
        while Instant::now() < deadline {
            if want(&self.report()) {
                return;
            }
            std::thread::sleep(POLL);
        }
        panic!(
            "{what} did not happen within {:?}; report holds {:?}",
            timeout(),
            self.report()
        );
    }

    /// Poll `current()` until `want` accepts it, panicking with the last
    /// observed state if [`timeout()`] elapses first.
    ///
    /// The shared body behind [`Panel::wait_for_calls`] and
    /// [`Panel::wait_for_clip_calls`], which differ only in the state they read.
    ///
    /// # Panics
    ///
    /// If `want` never accepts within [`timeout()`].
    fn wait_for_state<T: std::fmt::Debug>(
        &self,
        current: impl Fn() -> T,
        want: impl Fn(&T) -> bool,
        what: &str,
    ) {
        let deadline = Instant::now() + timeout();
        loop {
            let state = current();
            if want(&state) {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "{what} did not happen within {:?}; state was {state:?}",
                    timeout()
                );
            }
            std::thread::sleep(POLL);
        }
    }

    /// Poll the recorded compositor commands until `want` accepts them.
    ///
    /// # Panics
    ///
    /// If it does not within [`timeout()`].
    pub fn wait_for_calls(&self, want: impl Fn(&[(String, u32)]) -> bool, what: &str) {
        self.wait_for_state(|| self.wm_calls(), |c| want(c.as_slice()), what);
    }

    /// Non-panicking `wait_for_calls`: true if `want` accepts within
    /// `timeout`, false on expiry. For retry loops where a single miss is
    /// expected — wlroots silently drops a button with no focused surface,
    /// so a click raced past focus assignment must be re-driven, not
    /// treated as failure.
    pub fn try_wait_for_calls(
        &self,
        want: impl Fn(&[(String, u32)]) -> bool,
        timeout: std::time::Duration,
    ) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if want(self.wm_calls().as_slice()) {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Click the named button until its call lands, re-querying the point
    /// each attempt: layout shifts and focus-assignment races both miss
    /// silently through `click_button`, so a single drive is flaky under
    /// load. Bounded at three attempts (~30s worst case, matching the old
    /// `timeout` budget); panics only when all attempts miss.
    ///
    /// # Panics
    ///
    /// If no attempt delivers within budget.
    pub fn click_until_calls(
        &mut self,
        label: &str,
        button: u32,
        want: impl Fn(&[(String, u32)]) -> bool,
        what: &str,
    ) {
        for _ in 0..3 {
            let (x, y) = self.point(label);
            self.click_button(x, y, button);
            if self.try_wait_for_calls(&want, std::time::Duration::from_secs(10)) {
                return;
            }
        }
        panic!("{what} within 3 click attempts");
    }

    /// Click the clipboard button and wait until its popover shows `row`.
    ///
    /// A click can miss, for the same reason as in
    /// [`click_until_calls`](Self::click_until_calls), but only one that did is
    /// made again: a long history takes seconds to draw, and a second click
    /// would close it.
    ///
    /// # Panics
    ///
    /// If no attempt opens it within budget.
    pub fn open_clipboard(&mut self, row: &str) {
        // The bar moves its buttons once, when it learns the output's width.
        let width = self.output.0 as f32;
        self.wait_until(
            |lines| {
                let bar = lines.iter().rev().find(|l| l.starts_with("alloc bar "));
                bar.and_then(|l| l.split_whitespace().nth(4)?.parse::<f32>().ok())
                    .is_some_and(|w| (w - width).abs() <= 2.0)
            },
            "the bar spans the output",
        );
        let before = self.clip_clicks.load(Ordering::SeqCst);
        for _ in 0..3 {
            let (x, y) = self.point("clip");
            self.click(x, y);
            let deadline = Instant::now() + timeout();
            while Instant::now() < deadline {
                if self.clip_clicks.load(Ordering::SeqCst) > before {
                    self.wait_for(&format!("popup {row} "));
                    return;
                }
                std::thread::sleep(POLL);
            }
        }
        panic!("no click reached the clipboard button within 3 attempts");
    }

    /// The `ClipCommands` counterpart.
    ///
    /// # Panics
    ///
    /// If it does not within [`timeout()`].
    pub fn wait_for_clip_calls(&self, want: impl Fn(&[(String, u64, bool)]) -> bool, what: &str) {
        self.wait_for_state(|| self.clip_calls(), |c| want(c.as_slice()), what);
    }

    /// The output-space centre of the probe point `label`.
    ///
    /// The layer surface is anchored left, right and top with zero margins, so
    /// its own (0, 0) is the output's: a window coordinate *is* an output
    /// coordinate here, and no offset arithmetic is needed.
    ///
    /// # Panics
    ///
    /// If the panel exposes no such probe point.
    #[must_use]
    pub fn point(&self, label: &str) -> (i32, i32) {
        let line = self.wait_for(&format!("probe {label} "));
        let fields: Vec<&str> = line.split_whitespace().collect();
        (
            fields[2].parse().expect("probe x"),
            fields[3].parse().expect("probe y"),
        )
    }

    /// `id`'s border box in output coordinates, as `(x, y, width, height)`.
    ///
    /// # Panics
    ///
    /// If the panel reports no allocation for `id`.
    #[must_use]
    pub fn allocation(&self, id: &str) -> (i32, i32, i32, i32) {
        let line = self.wait_for(&format!("alloc {id} "));
        let f: Vec<&str> = line.split_whitespace().collect();
        (
            parse_coord(f[2]),
            parse_coord(f[3]),
            parse_coord(f[4]),
            parse_coord(f[5]),
        )
    }

    /// The ids the report holds for direct children of `container`, in
    /// left-to-right order — the replacement for `shell_gtk.rs`'s `labels()`
    /// walk of a GTK widget tree.
    ///
    /// Membership is by prefix and geometry: `window_*`/`ws_*`/`history_*`
    /// ids are unique per entity, and an id whose box sits inside
    /// `container`'s box is one of its children. Ordered by `x` for a
    /// horizontal container and by `y` for a vertical one, which is decided by
    /// which of the container's dimensions is the larger.
    #[must_use]
    pub fn labels_under(&self, container: &str, prefix: &str) -> Vec<String> {
        let (cx, cy, cw, ch) = self.allocation(container);
        // The report is a sequence of *complete* per-frame snapshots, each
        // headed by its `frame N` line: `write_probe_report` dedups the whole
        // line set, so a block is written only when it changed, but it
        // contains every current id. Only the last block describes what is on
        // screen now. Scanning earlier blocks (the previous "latest wins per
        // id" walk) kept a removed id's stale box alive: a closed window's
        // `alloc window_1` from the frame that first drew it survived, and
        // once the surrounding layout shifted, that stale box could fall back
        // inside `container` and be counted as a live child. Reading the last
        // block only is what the absence assertions need.
        let lines = self.report();
        let start = lines
            .iter()
            .rposition(|l| l.starts_with("frame "))
            .map_or(0, |i| i + 1);
        let mut found: Vec<(i32, i32, String)> = Vec::new();
        for line in &lines[start..] {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() != 6 || f[0] != "alloc" || !f[1].starts_with(prefix) {
                continue;
            }
            let (x, y) = (parse_coord(f[2]), parse_coord(f[3]));
            if x >= cx && x < cx + cw && y >= cy && y < cy + ch {
                found.push((x, y, f[1].to_string()));
            }
        }
        if cw >= ch {
            found.sort_by_key(|(x, _, _)| *x);
        } else {
            found.sort_by_key(|(_, y, _)| *y);
        }
        found.into_iter().map(|(_, _, id)| id).collect()
    }

    /// Left-click at `(x, y)`.
    pub fn click(&mut self, x: i32, y: i32) {
        self.click_button(x, y, icedtea_ui::window::pointer::BTN_LEFT);
    }

    /// Press and release `button` at `(x, y)`.
    ///
    /// The settle between the motion and the button repeats
    /// `ui/tests/support/mod.rs`'s `Driver::move_to` rationale verbatim: the
    /// compositor's assignment of pointer focus to the surface under the
    /// cursor is not synchronous with the `motion_absolute` that triggers it,
    /// and `wlr_seat_pointer_notify_button` drops a button with no focused
    /// surface silently.
    ///
    /// 600ms, not 200ms: on a loaded dev box (software rendering, ~250ms
    /// panel frames) the motion→focus round trip was measured at ~530ms, so
    /// a 200ms settle pressed before focus was assigned and the click
    /// vanished without a trace (B1 Task 3 diagnosis). The extra 400ms costs
    /// seconds across the suite but buys clicks that actually land.
    ///
    /// Stays a fixed settle: focus assignment lives inside the compositor,
    /// so no pollable condition exists on the test side to wait on instead.
    pub fn click_button(&mut self, x: i32, y: i32, button: u32) {
        self.pointer
            .motion_absolute(f64::from(x), f64::from(y), self.output.0, self.output.1);
        self.pointer.frame();
        self.pointer.pump();
        for _ in 0..24 {
            std::thread::sleep(Duration::from_millis(25));
            self.pointer.pump();
        }
        self.pointer.button(button, true);
        self.pointer.frame();
        self.pointer.pump();
        std::thread::sleep(Duration::from_millis(25));
        self.pointer.button(button, false);
        self.pointer.frame();
        self.pointer.pump();
        std::thread::sleep(Duration::from_millis(25));
        self.pointer.pump();
    }

    /// Rest the pointer on a point of the output.
    pub fn hover(&mut self, x: i32, y: i32) {
        let (w, h) = self.output;
        self.pointer
            .motion_absolute(f64::from(x), f64::from(y), w, h);
        self.pointer.frame();
        self.pointer.pump();
    }

    /// Let `button` go right after what was before it.
    pub fn release_at_once(&mut self, button: u32) {
        self.pointer.button(button, false);
        self.pointer.frame();
        self.pointer.pump();
    }

    /// Press or release a button where the pointer is, after the time that takes to get there.
    pub fn button(&mut self, button: u32, is_pressed: bool) {
        for _ in 0..24 {
            std::thread::sleep(Duration::from_millis(25));
            self.pointer.pump();
        }
        self.pointer.button(button, is_pressed);
        self.pointer.frame();
        self.pointer.pump();
    }

    /// Turn the wheel by one notch, down, over a point of the output.
    pub fn wheel(&mut self, x: i32, y: i32) {
        self.hover(x, y);
        std::thread::sleep(Duration::from_millis(100));
        self.pointer.axis_discrete(0, 1);
        self.pointer.frame();
        self.pointer.pump();
    }

    /// One screencopy frame of the whole output.
    pub fn capture(&mut self) -> CapturedFrame {
        self.screencopy.capture()
    }

    /// How many consecutive identical captures [`Panel::capture_settled`]
    /// requires before it trusts the output has actually stopped changing.
    ///
    /// Live capture during Task 16 found a genuine plateau: two consecutive
    /// captures already read back byte-identical a moment after the report
    /// converged, then the very next capture changed anyway (`#workspaces`'s
    /// and `#windows`' buttons had not painted yet). A single repeat is not
    /// proof of settling, only of two frames landing inside the same
    /// composited-output tick; `STABLE_STREAK` at [`POLL`]'s cadence held
    /// for the remainder of a multi-second observation window in every case
    /// this module hit, well past where the true plateau above broke.
    const STABLE_STREAK: u32 = 10;

    /// A screencopy frame taken only once the compositor's own output has
    /// stopped changing — [`STABLE_STREAK`] consecutive captures with
    /// identical bytes, not merely two.
    ///
    /// `wait_until`/`wait_for` confirm the panel's *report* converged (its
    /// `on_frame` hook ran and published the laid-out geometry), but
    /// publishing that report and the corresponding surface commit actually
    /// reaching a composited output frame are two different events with a
    /// gap between them (observed live: several hundred milliseconds after
    /// the report already read as converged, a screencopy capture still
    /// showed the *previous* layout's buttons in the *previous* positions —
    /// and, more surprisingly, that stale frame could itself repeat
    /// byte-for-byte across a couple of captures before the real one
    /// landed, defeating a naive "two in a row" check). A rest-state gate
    /// that samples pixels — unlike every other gate in this file, which
    /// only ever reads the report or clicks a point — has to wait out that
    /// gap itself, the same way
    /// `a_focused_window_button_looks_different_from_an_unfocused_one`
    /// already resamples in a loop rather than trusting a single capture.
    ///
    /// # Panics
    ///
    /// If the output never holds [`STABLE_STREAK`] identical captures in a
    /// row within [`timeout()`].
    pub fn capture_settled(&mut self) -> CapturedFrame {
        let deadline = Instant::now() + timeout();
        let mut previous = self.capture();
        let mut streak = 1u32;
        while Instant::now() < deadline {
            std::thread::sleep(POLL);
            let next = self.capture();
            if next.bytes == previous.bytes {
                streak += 1;
                if streak >= Self::STABLE_STREAK {
                    return next;
                }
            } else {
                streak = 1;
            }
            previous = next;
        }
        panic!("the output never settled within {:?}", timeout());
    }

    #[must_use]
    pub fn background(&self) -> (u8, u8, u8) {
        self.background
    }

    /// Change the output that the bar is on, and wait until the bar spans what it is then.
    ///
    /// # Panics
    ///
    /// If it does not within [`timeout()`].
    pub fn change_output(&mut self, change: OutputChange) {
        let socket = &self.compositor.socket;
        let name = OutputManagerClient::outputs(socket).remove(0).name;
        OutputManagerClient::apply(socket, &name, change);
        let (width, height) = self.compositor.output_size();
        self.output = (width as u32, height as u32);
        self.wait_until(
            |lines| {
                let bar = lines.iter().rev().find(|l| l.starts_with("alloc bar "));
                bar.and_then(|l| l.split_whitespace().nth(4)?.parse::<f32>().ok())
                    .is_some_and(|w| (w - width as f32).abs() <= 2.0)
            },
            "the bar spans the output as it is now",
        );
    }

    #[must_use]
    pub fn output(&self) -> (u32, u32) {
        self.output
    }
}

/// Parse one `alloc`/`probe` coordinate field.
///
/// The report writes each box as a laid-out `f32` (`ui/src/view/app.rs`'s
/// `probe_report_lines`), so a whole number arrives as `28` and a fractional
/// one as `27.5`; both must round to the same integer output pixel a pointer
/// can be aimed at. A bare `str::parse::<i32>` would reject the second form.
#[must_use]
fn parse_coord(field: &str) -> i32 {
    if let Ok(n) = field.parse::<i32>() {
        return n;
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a laid-out coordinate is within i32 by construction"
    )]
    field
        .parse::<f32>()
        .map(|v| v.round() as i32)
        .unwrap_or_else(|_| panic!("unparseable report coordinate {field:?}"))
}

/// The RGB of `(x, y)` in a captured frame, or `None` outside it.
#[must_use]
pub fn pixel(frame: &CapturedFrame, x: u32, y: u32) -> Option<(u8, u8, u8)> {
    icedtea_ui::shm::pixel_rgb(frame.format, &frame.bytes, frame.stride, x, y)
}

/// How far apart two channel bytes may be and still count as the same colour
/// on a screencopy capture — `ui/tests/support/mod.rs`'s constant, for the
/// same format-conversion reason.
pub const SCREENCOPY_TOLERANCE: u8 = 12;

/// Whether `a` and `b` are the same colour within [`SCREENCOPY_TOLERANCE`].
#[must_use]
pub fn same(a: (u8, u8, u8), b: (u8, u8, u8)) -> bool {
    let close =
        |p: u8, q: u8| i32::from(p).abs_diff(i32::from(q)) <= u32::from(SCREENCOPY_TOLERANCE);
    close(a.0, b.0) && close(a.1, b.1) && close(a.2, b.2)
}

/// Whether anything inside `rect` differs from `background`.
#[must_use]
pub fn paints_something(
    frame: &CapturedFrame,
    rect: (i32, i32, i32, i32),
    background: (u8, u8, u8),
) -> bool {
    let (x, y, w, h) = rect;
    if w <= 0 || h <= 0 {
        return false;
    }
    (y..y + h).any(|py| {
        (x..x + w)
            .any(|px| pixel(frame, px as u32, py as u32).is_some_and(|got| !same(got, background)))
    })
}

// --- fixtures, verbatim from `tests/shell_gtk.rs` -------------------------

#[must_use]
pub fn win(id: u32, title: &str) -> WindowInfo {
    WindowInfo {
        id: WindowId(id),
        app_id: "app".into(),
        title: title.into(),
        pid: 0,
        workspace: 0,
        geometry: Rectangle {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
        maximized: false,
        minimized: false,
        fullscreen: false,
        focused: false,
        attention: false,
    }
}

#[must_use]
pub fn snapshot(windows: Vec<WindowInfo>, workspaces: Vec<WorkspaceInfo>) -> Snapshot {
    Snapshot {
        seq: 1,
        windows,
        workspaces,
        active_workspace: 0,
        ime_active: false,
        keyboard_layout: None,
        shortcuts_inhibited: false,
        cursor_visible: false,
        cursor_pos: None,
        touch_active: false,
    }
}

#[must_use]
pub fn clip_entry(id: u64, preview: &str) -> ClipEntry {
    ClipEntry {
        id,
        kind: ClipKind::Text,
        preview: preview.into(),
        mime: "text/plain".into(),
        pinned: false,
        source_app: None,
    }
}

/// The nodes of the last frame in a report, each with its middle.
#[must_use]
pub fn nodes(report: &Path) -> Vec<(String, (f64, f64))> {
    let report = report::read(report).unwrap_or_default();
    let last = report.rfind("frame ").map_or("", |start| &report[start..]);
    let node = |line: &str| {
        let mut words = line.strip_prefix("alloc ")?.split_whitespace();
        let id = words.next()?.to_string();
        let mut next = || words.next()?.parse::<f64>().ok();
        let (x, y, width, height) = (next()?, next()?, next()?, next()?);
        Some((id, (x + width / 2.0, y + height / 2.0)))
    };
    last.lines().filter_map(node).collect()
}

/// The middle of the node in the last frame of a report.
#[must_use]
pub fn middle(report: &Path, id: &str) -> Option<(f64, f64)> {
    let mut nodes = nodes(report).into_iter();
    nodes.find(|(other, _)| other == id).map(|(_, at)| at)
}

/// What `poll` finds, once it does. The time is for a machine that is busy with much else.
///
/// # Panics
///
/// If it finds nothing in that time.
pub fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if let Some(found) = poll() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The Start menu of a real shell that is alone on its compositor, with the pointer that opens it.
pub struct StartMenu {
    pointer: std::cell::RefCell<VirtualPointerClient>,
    screen: std::cell::RefCell<ScreencopyClient>,
    width: u32,
    height: u32,
    /// The middle of the button in the bar.
    start: (f64, f64),
    /// What the menu reports.
    pub report: PathBuf,
}

impl StartMenu {
    /// Wait for the bar of the shell that writes `report`.
    ///
    /// # Panics
    ///
    /// If it does not come.
    #[must_use]
    pub fn new(compositor: &Compositor, report: &Path) -> Self {
        let (width, height) = compositor.output_size();
        let mut menu = Self {
            pointer: VirtualPointerClient::spawn(&compositor.socket).into(),
            screen: ScreencopyClient::spawn(&compositor.socket).into(),
            width: width as u32,
            height: height as u32,
            start: (0.0, 0.0),
            report: report.with_extension("launchers"),
        };
        menu.start = wait_for("Start in its place", || {
            // It is elsewhere in the bar's first frame.
            let (x, y) = middle(report, "start").filter(|(x, _)| *x < 100.0)?;
            // The bar is 40 px high unless the user has it otherwise.
            let y = f64::from(height) - 40.0 + y;
            menu.is_covered(1, menu.height - 2).then_some((x, y))
        });
        menu
    }

    /// What is on the screen.
    pub fn capture(&self) -> CapturedFrame {
        self.screen.borrow_mut().capture()
    }

    /// Whether something is on the screen there, which is not the desktop.
    fn is_covered(&self, x: u32, y: u32) -> bool {
        let now = self.capture();
        // Nothing is ever shown there.
        pixel(&now, x, y) != pixel(&now, self.width - 1, 0)
    }

    /// Whether the menu is on the screen.
    pub fn is_open(&self) -> bool {
        // In its rail, high above the bar: a tooltip of that does not get there.
        self.is_covered(2, self.height / 2)
    }

    /// Click with the left button.
    pub fn click(&self, x: f64, y: f64) {
        let mut pointer = self.pointer.borrow_mut();
        pointer.motion_absolute(x, y, self.width, self.height);
        pointer.frame();
        for is_down in [true, false] {
            pointer.button(0x110, is_down);
            pointer.frame();
        }
        pointer.pump();
    }

    /// Go there, and then have the left button pressed or not, if either.
    pub fn go(&self, (x, y): (f64, f64), is_pressed: Option<bool>) {
        let mut pointer = self.pointer.borrow_mut();
        pointer.motion_absolute(x, y, self.width, self.height);
        pointer.frame();
        if let Some(is_pressed) = is_pressed {
            pointer.button(0x110, is_pressed);
            pointer.frame();
        }
        pointer.pump();
    }

    /// Open it with one click on Start, once the last one is gone. A second click would close it,
    /// however late it comes.
    ///
    /// # Panics
    ///
    /// If the last one stays, or none comes.
    pub fn open(&self, step: &str) {
        // The click would close one that is still there.
        wait_for(&format!("the last menu to be gone before {step}"), || {
            (!self.is_open()).then_some(())
        });
        let _ = std::fs::remove_file(&self.report);
        self.click(self.start.0, self.start.1);
        // It is laid out before it is on the screen, and a click until then is one beside it, which
        // closes it.
        wait_for(&format!("the menu with {step}"), || {
            middle(&self.report, "launcher_power")?;
            self.is_open().then_some(())
        });
    }
}

/// Write `frame` to `path` as a picture that ImageMagick reads.
///
/// # Panics
///
/// If it cannot be written.
pub fn write_ppm(frame: &CapturedFrame, path: &Path) {
    let mut out = format!("P6 {} {} 255\n", frame.width, frame.height).into_bytes();
    for y in 0..frame.height {
        for x in 0..frame.width {
            let (r, g, b) = pixel(frame, x, y).unwrap_or_default();
            out.extend([r, g, b]);
        }
    }
    std::fs::write(path, out).expect("write the picture");
}
