//! The user's folders in the Start menu of the real shell.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, ScreencopyClient, VirtualPointerClient};

mod support;
use support::{TempDir, middle, nodes, write_ppm};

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
/// With `ICEDTEA_PICTURES` set to a directory it leaves a picture of each menu there.
// Mutation check: leave out `folders.open` in `run_surface`.
#[test]
fn the_menu_has_the_folders_of_the_user_and_opens_them() {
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
        "#!/bin/sh\nprintf %s \"$1\" > '{}'\n",
        path("opened").display()
    );
    std::fs::write(path("bin/xdg-open"), opener).expect("an opener");
    let runs = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(path("bin/xdg-open"), runs).expect("an opener");
    let tools = std::env::var("PATH").unwrap_or_default();
    std::os::unix::fs::symlink("/usr/share/icons", path("icons")).expect("a link");

    let compositor = Compositor::spawn();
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
        // No bus, or it waits for a compositor there.
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("RUST_LOG", "error")
        .spawn()
        .expect("the shell");
    let _shell = Killed(shell);
    let mut pointer = VirtualPointerClient::spawn(&compositor.socket);
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    let (width, height) = compositor.output_size();
    let (width, height) = (width as u32, height as u32);
    let mut click = |x: f64, y: f64| {
        pointer.motion_absolute(x, y, width, height);
        pointer.frame();
        for is_down in [true, false] {
            pointer.button(0x110, is_down);
            pointer.frame();
        }
        pointer.pump();
    };
    let menu = report.with_extension("launchers");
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
        for (at, (_, name, _)) in all.iter().enumerate() {
            if !there.contains(&at) {
                let _ = std::fs::remove_dir(path(name));
            }
        }
        let _ = std::fs::remove_file(&menu);
        let expected = there.iter().map(|at| all[*at].2);
        let expected: Vec<_> = expected.chain(["files", "settings"]).collect();
        wait_for(&format!("the menu with {step}"), || {
            // It is elsewhere in the bar's first frame.
            let (x, y) = middle(&report, "start")?;
            click(x, f64::from(height) - 40.0 + y);
            // A second click would close it.
            (0..3000)
                .any(|_| {
                    std::thread::sleep(Duration::from_millis(1));
                    middle(&menu, "launcher_power").is_some()
                })
                .then_some(())
        });
        let places = wait_for(step, || {
            let rail = in_rail()?;
            let ids = rail.iter().map(|(id, _)| id);
            ids.eq(expected.iter()).then_some(rail)
        });
        if let Some(dir) = std::env::var_os("ICEDTEA_PICTURES") {
            std::thread::sleep(Duration::from_secs(2));
            write_ppm(
                &screen.capture(),
                &Path::new(&dir).join(format!("{step}.ppm")),
            );
        }
        // The menu is at the left, above the bar, with its shadow's room at the top.
        let surface = f64::from(icedtea_shell::launcher_view::SURFACE_SIZE.1);
        // The last folder, or Files.
        let (_, (x, y)) = places[there.len().saturating_sub(1)];
        let bar = f64::from(height) - surface - 28.0;
        let wanted = match there.last() {
            Some(at) => path(all[*at].1),
            None => home.path().to_path_buf(),
        };
        // It is laid out before it is on the screen, and a click until then is not for it.
        let opened = wait_for("a folder to open", || {
            click(x, bar + y);
            std::thread::sleep(Duration::from_millis(200));
            let opened = std::fs::read_to_string(path("opened")).ok()?;
            (!opened.is_empty()).then_some(opened)
        });
        assert_eq!(Path::new(&opened), wanted, "{step}");
        std::fs::remove_file(path("opened")).expect("removed");
        std::thread::sleep(Duration::from_millis(500));
    }
}
