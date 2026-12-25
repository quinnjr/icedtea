//! Bluetooth, with a mock of BlueZ.

#[path = "support/bluez.rs"]
mod bluez;
mod support;

use std::time::Duration;

use bluez::{ADAPTER, DEVICE, HCI, KEYBOARD, PHONE, bluez, call_agent};
use icedtea_contract::system::{
    BLUETOOTH_IFACE, BluetoothState, PairingKind, PairingRequest, SystemError,
};
use icedtea_system::client::bluetooth::BluetoothProxyBlocking;
use support::{error, signals, wait, world};
use zbus::zvariant::ObjectPath;

const KEYBOARD_ADDRESS: &str = "AA:00:00:00:00:01";
const PHONE_ADDRESS: &str = "AA:00:00:00:00:02";

fn state(
    bluetooth: &BluetoothProxyBlocking<'_>,
    when: impl Fn(&BluetoothState) -> bool,
) -> BluetoothState {
    wait("a state", || {
        Some(bluetooth.get_state().unwrap()).filter(|state| when(state))
    })
}

#[test]
fn what_there_is_and_a_search() {
    let Some(mut world) = world() else { return };
    let bluez = bluez(world.system());
    bluez.appear();
    let client = world.start();
    let bluetooth = BluetoothProxyBlocking::new(&client).unwrap();
    let now = state(&bluetooth, |s| s.available);
    assert!(now.has_adapter && now.powered && !now.discovering);
    assert_eq!(now.devices.len(), 1, "only what is paired: {now:?}");
    assert_eq!(now.devices[0].name, "Headset");
    assert!(now.devices[0].has_battery);
    assert_eq!(now.devices[0].battery, 55);

    bluetooth.start_discovery().unwrap();
    let now = state(&bluetooth, |s| s.discovering);
    let names: Vec<&str> = now.devices.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(
        names,
        ["Headset", "Keyboard", "Phone"],
        "and none without a name"
    );
    // Another client's search, which ends when the client does.
    let other = world.client();
    let others = BluetoothProxyBlocking::new(&other).unwrap();
    others.start_discovery().unwrap();
    bluetooth.stop_discovery().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(bluetooth.get_state().unwrap().discovering);
    assert_eq!(bluez.called("StopDiscovery").len(), 0);
    drop(others);
    other.close().unwrap();
    state(&bluetooth, |s| !s.discovering && s.devices.len() == 1);
    bluez.wait_for("StopDiscovery");
    assert_eq!(bluez.called("StartDiscovery").len(), 1);

    bluetooth.connect("AA:00:00:00:00:03").unwrap();
    assert_eq!(error(bluetooth.connect("nobody")), SystemError::NotFound);
    bluetooth.remove("AA:00:00:00:00:03").unwrap();
    state(&bluetooth, |s| s.devices.is_empty());
    bluetooth.set_powered(false).unwrap();
    state(&bluetooth, |s| !s.powered);
    bluez.remove(HCI);
    let now = state(&bluetooth, |s| !s.has_adapter);
    assert!(now.available);
    assert_eq!(error(bluetooth.set_powered(true)), SystemError::NotFound);
}

/// Mutation check: keep the clients that search when BlueZ goes.
#[test]
fn a_search_ends_with_bluez() {
    let Some(mut world) = world() else { return };
    let bluez = bluez(world.system());
    bluez.appear();
    let client = world.start();
    let bluetooth = BluetoothProxyBlocking::new(&client).unwrap();
    state(&bluetooth, |s| s.available);
    bluetooth.start_discovery().unwrap();
    state(&bluetooth, |s| s.discovering);
    bluez.vanish();
    state(&bluetooth, |s| !s.available);
    bluez.appear();
    assert!(!state(&bluetooth, |s| s.available).discovering);
    // And so there can be another.
    bluetooth.start_discovery().unwrap();
    state(&bluetooth, |s| s.discovering);
    assert_eq!(bluez.called("StartDiscovery").len(), 2);
}

/// Mutation check: go by what the adapter is a moment later alone.
#[test]
fn a_search_ends_with_the_power() {
    let Some(mut world) = world() else { return };
    let bluez = bluez(world.system());
    bluez.appear();
    let client = world.start();
    let bluetooth = BluetoothProxyBlocking::new(&client).unwrap();
    state(&bluetooth, |s| s.available);
    bluetooth.start_discovery().unwrap();
    state(&bluetooth, |s| s.discovering);
    // Off and on, too fast to be seen: BlueZ doesn't search any more.
    bluez.set(HCI, ADAPTER, &[("Powered", false.into())]);
    bluez.set(HCI, ADAPTER, &[("Powered", true.into())]);
    let now = state(&bluetooth, |s| !s.discovering);
    assert!(now.powered);
    bluetooth.start_discovery().unwrap();
    assert!(bluez.at_work.lock().unwrap().contains(HCI));
    state(&bluetooth, |s| s.discovering);

    // The same if the adapter is pulled out and put back, as fast.
    bluez.at_work.lock().unwrap().clear();
    bluez.remove(HCI);
    bluez.add(HCI, ADAPTER, &[("Powered", true.into())]);
    assert!(state(&bluetooth, |s| !s.discovering).has_adapter);
    bluetooth.start_discovery().unwrap();
    assert!(bluez.at_work.lock().unwrap().contains(HCI));
    bluetooth.stop_discovery().unwrap();

    bluetooth.set_powered(false).unwrap();
    state(&bluetooth, |s| !s.powered);
    assert!(bluetooth.start_discovery().is_err(), "it can't");
    assert!(!bluetooth.get_state().unwrap().discovering);
}

