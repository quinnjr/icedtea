//! The user's folders in the Start menu of the real shell.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

use icedtea_harness::Compositor;

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;
mod support;
use support::{StartMenu, TempDir, middle, nodes, wait_for, write_ppm};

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

/// The rail has what the user's file has and there is, in its order, and a click opens the folder.
///
/// If there is no program for folders our own one opens it, and if none can the user is told so,
/// though the menu has closed.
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
    let knows = format!(
        "#!/bin/sh\n[ -e '{}' ] || echo theirs.desktop\n",
        path("no-default").display()
    );
    let ours = format!(
        "#!/bin/sh\nprintf %s \"$1\" > '{}'\n",
        path("ours").display()
    );
    for (name, script) in [
        ("bin/xdg-open", opener),
        ("bin/xdg-mime", knows),
        ("bin/icedtea-files", ours),
    ] {
        std::fs::write(path(name), script).expect("a program");
        let runs = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(path(name), runs).expect("it can be run");
    }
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
    let start_menu = StartMenu::new(&compositor, &report);
    let click = |x, y| start_menu.click(x, y);
    let open_menu = |step| start_menu.open(step);
    let menu = start_menu.report.clone();
    // The menu is at the left, above the bar, with its shadow's room at the top.
    let surface = f64::from(icedtea_shell::launcher_view::SURFACE_SIZE.1);
    let bar = f64::from(compositor.output_size().1) - surface - 28.0;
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
                &start_menu.capture(),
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

    // Where no program is for folders, our own one is.
    std::fs::write(path("no-default"), "").expect("a file");
    open_menu("our own");
    let (x, y) = middle(&menu, "launcher_rail_files").expect("in the rail");
    click(x, bar + y);
    let opened = wait_for("our own file manager", || {
        let opened = std::fs::read_to_string(path("ours")).ok()?;
        (!opened.is_empty()).then_some(opened)
    });
    assert_eq!(Path::new(&opened), home.path());
    assert!(!path("opened").exists(), "not with both");
    std::fs::remove_file(path("no-default")).expect("removed");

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
