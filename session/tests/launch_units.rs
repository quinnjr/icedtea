//! Every session unit is validated by systemd itself. `systemd-analyze
//! verify` catches ordering/dependency typos, unknown directives, and
//! missing `[Unit]` sections — the mistakes a hand-written unit file makes.
//! Skipped visibly where systemd-analyze is absent (non-systemd CI), the
//! same skip-don't-fail discipline the rest of the suite uses.

use std::path::{Path, PathBuf};
use std::process::Command;

fn units_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("launch/units")
}

fn unit_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(units_dir())
        .expect("units dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("service") | Some("target")
            )
        })
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no unit files found");
    files
}

#[test]
fn every_unit_verifies_under_systemd() {
    if Command::new("systemd-analyze")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("SKIP: systemd-analyze not available");
        return;
    }
    let files = unit_files();
    let mut cmd = Command::new("systemd-analyze");
    cmd.arg("--user").arg("verify");
    for f in &files {
        cmd.arg(f);
    }
    let out = cmd.output().expect("run systemd-analyze");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "systemd-analyze verify failed:\n{stderr}"
    );
    // Unknown keys are warnings, not errors: verify still exits 0. Fail
    // explicitly so a misplaced directive (e.g. RequiredBy= in [Unit]) cannot
    // slip through a green `status.success()`.
    assert!(
        !stderr.contains("Unknown key") && !stderr.contains("ignoring"),
        "systemd-analyze verify ignored a directive:\n{stderr}"
    );
}

#[test]
fn the_target_pulls_in_every_component() {
    let target =
        std::fs::read_to_string(units_dir().join("icedtea-session.target")).expect("target file");
    // The compositor is the one hard dependency: a desktop without a
    // compositor is no session. Not BindsTo=, which ends the target while a
    // crashed compositor's apps are being killed, before its restart.
    assert!(
        target
            .lines()
            .any(|line| line == "Requires=icedtea-compositor.service")
            && !target
                .lines()
                .any(|line| line.starts_with("BindsTo=") && line.contains("icedtea")),
        "the session target must need the compositor, and outlive its crash"
    );
    for unit in [
        "icedtea-registryd.service",
        "icedtea-wayland-env.service",
        "icedtea-user-dirs.service",
        "icedtea-notifications.service",
        "icedtea-clipboard.service",
        "icedtea-session.service",
        "icedtea-system.service",
        "icedtea-shell.service",
    ] {
        assert!(
            target.contains(&format!("Wants={unit}")),
            "the session target must want {unit}"
        );
    }
}

/// The portal starts in a graphical session only, which this has to be then. `launch_session.rs`
/// has systemd do it.
#[test]
fn the_target_is_a_graphical_session() {
    let target =
        std::fs::read_to_string(units_dir().join("icedtea-session.target")).expect("target file");
    for line in [
        "BindsTo=graphical-session.target",
        "Before=graphical-session.target",
        "PropagatesStopTo=graphical-session.target",
        "Wants=graphical-session-pre.target",
        "After=graphical-session-pre.target",
    ] {
        assert!(target.lines().any(|found| found == line), "{line}");
    }
}

/// Logging out is the compositor exiting: the target ends with it, and
/// everything else with the target. A service left behind restarts, for want of
/// a compositor, and its dependencies bring one up with nobody logged in.
#[test]
fn everything_ends_with_the_session() {
    for file in unit_files() {
        let unit = std::fs::read_to_string(&file).expect("unit file");
        assert!(
            file.extension().is_some_and(|ext| ext == "target")
                // What ends it.
                || file.ends_with("icedtea-session-end.service")
                || unit
                    .lines()
                    .any(|line| line == "PartOf=icedtea-session.target"),
            "{} outlives the session",
            file.display()
        );
    }
    let compositor = std::fs::read_to_string(units_dir().join("icedtea-compositor.service"))
        .expect("compositor unit");
    let has = |unit: &str, line: &str| unit.lines().any(|l| l == line);
    // A logout: the compositor exits by itself, and $MAINPID is gone.
    assert!(has(
        &compositor,
        "ExecStop=-/bin/sh -c '[ -n \"$$MAINPID\" ] || \
         exec systemctl --user --no-block stop icedtea-session.target'"
    ));
    // Giving up, but not the pause before a restart.
    assert!(has(&compositor, "OnFailure=icedtea-session-end.service"));
    assert!(has(&compositor, "RestartMode=direct"));
    let end =
        std::fs::read_to_string(units_dir().join("icedtea-session-end.service")).expect("end unit");
    // An app that had to be killed is no reason to end the next login.
    assert!(has(
        &end,
        "ExecStart=/bin/sh -c '[ \"$$MONITOR_SERVICE_RESULT\" = timeout ] || \
         exec systemctl --user --no-block stop icedtea-session.target'"
    ));
    // It gives up on slow crashes too: a core to dump, an app to kill.
    assert!(has(&compositor, "StartLimitBurst=5"));
    assert!(has(&compositor, "StartLimitIntervalSec=180"));
    // The name published for the clients is still there at a restart.
    assert!(has(
        &compositor,
        "UnsetEnvironment=WAYLAND_DISPLAY WAYLAND_SOCKET DISPLAY"
    ));
    // Neither end nor restart waits 90 s for an app that ignores SIGTERM.
    assert!(has(&compositor, "TimeoutStopSec=10"));
    // Nor 10 s for every open terminal: an interactive shell ignores it.
    assert!(has(&compositor, "SendSIGHUP=yes"));
}

