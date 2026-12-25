//! Commands of another user. A bus of our own can't have one, so here the daemon
//! takes itself for another user's. One test, as it runs in this process.

mod support;

use icedtea_contract::system::{SystemError, WifiSecurity};
use icedtea_system::client::{
    audio::AudioProxyBlocking, bluetooth::BluetoothProxyBlocking,
    brightness::BrightnessProxyBlocking, network::NetworkProxyBlocking, power::PowerProxyBlocking,
};
use icedtea_system::daemon::Options;
use support::{error, world};

/// Mutation check: don't ask who it is.
#[test]
fn another_user_can_look_and_do_nothing() {
    let Some(world) = world() else { return };
    let mut options = Options::default();
    options.owner += 1;
    let client = support::run_here(&world, options);
    let audio = AudioProxyBlocking::new(&client).unwrap();
    let network = NetworkProxyBlocking::new(&client).unwrap();
    let bluetooth = BluetoothProxyBlocking::new(&client).unwrap();
    let power = PowerProxyBlocking::new(&client).unwrap();
    let brightness = BrightnessProxyBlocking::new(&client).unwrap();
    let answers = [
        audio.set_output_volume("", 1),
        audio.set_output_mute("", true),
        audio.set_default_output("a"),
        audio.set_input_volume("", 1),
        audio.set_input_mute("", true),
        audio.set_default_input("a"),
        audio.set_stream_volume(1, 1),
        audio.set_stream_mute(1, true),
        network.scan(),
        network.connect_wifi(b"a", WifiSecurity::Open, ""),
        network.connect_hidden_wifi(b"a", ""),
        network.activate("a"),
        network.deactivate("a"),
        network.forget("a"),
        network.set_wifi_enabled(false),
        network.set_networking_enabled(false),
        bluetooth.set_powered(false),
        bluetooth.start_discovery(),
        bluetooth.stop_discovery(),
        bluetooth.pair("a"),
        bluetooth.answer_pairing(1, true, ""),
        bluetooth.cancel_pairing(),
        bluetooth.connect("a"),
        bluetooth.disconnect("a"),
        bluetooth.remove("a"),
        power.set_profile("a"),
        brightness.set_brightness(1),
    ];
    for (n, answer) in answers.into_iter().enumerate() {
        assert_eq!(error(answer), SystemError::Refused, "number {n}");
    }
    audio.get_state().unwrap();
    network.get_state().unwrap();
    bluetooth.get_state().unwrap();
    power.get_state().unwrap();
    brightness.get_state().unwrap();
}
