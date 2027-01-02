//! The program in a compositor, with a home of its own.
#![allow(dead_code, reason = "not every test needs all of it")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, VirtualKeyboardClient, VirtualPointerClient};
use icedtea_registry_schema::ColorScheme;

/// However busy the machine is.
pub const LONG: Duration = Duration::from_secs(60);
pub const POLL: Duration = Duration::from_millis(20);
pub const LEFT: u32 = 0x110;
pub const RIGHT: u32 = 0x111;
/// The title bar that the compositor draws.
const TITLE_PX: i32 = 28;

/// A window of the program.
pub struct Files {
    pub child: Child,
    dir: tempfile::TempDir,
    pointer: VirtualPointerClient,
    pub keyboard: VirtualKeyboardClient,
    screen: (u32, u32),
    origin: (i32, i32),
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Files {
    /// One on the home that `fill` has filled.
    pub fn open(compositor: &Compositor, scheme: ColorScheme, fill: impl FnOnce(&Path)) -> Self {
        Self::start(compositor, scheme, true, fill)
    }

    /// The same. Without `tells` it does not say where its nodes are, which takes time.
    pub fn start(
        compositor: &Compositor,
        scheme: ColorScheme,
        tells: bool,
        fill: impl FnOnce(&Path),
    ) -> Self {
        let bus = icedtea_harness::NO_SUCH_BUS;
        Self::start_on(bus, compositor, scheme, tells, fill)
    }

    /// The same, on this session bus. What is beside the home is the user's data folder.
    pub fn start_on(
        bus: &str,
        compositor: &Compositor,
        scheme: ColorScheme,
        tells: bool,
        fill: impl FnOnce(&Path),
    ) -> Self {
        let dir = tempfile::tempdir().expect("a directory");
        let home = dir.path().join("home");
        std::fs::create_dir(&home).expect("made");
        fill(&home);
        let db = dir.path().join("registry.redb");
        {
            let schema = icedtea_registry_schema::schema();
            let store = icedtea_registry::Store::open(&db, schema).expect("a registry");
            let store = std::sync::Arc::new(std::sync::Mutex::new(store));
            let registry = icedtea_registry::Registry::direct(store);
            let mut config = icedtea_registry_schema::default_config();
            config.appearance.color_scheme = scheme;
            config.save(&registry).expect("saved");
        }
        let child = program(dir.path(), bus, compositor, tells);
        let screen = compositor.output_size();
        let mut files = Self {
            child,
            dir,
            pointer: compositor.pointer(),
            keyboard: compositor.keyboard(),
            screen: (screen.0 as u32, screen.1 as u32),
            origin: (0, 0),
        };
        files.find(compositor);
        files
    }

    /// Close the window, with which the program ends.
    pub fn close(&mut self, compositor: &Compositor) {
        // The button of the title bar, which is above what is the program's own.
        let width = compositor.snapshot().windows[0].geometry.width as f32;
        self.click_at((width - 20.0, -14.0), LEFT, 1);
        let ended = until("end", || self.child.try_wait().expect("a child"));
        assert!(ended.success(), "{ended}");
    }

    /// Start it again, with the home and the settings as they are now.
    pub fn again(&mut self, compositor: &Compositor) {
        let _ = std::fs::remove_file(self.dir.path().join("report"));
        let bus = icedtea_harness::NO_SUCH_BUS;
        self.child = program(self.dir.path(), bus, compositor, true);
        self.find(compositor);
    }

    /// Press `key` while `with` is held.
    pub fn chord(&mut self, with: u32, key: u32) {
        self.keyboard.key_down(with);
        self.keyboard.key_press(key);
        self.keyboard.key_up(with);
    }

    /// Type this on a keyboard of the US.
    pub fn type_text(&mut self, text: &str) {
        const SHIFT: u32 = 42;
        const ROWS: [(u32, &str); 4] = [
            (2, "1234567890-="),
            (16, "qwertyuiop[]"),
            (30, "asdfghjkl;'`"),
            (44, "zxcvbnm,./"),
        ];
        for c in text.chars() {
            let (plain, is_shifted) = match c {
                '~' => ('`', true),
                c => (c.to_ascii_lowercase(), c.is_ascii_uppercase()),
            };
            let on = ROWS
                .iter()
                .find_map(|(first, row)| Some(first + row.find(plain)? as u32));
            let key = match plain {
                ' ' => 57,
                _ => on.unwrap_or_else(|| panic!("no key for {c:?}")),
            };
            match is_shifted {
                true => self.chord(SHIFT, key),
                false => self.keyboard.key_press(key),
            }
            self.keyboard.pump();
        }
    }

    /// Where its window is by now.
    pub fn find(&mut self, compositor: &Compositor) {
        let geometry = until("a window", || {
            let windows = compositor.snapshot().windows.into_iter();
            let mut ours = windows.filter(|window| window.app_id == "org.icedtea.Files");
            ours.next().map(|window| window.geometry)
        });
        self.origin = (geometry.x, geometry.y + TITLE_PX);
    }

    /// How large the screen is by now, as windows count.
    pub fn screen_is(&mut self, width: u32, height: u32) {
        self.screen = (width, height);
    }

    pub fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    /// Where the node of this id is by now, in the window. One that was in an earlier frame only is
    /// gone.
    pub fn place(&self, id: &str) -> Option<[f32; 4]> {
        let report = icedtea_ui::report::read(&self.dir.path().join("report")).ok()?;
        let frame = report.lines().rev();
        let frame = frame.take_while(|line| !line.starts_with("frame "));
        let mut lines = frame.filter_map(|line| line.strip_prefix("alloc ")?.strip_prefix(id));
        lines.find_map(|rest| {
            let numbers = rest.strip_prefix(' ')?.split(' ');
            let numbers: Result<Vec<f32>, _> = numbers.map(str::parse).collect();
            <[f32; 4]>::try_from(numbers.ok()?).ok()
        })
    }

    pub fn wait_for(&self, id: &str) -> [f32; 4] {
        until(id, || self.place(id))
    }

    /// Press `button` once in the middle of the node of this id, or `times` in a row.
    pub fn click(&mut self, id: &str, button: u32, times: usize) {
        let [x, y, w, h] = self.wait_for(id);
        self.click_at((x + w / 2.0, y + h / 2.0), button, times);
    }

    /// A right click on the icon of the node of this id: a row is empty beside its name.
    pub fn ask(&mut self, id: &str) -> (f32, f32) {
        let [x, y, _, h] = self.wait_for(id);
        let at = (x + 24.0, y + h / 2.0);
        self.click_at(at, RIGHT, 1);
        at
    }

    pub fn click_at(&mut self, at: (f32, f32), button: u32, times: usize) {
        self.point_at(at);
        for _ in 0..times {
            self.press(button);
        }
    }

    /// A click where the pointer is.
    pub fn press(&mut self, button: u32) {
        for is_down in [true, false] {
            self.pointer.button(button, is_down);
            self.pointer.frame();
            self.pointer.pump();
            std::thread::sleep(POLL);
        }
    }
}

impl Files {
    pub fn point_at(&mut self, (x, y): (f32, f32)) {
        let x = f64::from(self.origin.0) + f64::from(x);
        let y = f64::from(self.origin.1) + f64::from(y);
        // Who has the pointer is settled a little later.
        for _ in 0..8 {
            let (width, height) = self.screen;
            self.pointer.motion_absolute(x, y, width, height);
            self.pointer.frame();
            self.pointer.pump();
            std::thread::sleep(POLL);
        }
    }