/// The compositor takes the seat, which an X server would have, and its unit
/// drops `DISPLAY`.
#[test]
fn no_x11_display_manager_offers_the_session() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../vagrant/provision-system.sh");
    let script = std::fs::read_to_string(script).expect("provisioning script");
    let uses: Vec<&str> = script
        .lines()
        .filter(|line| !line.starts_with('#') && line.contains("xsessions"))
        .collect();
    assert_eq!(uses, ["rm -f /usr/share/xsessions/icedtea.desktop"]);
}

/// wlroots aborts when the seat is gone, which happened at each shutdown: seatd ended while the
/// session was still there.
#[test]
fn the_seat_outlives_the_session() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../vagrant/provision-system.sh");
    let script = std::fs::read_to_string(script).expect("provisioning script");
    let (_, dropin) = script
        .split_once("cat > /etc/systemd/system/user@.service.d/10-seatd.conf <<'EOF'\n")
        .expect("a drop-in for the user manager");
    assert!(dropin.starts_with("[Unit]\nAfter=seatd.service\nEOF\n"));
}

/// Its forks come first, so that whoever asks finds it soon, and its end last. Nobody waits until
/// it is ready: one that hangs would keep the screen black.
#[test]
fn the_registry_is_started_first_and_nothing_waits_until_it_is_ready() {
    let unit = std::fs::read_to_string(units_dir().join("icedtea-registryd.service"))
        .expect("registryd unit");
    assert!(unit.lines().any(|line| line == "Type=simple"));
    let before = unit
        .lines()
        .find_map(|line| line.strip_prefix("Before="))
        .expect("an ordering");
    for file in unit_files() {
        let name = file.file_name().expect("a name").to_string_lossy();
        let is_client = name.ends_with(".service")
            && !matches!(
                &*name,
                "icedtea-registryd.service"
                    | "icedtea-wayland-env.service"
                    | "icedtea-session-end.service"
                    | "icedtea-user-dirs.service"
                    // It has no settings.
                    | "icedtea-system.service"
            );
        assert!(
            !is_client || before.split_whitespace().any(|unit| unit == name),
            "{name} may start before the registry daemon"
        );
    }
}

/// A sandbox is inherited by whatever is started in it: the locker could not check a
/// password, nor an app from the menu use `sudo` or the network. The registry daemon and
/// the system daemon start nothing; the first has to write where the user has their settings.
#[test]
fn only_what_starts_nothing_is_restricted() {
    let restricts = |file: &str| {
        let unit = std::fs::read_to_string(units_dir().join(file)).expect("unit file");
        let lines = unit.lines().filter(|line| {
            ["NoNew", "Protect", "Private", "Restrict", "SystemCall"]
                .iter()
                .any(|what| line.starts_with(what))
        });
        lines.map(str::to_string).collect::<Vec<_>>()
    };
    for file in ["icedtea-session.service", "icedtea-compositor.service"] {
        assert!(restricts(file).is_empty(), "{file}");
    }
    for file in ["icedtea-registryd.service", "icedtea-system.service"] {
        assert_eq!(
            restricts(file),
            ["NoNewPrivileges=yes", "RestrictAddressFamilies=AF_UNIX"],
            "{file}"
        );
    }
}

