//! The daemon's proxies, for a thread that waits for the answer.

use icedtea_bus::{Connection, block_on};
use icedtea_contract::system::{
    AudioState, BluetoothState, BrightnessState, NetworkState, PowerState, Unplugged, WifiSecurity,
};
use icedtea_system::client::{audio, bluetooth, brightness, network, power};

macro_rules! waiting {
    ($($name:ident($proxy:ty) {
        $($method:ident($($arg:ident: $of:ty),*) -> $answer:ty;)*
    })*) => {$(
        pub struct $name($proxy);

        impl $name {
            pub fn new(client: &Connection) -> zbus::Result<Self> {
                block_on(<$proxy>::new(client.inner())).map(Self)
            }

            $(pub fn $method(&self, $($arg: $of),*) -> zbus::Result<$answer> {
                block_on(self.0.$method($($arg),*))
            })*
        }
    )*};
}

waiting! {
    Audio(audio::AudioProxy<'static>) {
        get_state() -> AudioState;
        set_output_volume(name: &str, percent: u32) -> ();
        set_output_mute(name: &str, mute: bool) -> ();
        set_default_output(name: &str) -> ();
        set_input_volume(name: &str, percent: u32) -> ();
        set_input_mute(name: &str, mute: bool) -> ();
        set_default_input(name: &str) -> ();
        set_stream_volume(index: u32, percent: u32) -> ();
        set_stream_mute(index: u32, mute: bool) -> ();
    }
    Network(network::NetworkProxy<'static>) {
        get_state() -> NetworkState;
        get_unplugged() -> Unplugged;
        scan() -> ();
        connect_wifi(ssid: &[u8], security: WifiSecurity, passphrase: &str) -> ();
        connect_hidden_wifi(ssid: &[u8], passphrase: &str) -> ();
        activate(uuid: &str) -> ();
        deactivate(uuid: &str) -> ();
        forget(uuid: &str) -> ();
        set_wifi_enabled(on: bool) -> ();
        set_networking_enabled(on: bool) -> ();
    }
    Bluetooth(bluetooth::BluetoothProxy<'static>) {
        get_state() -> BluetoothState;
        set_powered(on: bool) -> ();
        start_discovery() -> ();
        stop_discovery() -> ();
        pair(address: &str) -> ();
        answer_pairing(id: u64, yes: bool, code: &str) -> ();
        cancel_pairing() -> ();
        connect(address: &str) -> ();
        disconnect(address: &str) -> ();
        remove(address: &str) -> ();
    }
    Power(power::PowerProxy<'static>) {
        get_state() -> PowerState;
        set_profile(profile: &str) -> ();
    }
    Brightness(brightness::BrightnessProxy<'static>) {
        get_state() -> BrightnessState;
        set_brightness(percent: u32) -> ();
    }
}
