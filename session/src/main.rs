//! `icedtea-session` — the logind session/seat daemon and its CLI.
//!
//! With no argument it boots the daemon: it reads config, resolves this login
//! session, opens the session bus, and registers `org.icedtea.Session`, arms
//! the logind signal/inhibitor flow, and (when `lock_idle_timeout_ms` is set)
//! starts the `ext_idle_notifier_v1` idle→lock client. With a subcommand
//! (`lock`, `suspend`, `hibernate`, `poweroff`, `reboot`, `logout`) it is a
//! thin CLI that calls the matching `org.icedtea.Session` method over the
//! session bus and exits — non-zero when no daemon is there, never a panic.

use std::process::ExitCode;
use std::sync::Arc;

use icedtea_session::flow::LockFlow;
use icedtea_session::idle;
use icedtea_session::logind::{self, Logind, ZbusLogind};
use icedtea_session::service::{
    self, SESSION_BUS_NAME, SESSION_IFACE, SESSION_PATH, SharedLogind, SharedWm,
};
use icedtea_session::wm_client::ZbusWmClient;

fn main() -> ExitCode {
    // Install the subscriber before anything else, including the CLI path:
    // every safety `warn!`/`error!` (releasing sleep unlocked, startup
    // failures) and the CLI's only error output goes through `tracing`, and
    // without this they are silently dropped. Same posture as `shell`'s
    // `main`.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        None => run_daemon(),
        Some(subcommand) => match parse_subcommand(subcommand) {
            Some(member) => call_session(member),
            None => {
                eprintln!("icedtea-session: unknown subcommand `{subcommand}`");
                ExitCode::FAILURE
            }
        },
    }
}

/// Map a CLI subcommand to its `org.icedtea.Session` wire member. `None` for
/// anything the daemon's surface does not name.
fn parse_subcommand(subcommand: &str) -> Option<&'static str> {
    Some(match subcommand {
        "lock" => "Lock",
        "suspend" => "Suspend",
        "hibernate" => "Hibernate",
        "poweroff" => "PowerOff",
        "reboot" => "Reboot",
        "logout" => "LogOut",
        _ => return None,
    })
}

/// The CLI: one method call, then exit. Every failure — no bus, no daemon, a
/// rejected call — is a non-zero exit and a log line, never a panic. The
/// method's reply (if any) is ignored; the side effect is the point.
fn call_session(member: &str) -> ExitCode {
    let conn = match zbus::blocking::Connection::session() {
        Ok(conn) => conn,
        Err(err) => {
            tracing::error!(%err, "session bus unavailable; cannot reach org.icedtea.Session");
            return ExitCode::FAILURE;
        }
    };
    call_outcome(
        conn.call_method(
            Some(SESSION_BUS_NAME),
            SESSION_PATH,
            Some(SESSION_IFACE),
            member,
            &(),
        )
        .map(|_| ()),
    )
}

/// Map a session method's result to an exit code: a successful call exits `0`,
/// and any error — including the `org.icedtea.Session` service replying with a
/// D-Bus error such as `Failed` (a logind operation that did not go through) —
/// exits non-zero.
fn call_outcome(result: zbus::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(%err, "org.icedtea.Session call failed");
            ExitCode::FAILURE
        }
    }
}