/// The login goes on whatever becomes of the user's folders: the unit counts as started once the
/// script runs, and it has an end.
#[test]
fn nothing_waits_for_the_folders_of_the_user() {
    let read = |file: &str| std::fs::read_to_string(units_dir().join(file)).expect("unit file");
    let unit = read("icedtea-user-dirs.service");
    for line in [
        "Type=exec",
        "RuntimeMaxSec=30",
        "TimeoutStopSec=5",
        "Before=icedtea-shell.service",
        // The package's own would run the tool without a look at the folders.
        "Conflicts=xdg-user-dirs.service xdg-user-dirs-update.service",
        "ExecStart=/usr/bin/env icedtea-user-dirs",
    ] {
        assert!(unit.lines().any(|other| other == line), "{line}");
    }
    let needs = |line: &str| line.starts_with("Requires=") || line.starts_with("BindsTo=");
    for file in unit_files() {
        let unit = std::fs::read_to_string(&file).expect("unit file");
        let mut lines = unit.lines().filter(|line| needs(line));
        assert!(!lines.any(|line| line.contains("user-dirs")), "{file:?}");
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../vagrant/provision-system.sh");
    let script = std::fs::read_to_string(script).expect("provisioning script");
    assert!(script.contains(" xdg-user-dirs ") && script.contains("bin/icedtea-user-dirs"));
}

#[test]
fn the_session_daemon_waits_for_the_compositor_bus_name() {
    let unit =
        std::fs::read_to_string(units_dir().join("icedtea-session.service")).expect("session unit");
    // The daemon's readiness gate must name the compositor's real bus name —
    // the contract constant the compositor `request_name`s. A stale
    // `org.icedtea.WM` here leaves the unit waiting forever, so the session
    // target never becomes active even though the desktop is up.
    let expected = format!(
        "ExecStartPre=/usr/bin/env icedtea-wait name {}",
        icedtea_contract::COMPOSITOR_BUS_NAME
    );
    assert!(
        unit.contains(&expected),
        "icedtea-session.service must wait for the compositor bus name ({expected})"
    );
}

/// However they end, and however often, they are back: the bus may be away for a while, and
/// nothing else locks the screen. That takes no longer the tenth time. One that is broken is not
/// started all the time. The session does not go on without a compositor, so that is given up on.
#[test]
fn only_the_compositor_is_given_up_on() {
    for name in [
        "clipboard",
        "notifications",
        "registryd",
        "session",
        "shell",
        "system",
    ] {
        let unit = std::fs::read_to_string(units_dir().join(format!("icedtea-{name}.service")))
            .expect("unit file");
        let restart = match name {
            "session" => "Restart=always",
            _ => "Restart=on-failure",
        };
        for line in [restart, "StartLimitIntervalSec=0", "RestartSec=2"] {
            assert!(unit.lines().any(|found| found == line), "{name}: {line}");
        }
        // systemd does not start to count anew after one that ran well for days.
        assert!(!unit.lines().any(|line| line.starts_with("RestartSteps=")));
    }
    let compositor = std::fs::read_to_string(units_dir().join("icedtea-compositor.service"))
        .expect("compositor unit");
    assert!(compositor.lines().any(|line| line == "StartLimitBurst=5"));
}

/// Without its login session the desktop cannot be locked. The daemon finds that out, and its
/// unit ends the session instead of starting it again.
#[test]
fn the_desktop_ends_with_its_login_session() {
    let gone = icedtea_session::logind::LOGIN_GONE;
    let unit = std::fs::read_to_string(units_dir().join("icedtea-session.service")).expect("unit");
    let has = |wanted: &str| unit.lines().any(|line| line == wanted);
    assert!(has(&format!("RestartPreventExitStatus={gone}")));
    let stop = "systemctl --user --no-block stop icedtea-session.target";
    assert!(has(&format!(
        "ExecStopPost=-/bin/sh -c '[ \"$$EXIT_STATUS\" != {gone} ] || exec {stop}'"
    )));
}

#[test]
fn the_wayland_env_publisher_refreshes_on_compositor_restart() {
    let unit = std::fs::read_to_string(units_dir().join("icedtea-wayland-env.service"))
        .expect("wayland-env unit");
    // A compositor restart must propagate to the publisher (PartOf=), which
    // re-waits for the socket and re-publishes; its ExecStop clears the old
    // value first so a stale WAYLAND_DISPLAY cannot survive.
    assert!(
        unit.contains("PartOf=icedtea-compositor.service"),
        "a compositor restart must propagate to the publisher"
    );
    assert!(
        unit.contains("ExecStop=") && unit.contains("unset-environment WAYLAND_DISPLAY DISPLAY"),
        "the publisher must clear the stale displays on stop"
    );
    assert!(unit.contains("ExecStop=-/usr/bin/env icedtea-wait cursor-path-end"));
    // systemd does not tell PartOf= units of a direct restart, which is how the
    // compositor recovers from a crash.
    let compositor = std::fs::read_to_string(units_dir().join("icedtea-compositor.service"))
        .expect("compositor unit");
    assert!(
        compositor
            .lines()
            .any(|line| line.starts_with("ExecStartPost=-")
                && line.ends_with("--no-block try-restart icedtea-wayland-env.service")),
        "a compositor that crashed must have its new socket published"
    );
}

/// Where the compositor records that the session is locked: kept while it is
/// restarted, gone with the session, and nobody else's to change.
#[test]
fn the_lock_record_outlives_a_compositor_and_not_a_session() {
    let unit = std::fs::read_to_string(units_dir().join("icedtea-compositor.service"))
        .expect("read the compositor's unit");
    for line in [
        "RuntimeDirectory=icedtea-compositor",
        "RuntimeDirectoryMode=0700",
        "RuntimeDirectoryPreserve=restart",
    ] {
        assert!(unit.lines().any(|l| l == line), "{line}");
    }
}
