//! The user's folders in the Start menu of the real shell.

use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, ScreencopyClient, VirtualPointerClient};

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;
mod support;
use support::{TempDir, middle, nodes, pixel, write_ppm};

/// Hears what the user is notified of: the title and the text.
struct Notified(std::sync::mpsc::Sender<(String, String)>);

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notified {
    #[expect(clippy::too_many_arguments, reason = "the interface has them")]
    fn notify(
        &self,
        _app: String,
        _replaces: u32,
        _icon: String,
        title: String,
        text: String,
        _actions: Vec<String>,
        _hints: std::collections::HashMap<String, zbus::OwnedVariant>,
        _timeout: i32,
    ) -> u32 {
        let _ = self.0.send((title, text));
        1
    }
}

/// It ends with the test.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(found) = poll() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The rail has what the user's file has and there is, in its order, and a click opens the folder.
///
/// If there is no program for it the user is told so, though the menu has closed.
///
/// With `ICEDTEA_PICTURES` set to a directory it leaves a picture of each menu there.
// Mutation checks: leave out `folders.open` or `opener.menu_opened` in `run_surface`; do not notify.
#[test]
fn the_menu_has_the_folders_of_the_user_and_opens_them() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    private_bus::point_session_bus_at(&bus.address);
    let all = [
        ("DOCUMENTS", "Dokumente", "documents"),
        ("DOWNLOAD", "Downloads", "downloads"),
        ("MUSIC", "Musik", "music"),
        ("PICTURES", "Bilder", "pictures"),
        ("VIDEOS", "Videos", "videos"),
    ];
    let home = TempDir::new("folders");
    let path = |name: &str| home.path().join(name);
    let mut file = String::new();
    for (key, name, _) in all {
        file += &format!("XDG_{key}_DIR=\"$HOME/{name}\"\n");
        std::fs::create_dir(path(name)).expect("a folder");
    }
    std::fs::write(path("user-dirs.dirs"), file).expect("the file");
    std::fs::create_dir(path("bin")).expect("a dir");
    let opener = format!(
        "#!/bin/sh\nprintf %s \"$1\" > '{}'\nwhile [ -e '{}' ]; do sleep 0.02; done\n\
         [ ! -e '{}' ] || exit 3\n",
        path("opened").display(),
        path("holds").display(),
        path("no-program").display()
    );
    std::fs::write(path("bin/xdg-open"), opener).expect("an opener");
    let runs = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(path("bin/xdg-open"), runs).expect("an opener");
    let tools = std::env::var("PATH").unwrap_or_default();
    std::os::unix::fs::symlink("/usr/share/icons", path("icons")).expect("a link");

    let (tx, notices) = std::sync::mpsc::channel();
    let builder = zbus::connection::Builder::session()
        .serve_at(icedtea_contract::NOTIF_PATH, Notified(tx))
        .name(icedtea_contract::NOTIF_BUS_NAME);
    let _notified = icedtea_bus::connect(builder).expect("a connection");

    let compositor = Compositor::spawn();
    // The shell ends without it.
    let (_service, _emitter) = icedtea_compositor::dbus::spawn_service(
        compositor.events.clone(),
        compositor.commands.clone(),
        crossbeam_channel::never(),
        compositor.wake_handle(),
    );
    let report = path("report");
    let shell = Command::new(env!("CARGO_BIN_EXE_icedtea-shell"))
        .env("XDG_RUNTIME_DIR", icedtea_harness::runtime_dir())
        .env("WAYLAND_DISPLAY", &compositor.socket)
        .env("HOME", home.path())
        .env("USER", "me")
        .env("PATH", format!("{}:{tools}", path("bin").display()))
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_DATA_DIRS", home.path())
        .env("ICEDTEA_PROBE_REPORT", &report)
        .env("RUST_LOG", "error")
        .spawn()
        .expect("the shell");
    let _shell = Killed(shell);
    let pointer = RefCell::new(VirtualPointerClient::spawn(&compositor.socket));
    let screen = RefCell::new(ScreencopyClient::spawn(&compositor.socket));
    let (width, height) = compositor.output_size();
    let (width, height) = (width as u32, height as u32);
    let click = |x: f64, y: f64| {
        let mut pointer = pointer.borrow_mut();
        pointer.motion_absolute(x, y, width, height);
        pointer.frame();
        for is_down in [true, false] {
            pointer.button(0x110, is_down);
            pointer.frame();
        }
        pointer.pump();
    };
    let menu = report.with_extension("launchers");
    // The menu is at the left, above the bar, with its shadow's room at the top.
    let surface = f64::from(icedtea_shell::launcher_view::SURFACE_SIZE.1);
    let bar = f64::from(height) - surface - 28.0;
    // Whether something is on the screen there, which is not the desktop.
    let is_covered = |x: u32, y: u32| {
        let now = screen.borrow_mut().capture();
        // Nothing is ever shown there.
        pixel(&now, x, y) != pixel(&now, width - 1, 0)
    };
    // In the menu's rail, high above the bar: a tooltip of that does not get there.
    let in_menu = (2, height / 2);
    let start = wait_for("Start in its place", || {
        // It is elsewhere in the bar's first frame.
        let (x, y) = middle(&report, "start").filter(|(x, _)| *x < 100.0)?;
        is_covered(1, height - 2).then_some((x, f64::from(height) - 40.0 + y))
    });
    let open_menu = |step: &str| {
        // The click would close one that is still there.
        wait_for("the last menu to be gone", || {
            (!is_covered(in_menu.0, in_menu.1)).then_some(())
        });
        let _ = std::fs::remove_file(&menu);
        click(start.0, start.1);
        // It is laid out before it is on the screen, and a click until then is one beside it, which
        // closes it.
        wait_for(&format!("the menu with {step}"), || {
            middle(&menu, "launcher_power")?;
            is_covered(in_menu.0, in_menu.1).then_some(())
        });
    };
    // The rail's buttons but for Power, which is the last: with it they are all there.
    let in_rail = || {
        let mut nodes = nodes(&menu);
        nodes.iter().find(|(id, _)| id == "launcher_power")?;
        nodes.retain_mut(|(id, _)| match id.strip_prefix("launcher_rail_") {
            Some(button) if button != "actions" && button != "spacer" => {
                *id = button.to_string();
                true
            }
            _ => false,
        });
        Some(nodes)
    };

    // All of them, some, and none.
    let steps: [(&str, &[usize]); 3] =
        [("five", &[0, 1, 2, 3, 4]), ("two", &[0, 2]), ("none", &[])];
    for (step, there) in steps {
        if step == "two" {
            std::fs::write(path("no-program"), "").expect("a file");
        }
        for (at, (_, name, _)) in all.iter().enumerate() {
            if !there.contains(&at) {
                let _ = std::fs::remove_dir(path(name));
            }
        }
        open_menu(step);
        let expected = there.iter().map(|at| all[*at].2);
        let expected: Vec<_> = expected.chain(["files", "settings"]).collect();
        let places = wait_for(step, || {
            let rail = in_rail()?;
            let ids = rail.iter().map(|(id, _)| id);
            ids.eq(expected.iter()).then_some(rail)
        });
        if let Some(dir) = std::env::var_os("ICEDTEA_PICTURES") {
            std::thread::sleep(Duration::from_secs(2));
            write_ppm(
                &screen.borrow_mut().capture(),
                &Path::new(&dir).join(format!("{step}.ppm")),
            );
        }
        // The last folder, or Files.
        let (_, (x, y)) = places[there.len().saturating_sub(1)];
        let wanted = match there.last() {
            Some(at) => path(all[*at].1),
            None => home.path().to_path_buf(),
        };
        click(x, bar + y);
        let opened = wait_for("a folder to open", || {
            let opened = std::fs::read_to_string(path("opened")).ok()?;
            (!opened.is_empty()).then_some(opened)
        });
        assert_eq!(Path::new(&opened), wanted, "{step}");
        std::fs::remove_file(path("opened")).expect("removed");
        if step == "five" {
            assert!(notices.try_recv().is_err(), "it was opened");
        } else {
            let (title, text) = notices.recv_timeout(Duration::from_secs(60)).expect("news");
            let name = wanted.file_name().expect("a name").to_string_lossy();
            assert_eq!(title, format!("Could not open {name}"));
            assert_eq!(
                text,
                "No program could open it; one for folders may not be installed."
            );
        }
    }

    // By the time that it is known another menu is open, which says so itself.
    std::fs::write(path("holds"), "").expect("a file");
    open_menu("a slow opener");
    let (x, y) = middle(&menu, "launcher_rail_files").expect("in the rail");
    click(x, bar + y);
    wait_for("Files to open", || path("opened").exists().then_some(()));
    open_menu("another menu");
    assert!(middle(&menu, "launcher_status").is_none(), "not yet");
    std::fs::remove_file(path("holds")).expect("removed");
    wait_for("the line", || middle(&menu, "launcher_status"));
    assert!(notices.try_recv().is_err(), "once is enough");
}