/// Boot the daemon: resolve this login session, open the buses, register
/// `org.icedtea.Session`, arm the idle-lock client and the compositor
/// lock-change cross-check, then join the supervised logind signal thread.
/// That thread runs for the daemon's lifetime and only returns if it panicked,
/// so this returns `FAILURE` and lets systemd's `Restart=on-failure` recover the
/// service rather than keep running with a dead lock funnel.
fn run_daemon() -> ExitCode {
    let config = match icedtea_registry_schema::connect() {
        Ok(registry) => icedtea_registry_schema::Config::load_or_default(&registry),
        Err(err) => {
            tracing::warn!(%err, "registry unavailable; using the default power policy");
            icedtea_registry_schema::default_config()
        }
    };
    let locker = config.power.locker_command.as_deref().unwrap_or("(none)");
    tracing::info!(locker, "icedtea-session starting");

    let xdg_session_id = std::env::var("XDG_SESSION_ID").ok();
    let logind = match ZbusLogind::connect(xdg_session_id.as_deref(), std::process::id()) {
        Ok(logind) => logind,
        Err(err) => {
            tracing::error!(%err, "could not resolve this logind session; exiting");
            return ExitCode::FAILURE;
        }
    };
    let session_path = logind.session_path();

    let wm = match ZbusWmClient::new() {
        Ok(wm) => wm,
        Err(err) => {
            tracing::error!(%err, "session bus unavailable; exiting");
            return ExitCode::FAILURE;
        }
    };

    let logind: SharedLogind = Arc::new(logind);
    let wm: SharedWm = Arc::new(wm);

    // Arm the power-key block inhibitor and the sleep delay inhibitor, then
    // drive them (and the locker funnel) from logind's signals on their own
    // thread.
    let flow = Arc::new(LockFlow::new(
        Arc::clone(&logind),
        Arc::clone(&wm),
        &config.power,
    ));
    let events: logind::SharedLogindEvents = flow.clone();
    let signal = match logind::spawn_signal_loop(session_path, events) {
        Ok(handle) => handle,
        Err(err) => {
            tracing::error!(%err, "could not spawn the logind signal thread; exiting");
            return ExitCode::FAILURE;
        }
    };

    // Idle→lock rides the same `LockFlow` funnel as lock-before-sleep, so an
    // idle timeout and an imminent suspend cannot spawn two lockers. `None`
    // leaves idle-lock disabled and starts no client (spec Decision 7). The
    // idle thread is daemon-lifetime, so its handle is deliberately dropped
    // (detached) here.
    match idle::spawn(Arc::clone(&flow), config.power.lock_idle_timeout_ms) {
        // The "armed" line is emitted by `idle` itself once the client has
        // connected and validated the compositor's notifier/seat globals;
        // logging it here would claim readiness before that thread has run.
        Ok(Some(_idle)) => {}
        Ok(None) => {}
        Err(err) => tracing::warn!(
            %err,
            "could not start the idle-lock client; idle-lock is off this session"
        ),
    }

    // Cross-check logind's `Lock`/`Unlock` funnel against the compositor's own
    // authoritative lock state: a `SessionLockChanged(false)` that is not one
    // of our own unlock echoes means the Wayland session unlocked externally,
    // so a still-running locker must be killed. The logind funnel remains the
    // primary driver; this subscription is additional. The subscription thread
    // is daemon-lifetime, so its handle is deliberately dropped (detached).
    let lock_flow = Arc::clone(&flow);
    match wm.subscribe_lock_changed(Box::new(move |locked| {
        lock_flow.on_session_lock_changed(locked);
    })) {
        Ok(_subscription) => tracing::debug!("compositor SessionLockChanged subscription armed"),
        Err(err) => tracing::warn!(
            %err,
            "could not subscribe to the compositor's SessionLockChanged; the external-unlock \
             cross-check is off this session"
        ),
    }

    // A locked session needs a locker, whoever locked it and whichever process
    // was restarted since, this one included.
    if let Err(err) = flow.keep_locked() {
        tracing::error!(%err, "could not start the thread that keeps a locker running; exiting");
        return ExitCode::FAILURE;
    }

    let _service = match service::spawn(logind, wm) {
        Ok(conn) => conn,
        Err(err) => {
            tracing::error!(
                %err,
                "could not register org.icedtea.Session (another daemon running?); exiting"
            );
            return ExitCode::FAILURE;
        }
    };

    tracing::info!("org.icedtea.Session registered; watching logind sleep/lock signals");
    // The signal loop supervises itself and exits the process when it can no
    // longer stay subscribed, so `join` only returns if that thread panicked.
    // Either way the daemon must not keep running with a dead logind loop (the
    // lock funnel would never fire); a non-zero exit hands recovery to systemd
    // `Restart=on-failure`.
    match signal.join() {
        Ok(()) => {
            tracing::error!("logind signal loop ended; exiting so the service manager restarts it");
            ExitCode::FAILURE
        }
        Err(_) => {
            tracing::error!(
                "logind signal thread panicked; exiting so the service manager restarts it"
            );
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use super::{call_outcome, parse_subcommand};

    #[test]
    fn subcommands_map_to_their_session_wire_members() {
        assert_eq!(parse_subcommand("lock"), Some("Lock"));
        assert_eq!(parse_subcommand("suspend"), Some("Suspend"));
        assert_eq!(parse_subcommand("hibernate"), Some("Hibernate"));
        assert_eq!(parse_subcommand("poweroff"), Some("PowerOff"));
        assert_eq!(parse_subcommand("reboot"), Some("Reboot"));
        assert_eq!(parse_subcommand("logout"), Some("LogOut"));
    }

    #[test]
    fn an_unknown_subcommand_has_no_wire_member() {
        assert_eq!(parse_subcommand("frobnicate"), None);
        assert_eq!(parse_subcommand(""), None);
    }

    /// A success reply exits `0`; any error reply — e.g. the service's
    /// `fdo::Error::Failed` after logind rejected a power action — exits
    /// non-zero instead of silently reporting success.
    #[test]
    fn a_failed_method_call_exits_non_zero() {
        assert_eq!(call_outcome(Ok(())), ExitCode::SUCCESS);
        assert_eq!(
            call_outcome(Err(zbus::Error::Failure("suspend failed".to_string()))),
            ExitCode::FAILURE
        );
    }
}