/// Mutation check: start without a wait for the end of the last one.
#[test]
fn a_search_that_begins_as_the_last_one_ends_is_one() {
    let Some(mut world) = world() else { return };
    let bluez = bluez(world.system());
    bluez.appear();
    let client = world.start();
    let bluetooth = BluetoothProxyBlocking::new(&client).unwrap();
    state(&bluetooth, |s| s.available);
    bluetooth.start_discovery().unwrap();
    let call = zbus::message::Message::method_call("/org/icedtea/System", "StopDiscovery")
        .unwrap()
        .destination("org.icedtea.System")
        .unwrap()
        .interface(BLUETOOTH_IFACE)
        .unwrap()
        .build(&())
        .unwrap();
    client.send(&call).unwrap();
    bluez.wait_for("StopDiscovery");
    bluetooth.start_discovery().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(bluetooth.get_state().unwrap().discovering);
    assert!(
        bluez.at_work.lock().unwrap().contains(HCI),
        "it does search"
    );
    assert_eq!(bluez.called("StopDiscovery").len(), 1);
    assert_eq!(bluez.called("StartDiscovery").len(), 2);
}

/// The other adapter.
const HCI1: &str = "/org/bluez/hci1";

/// Mutation check: turn off the one that is used alone; end the search on that one.
#[test]
fn there_may_be_two_adapters() {
    let Some(mut world) = world() else { return };
    let bluez = bluez(world.system());
    bluez.put(HCI, ADAPTER, &[("Powered", false.into())]);
    bluez.put(HCI1, ADAPTER, &[("Powered", true.into())]);
    bluez.appear();
    let client = world.start();
    let bluetooth = BluetoothProxyBlocking::new(&client).unwrap();
    state(&bluetooth, |s| s.powered);
    bluetooth.start_discovery().unwrap();
    // From now on, it would be the first.
    bluez.set(HCI, ADAPTER, &[("Powered", true.into())]);
    std::thread::sleep(Duration::from_millis(300));
    assert!(bluetooth.get_state().unwrap().discovering);
    bluetooth.stop_discovery().unwrap();
    let stop = bluez.wait_for("StopDiscovery");
    assert_eq!(stop.header().path().unwrap().as_str(), HCI1);
    assert!(bluez.at_work.lock().unwrap().is_empty());

    bluetooth.set_powered(false).unwrap();
    state(&bluetooth, |s| !s.powered);
    assert!(!bluez.is(HCI, ADAPTER, "Powered") && !bluez.is(HCI1, ADAPTER, "Powered"));
}

