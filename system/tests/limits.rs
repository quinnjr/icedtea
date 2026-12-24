//! What ends by itself, with the limits made short. The daemon runs in this
//! process, so this file has one test, which sets the environment first.

#[path = "support/bluez.rs"]
mod bluez;
mod support;

use std::time::{Duration, Instant};

use bluez::{DEVICE, KEYBOARD, bluez};
use icedtea_contract::system::{BLUETOOTH_IFACE, PairingRequest, SystemError};
use icedtea_system::bluetooth::Times;
use icedtea_system::client::bluetooth::BluetoothProxyBlocking;
use support::{error, signals, wait, world};

/// Mutation check: no limit for either; or a yes without an answer.
#[test]
fn a_search_and_a_question_end_by_themselves() {
    let Some(world) = world() else { return };
    support::private_bus::point_session_bus_at(&world.session.address);
    // SAFETY (icedtea unsafe exception (c)): no other thread yet; see above.
    unsafe {
        std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", world.system());
        std::env::set_var("XDG_RUNTIME_DIR", world.runtime.path());
        std::env::remove_var("PULSE_SERVER");
        std::env::remove_var("PULSE_RUNTIME_PATH");
    }
    let bluez = bluez(world.system());
    bluez.appear();
    let times = Times {
        answer: Duration::from_millis(600),
        discovery: Duration::from_millis(600),
    };
    std::thread::spawn(move || async_io::block_on(Box::pin(icedtea_system::daemon::run(times))));
    let client = world.client();
    world.wait_for_name(&client);
    let bluetooth = BluetoothProxyBlocking::new(&client).unwrap();
    wait("BlueZ", || {
        bluetooth.get_state().unwrap().available.then_some(())
    });

    let began = Instant::now();
    bluetooth.start_discovery().unwrap();
    std::thread::sleep(Duration::from_millis(400));
    // Which begins anew.
    bluetooth.start_discovery().unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(bluez.called("StopDiscovery").len(), 0);
    bluez.wait_for("StopDiscovery");
    assert!(began.elapsed() >= Duration::from_millis(1000));
    assert!(!bluetooth.get_state().unwrap().discovering);

    let asked = signals::<PairingRequest>(&client, BLUETOOTH_IFACE, "PairingRequest");
    let began = Instant::now();
    assert_eq!(
        error(bluetooth.pair("AA:00:00:00:00:01")),
        SystemError::Refused
    );
    assert!(began.elapsed() >= Duration::from_millis(600));
    let question = asked.try_recv().unwrap();
    let late = bluetooth.answer_pairing(question.id, true, "");
    assert_eq!(error(late), SystemError::NotFound);
    let _ = (KEYBOARD, DEVICE);
}
