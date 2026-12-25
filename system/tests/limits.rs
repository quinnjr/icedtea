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
use icedtea_system::daemon::Options;
use support::{error, signals, wait, world};

/// Mutation check: no limit for either; or a yes without an answer.
#[test]
fn a_search_and_a_question_end_by_themselves() {
    let Some(world) = world() else { return };
    let bluez = bluez(world.system());
    bluez.appear();
    let limit = Duration::from_secs(3);
    let options = Options {
        times: Times {
            answer: limit,
            discovery: limit,
        },
        ..Options::default()
    };
    let client = support::run_here(&world, options);
    let bluetooth = BluetoothProxyBlocking::new(&client).unwrap();
    wait("BlueZ", || {
        bluetooth.get_state().unwrap().available.then_some(())
    });

    let began = Instant::now();
    bluetooth.start_discovery().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    // Which begins anew.
    bluetooth.start_discovery().unwrap();
    // Past the end of the first.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(bluez.called("StopDiscovery").len(), 0);
    bluez.wait_for("StopDiscovery");
    assert!(began.elapsed() >= limit + Duration::from_secs(2));
    assert!(!bluetooth.get_state().unwrap().discovering);

    let asked = signals::<PairingRequest>(&client, BLUETOOTH_IFACE, "PairingRequest");
    let began = Instant::now();
    assert_eq!(
        error(bluetooth.pair("AA:00:00:00:00:01")),
        SystemError::Refused
    );
    assert!(began.elapsed() >= limit);
    let question = asked.try_recv().unwrap();
    let late = bluetooth.answer_pairing(question.id, true, "");
    assert_eq!(error(late), SystemError::NotFound);
    let _ = (KEYBOARD, DEVICE);
}