/// Mutation check: answer yes by oneself; leave out the look at the device, at
/// the client, or at the number of the question; leave the agent registered.
#[test]
fn a_device_is_paired_by_the_user_and_nobody_else() {
    let Some(mut world) = world() else { return };
    let bluez = bluez(world.system());
    bluez.appear();
    let client = world.start();
    let bluetooth = BluetoothProxyBlocking::new(&client).unwrap();
    state(&bluetooth, |s| s.available);
    let asked = signals::<PairingRequest>(&client, BLUETOOTH_IFACE, "PairingRequest");
    let stranger = world.client();
    let overheard = signals::<PairingRequest>(&stranger, BLUETOOTH_IFACE, "PairingRequest");
    let strangers = BluetoothProxyBlocking::new(&stranger).unwrap();

    // Before anybody pairs, nobody is let in.
    let keyboard = ObjectPath::try_from(KEYBOARD).unwrap();
    let phone = ObjectPath::try_from(PHONE).unwrap();
    let daemon = bluez.wait_for("GetManagedObjects");
    let daemon = daemon.header().sender().unwrap().to_string();
    let ask = |member, body: &(ObjectPath<'_>, u32)| call_agent(&bluez, &daemon, member, body);
    assert!(ask("RequestConfirmation", &(phone.clone(), 1)).is_err());

    std::thread::scope(|scope| {
        let pairing = scope.spawn(|| bluetooth.pair(KEYBOARD_ADDRESS));
        let question = asked.recv_timeout(support::LONG).unwrap();
        assert_eq!(question.kind, PairingKind::Compare);
        assert_eq!(question.code, "001234");
        assert_eq!(question.address, KEYBOARD_ADDRESS);
        assert_eq!(question.name, "Keyboard");
        // Another device takes the chance; and another client answers.
        assert!(ask("RequestConfirmation", &(phone.clone(), 1)).is_err());
        let agent = |member| {
            let body = (phone.clone(), "uuid");
            call_agent(&bluez, &daemon, member, &body)
        };
        assert!(agent("AuthorizeService").is_err());
        // One that began to pair by itself, and has no code to show.
        let by_itself = call_agent(&bluez, &daemon, "RequestAuthorization", &(phone.clone(),));
        assert!(by_itself.is_err());
        // Nor is anybody but BlueZ let in, for the right device.
        let intruder = support::connect(world.system());
        let intruded = intruder.call_method(
            Some(daemon.as_str()),
            "/org/icedtea/System/PairingAgent",
            Some("org.bluez.Agent1"),
            "RequestConfirmation",
            &(keyboard.clone(), 1_u32),
        );
        assert!(intruded.is_err());
        assert_eq!(error(bluetooth.pair(PHONE_ADDRESS)), SystemError::Busy);
        let id = question.id;
        assert_eq!(
            error(strangers.answer_pairing(id, true, "")),
            SystemError::NotFound
        );
        assert_eq!(
            error(bluetooth.answer_pairing(id + 1, true, "")),
            SystemError::NotFound
        );
        strangers.cancel_pairing().unwrap();
        assert!(!pairing.is_finished());
        bluetooth.answer_pairing(id, true, "").unwrap();
        pairing.join().unwrap().unwrap();
    });
    state(&bluetooth, |s| {
        s.devices.iter().any(|d| d.name == "Keyboard" && d.paired)
    });
    bluez.wait_for("UnregisterAgent");
    assert_eq!(bluez.called("RegisterAgent").len(), 1);
    assert_eq!(bluez.called("RequestDefaultAgent").len(), 0);
    assert!(
        ask("RequestConfirmation", &(keyboard, 1)).is_err(),
        "it is over"
    );
    assert_eq!(overheard.try_iter().count(), 0, "a stranger heard the code");
    assert!(!world.log().contains("001234"));
}

#[test]
fn a_no_a_wrong_code_and_a_client_that_leaves_are_all_a_no() {
    let Some(mut world) = world() else { return };
    let bluez = bluez(world.system());
    bluez.appear();
    let client = world.start();
    let bluetooth = BluetoothProxyBlocking::new(&client).unwrap();
    state(&bluetooth, |s| s.available);
    let asked = signals::<PairingRequest>(&client, BLUETOOTH_IFACE, "PairingRequest");
    let next = || asked.recv_timeout(support::LONG).unwrap();

    std::thread::scope(|scope| {
        let pairing = scope.spawn(|| bluetooth.pair(KEYBOARD_ADDRESS));
        bluetooth.answer_pairing(next().id, false, "").unwrap();
        assert_eq!(error(pairing.join().unwrap()), SystemError::Refused);
    });
    // The phone asks for a PIN.
    std::thread::scope(|scope| {
        let pairing = scope.spawn(|| bluetooth.pair(PHONE_ADDRESS));
        let question = next();
        assert_eq!(question.kind, PairingKind::EnterPin);
        let answer = bluetooth.answer_pairing(question.id, true, "");
        assert_eq!(error(answer), SystemError::BadPassphrase);
        assert_eq!(error(pairing.join().unwrap()), SystemError::Refused);
    });
    std::thread::scope(|scope| {
        let pairing = scope.spawn(|| bluetooth.pair(PHONE_ADDRESS));
        bluetooth.answer_pairing(next().id, true, "4711").unwrap();
        pairing.join().unwrap().unwrap();
    });
    assert!(!world.log().contains("4711"));
    bluez.set(PHONE, DEVICE, &[("Paired", false.into())]);

    std::thread::scope(|scope| {
        let pairing = scope.spawn(|| bluetooth.pair(KEYBOARD_ADDRESS));
        next();
        bluetooth.cancel_pairing().unwrap();
        assert_eq!(error(pairing.join().unwrap()), SystemError::Refused);
    });
    let cancelled = bluez.called("CancelPairing").len();
    assert!(cancelled >= 1);

    // The one that asked for it is gone, as a settings window that crashed.
    let other = world.client();
    let heard = signals::<PairingRequest>(&other, BLUETOOTH_IFACE, "PairingRequest");
    let call = zbus::message::Message::method_call("/org/icedtea/System", "Pair")
        .unwrap()
        .destination("org.icedtea.System")
        .unwrap()
        .interface(BLUETOOTH_IFACE)
        .unwrap()
        .build(&(KEYBOARD_ADDRESS,))
        .unwrap();
    let agents = bluez.called("UnregisterAgent").len();
    other.send(&call).unwrap();
    heard.recv_timeout(support::LONG).unwrap();
    other.close().unwrap();
    wait("the end of the agent", || {
        (bluez.called("UnregisterAgent").len() > agents).then_some(())
    });
    assert!(bluez.called("CancelPairing").len() > cancelled);
}
