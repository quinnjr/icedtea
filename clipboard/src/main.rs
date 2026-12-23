//! `icedtea-clipboard` — a headless `wlr-data-control` clipboard manager.
//!
//! Owns the data-control Wayland connection and a bounded, deduping history,
//! and serves it over `org.icedtea.Clipboard` for the shell's popover. Threaded
//! like the compositor's D-Bus service: the Wayland event loop runs on the main
//! thread and the zbus service on its own, message-passing only.

use std::io::ErrorKind::{BrokenPipe, ConnectionReset};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use icedtea_clipboard::{history, manager, service};
use wayland_client::backend::WaylandError;
use wayland_client::{Connection, DispatchError};

/// Max unpinned history entries kept.
const HISTORY_MAX: usize = 50;

/// The exit status if the compositor is gone, as it is after a logout. The unit does not
/// take it for a failure.
const COMPOSITOR_GONE: u8 = 75;

fn main() -> ExitCode {
    let conn = match Connection::connect_to_env() {
        Ok(conn) => conn,
        // It may have crashed since `icedtea-wait` saw it. The unit starts us again.
        Err(err) => {
            eprintln!("icedtea-clipboard: there is no compositor: {err}");
            return ExitCode::FAILURE;
        }
    };

    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
    let (chg_tx, chg_rx) = crossbeam_channel::unbounded();
    let (wake_read, wake_write) = UnixStream::pair().expect("wake pipe");
    let snapshot = Arc::new(Mutex::new(Vec::new()));

    // The service keeps the D-Bus connection alive for the process lifetime.
    let dbus = match service::spawn(snapshot.clone(), cmd_tx, wake_write, chg_rx) {
        Ok(dbus) => dbus,
        Err(err) => {
            eprintln!("icedtea-clipboard: cannot serve org.icedtea.Clipboard: {err}");
            return ExitCode::FAILURE;
        }
    };

    // Nobody can ask us for anything any more once it is gone.
    std::thread::spawn(move || {
        dbus.closed();
        eprintln!("icedtea-clipboard: the bus connection ended");
        std::process::exit(1);
    });

    // Runs until the Wayland connection dies. The unit starts it again then, and
    // waits for the next compositor before it does.
    let ended = manager::run(
        conn,
        history::History::new(HISTORY_MAX),
        cmd_rx,
        chg_tx,
        wake_read,
        snapshot,
    );
    if let Err(err) = ended {
        eprintln!("icedtea-clipboard: the Wayland connection ended: {err}");
        return match err {
            DispatchError::Backend(WaylandError::Io(err))
                if matches!(err.kind(), BrokenPipe | ConnectionReset) =>
            {
                ExitCode::from(COMPOSITOR_GONE)
            }
            _ => ExitCode::FAILURE,
        };
    }
    ExitCode::SUCCESS
}