    /// Turn the wheel by so many notches.
    pub fn turn(&mut self, notches: i32) {
        self.pointer.axis_discrete(0, notches);
        self.pointer.frame();
        self.pointer.pump();
    }

    /// How long its threads have been on a processor.
    pub fn busy(&self) -> Duration {
        let tasks = format!("/proc/{}/task", self.child.id());
        let of = |task: std::fs::DirEntry| {
            let times = std::fs::read_to_string(task.path().join("schedstat")).ok()?;
            times.split(' ').next()?.parse::<u64>().ok()
        };
        let tasks = std::fs::read_dir(tasks).expect("it runs").flatten();
        Duration::from_nanos(tasks.filter_map(of).sum())
    }
}

/// The program, whose home is in `dir`, and its settings beside that.
fn program(dir: &Path, bus: &str, compositor: &Compositor, tells: bool) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_icedtea-files"));
    if tells {
        command.env("ICEDTEA_PROBE_REPORT", dir.join("report"));
    }
    command
        .env("HOME", dir.join("home"))
        .env("WAYLAND_DISPLAY", &compositor.socket)
        .env("XDG_RUNTIME_DIR", icedtea_harness::runtime_dir())
        .env("XDG_CONFIG_HOME", dir)
        .env("XDG_DATA_HOME", dir)
        .env("ICEDTEA_REGISTRY_DB", dir.join("registry.redb"))
        .env("DBUS_SESSION_BUS_ADDRESS", bus)
        .env_remove("ICEDTEA_UI_THEME")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("it starts")
}

/// What `look` finds, once it does.
pub fn until<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(start.elapsed() < LONG, "no {what}");
        std::thread::sleep(POLL);
    }
}

/// A home as in the mockup.
pub fn fill(home: &Path) {
    for folder in [
        "Documents",
        "Downloads",
        "Music",
        "Pictures/Holiday",
        "Videos",
    ] {
        std::fs::create_dir_all(home.join(folder)).expect("made");
    }
    let wallpapers = concat!(env!("CARGO_MANIFEST_DIR"), "/../session/assets/wallpapers");
    for (name, from) in [
        ("beach-07.png", "waves-light.png"),
        ("evening.png", "waves-dark.png"),
        ("lake.png", "ripples-light.png"),
        ("night-walk.png", "ripples-dark.png"),
        ("studio.png", "ice-cubes-light.png"),
    ] {
        let from = Path::new(wallpapers).join(from);
        std::fs::copy(from, home.join("Pictures").join(name)).expect("copied");
    }
    std::fs::write(home.join("notes.txt"), "x".repeat(4000)).expect("written");
}
