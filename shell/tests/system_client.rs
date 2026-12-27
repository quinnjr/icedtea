//! What the bar is told of the devices, by a daemon that does not always answer.

#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use icedtea_contract::system::{AudioState, SYSTEM_BUS_NAME, SYSTEM_PATH};
use icedtea_shell::bus_link::Bus;
use icedtea_shell::system_client::follow;
use icedtea_shell::tray::SystemUpdate;

struct Audio(Arc<AtomicBool>);

#[zbus::interface(name = "org.icedtea.System.Audio")]
impl Audio {
    async fn get_state(&self) -> AudioState {
        if self.0.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        AudioState {
            available: true,
            ..AudioState::default()
        }
    }
}

/// What was known goes once a daemon that hangs is asked for it, and soon: the other states and
/// all signals wait for that.
// Mutation checks: read with the patience of a command; keep what was known.
#[test]
fn a_state_that_is_not_answered_is_forgotten() {
    let Some(bus) = private_bus::spawn() else {
        eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
        return;
    };
    let hangs = Arc::new(AtomicBool::new(false));
    let builder = zbus::connection::Builder::address(bus.address.as_str())
        .serve_at(SYSTEM_PATH, Audio(Arc::clone(&hangs)))
        .name(SYSTEM_BUS_NAME);
    let daemon = icedtea_bus::connect(builder).expect("a daemon");
    let (tell, told) = channel();
    let client = follow(Bus::At(bus.address.clone()), move |news| {
        tell.send(news).is_ok()
    });
    let audio = || {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if let SystemUpdate::Audio(state) = told.recv_timeout(left).expect("news") {
                return state.available;
            }
        }
    };
    assert!(audio(), "it is there");
    hangs.store(true, Ordering::SeqCst);
    assert!(daemon.release_name(SYSTEM_BUS_NAME).expect("released"));
    daemon.request_name(SYSTEM_BUS_NAME).expect("it is back");
    assert!(!audio(), "it is not known");
    drop(client);
}
