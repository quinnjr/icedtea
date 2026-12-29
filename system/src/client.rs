//! The daemon as its clients see it, for programs that have a connection of
//! their own. (The shell's `BusLink` keeps one up, and goes by the names in the
//! contract.) A thread that waits calls them with `icedtea_bus::block_on`.
//!
//! Subscribe to the change, then read `get_state`, then take each signal for what
//! is; when the owner of the name changes, start over. What came is to be held
//! to the contract's limits with `Bound::bound`.

pub use audio::AudioProxy;
pub use bluetooth::BluetoothProxy;
pub use brightness::BrightnessProxy;
pub use network::NetworkProxy;
pub use power::PowerProxy;

pub mod audio {
    use icedtea_contract::system::AudioState;
    use zbus::proxy;

    #[proxy(
        interface = "org.icedtea.System.Audio",
        default_service = "org.icedtea.System",
        default_path = "/org/icedtea/System"
    )]
    pub trait Audio {
        fn get_state(&self) -> zbus::Result<AudioState>;
        fn set_output_volume(&self, name: &str, percent: u32) -> zbus::Result<()>;
        fn set_output_mute(&self, name: &str, mute: bool) -> zbus::Result<()>;
        fn set_default_output(&self, name: &str) -> zbus::Result<()>;
        fn set_input_volume(&self, name: &str, percent: u32) -> zbus::Result<()>;
        fn set_input_mute(&self, name: &str, mute: bool) -> zbus::Result<()>;
        fn set_default_input(&self, name: &str) -> zbus::Result<()>;
        fn set_stream_volume(&self, index: u32, percent: u32) -> zbus::Result<()>;
        fn set_stream_mute(&self, index: u32, mute: bool) -> zbus::Result<()>;
        #[zbus(signal, name = "Changed")]
        fn audio_changed(&self, state: AudioState) -> zbus::Result<()>;
    }
}

pub mod network {
    use icedtea_contract::system::{NetworkState, Unplugged, WifiSecurity};
    use zbus::proxy;

    #[proxy(
        interface = "org.icedtea.System.Network",
        default_service = "org.icedtea.System",
        default_path = "/org/icedtea/System"
    )]
    pub trait Network {
        fn get_state(&self) -> zbus::Result<NetworkState>;
        fn get_unplugged(&self) -> zbus::Result<Unplugged>;
        fn scan(&self) -> zbus::Result<()>;
        fn connect_wifi(
            &self,
            ssid: &[u8],
            security: WifiSecurity,
            passphrase: &str,
        ) -> zbus::Result<()>;
        fn connect_hidden_wifi(&self, ssid: &[u8], passphrase: &str) -> zbus::Result<()>;
        fn activate(&self, uuid: &str) -> zbus::Result<()>;
        fn deactivate(&self, uuid: &str) -> zbus::Result<()>;
        fn forget(&self, uuid: &str) -> zbus::Result<()>;
        fn set_wifi_enabled(&self, on: bool) -> zbus::Result<()>;
        fn set_networking_enabled(&self, on: bool) -> zbus::Result<()>;
        #[zbus(signal, name = "Changed")]
        fn network_changed(&self, state: NetworkState) -> zbus::Result<()>;
        #[zbus(signal)]
        fn unplugged_changed(&self, unplugged: Unplugged) -> zbus::Result<()>;
    }
}

pub mod bluetooth {
    use icedtea_contract::system::{BluetoothState, PairingRequest as Request};
    use zbus::proxy;

    #[proxy(
        interface = "org.icedtea.System.Bluetooth",
        default_service = "org.icedtea.System",
        default_path = "/org/icedtea/System"
    )]
    pub trait Bluetooth {
        fn get_state(&self) -> zbus::Result<BluetoothState>;
        fn set_powered(&self, on: bool) -> zbus::Result<()>;
        fn start_discovery(&self) -> zbus::Result<()>;
        fn stop_discovery(&self) -> zbus::Result<()>;
        fn pair(&self, address: &str) -> zbus::Result<()>;
        fn answer_pairing(&self, id: u64, yes: bool, code: &str) -> zbus::Result<()>;
        fn cancel_pairing(&self) -> zbus::Result<()>;
        fn connect(&self, address: &str) -> zbus::Result<()>;
        fn disconnect(&self, address: &str) -> zbus::Result<()>;
        fn remove(&self, address: &str) -> zbus::Result<()>;
        #[zbus(signal, name = "Changed")]
        fn bluetooth_changed(&self, state: BluetoothState) -> zbus::Result<()>;
        #[zbus(signal, name = "PairingRequest")]
        fn pairing_asked(&self, request: Request) -> zbus::Result<()>;
    }
}

pub mod power {
    use icedtea_contract::system::PowerState;
    use zbus::proxy;

    #[proxy(
        interface = "org.icedtea.System.Power",
        default_service = "org.icedtea.System",
        default_path = "/org/icedtea/System"
    )]
    pub trait Power {
        fn get_state(&self) -> zbus::Result<PowerState>;
        fn set_profile(&self, profile: &str) -> zbus::Result<()>;
        #[zbus(signal, name = "Changed")]
        fn power_changed(&self, state: PowerState) -> zbus::Result<()>;
    }
}

pub mod brightness {
    use icedtea_contract::system::BrightnessState;
    use zbus::proxy;

    #[proxy(
        interface = "org.icedtea.System.Brightness",
        default_service = "org.icedtea.System",
        default_path = "/org/icedtea/System"
    )]
    pub trait Brightness {
        fn get_state(&self) -> zbus::Result<BrightnessState>;
        fn set_brightness(&self, percent: u32) -> zbus::Result<()>;
        #[zbus(signal, name = "Changed")]
        fn brightness_changed(&self, state: BrightnessState) -> zbus::Result<()>;
    }
}
