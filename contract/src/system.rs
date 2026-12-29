//! The `org.icedtea.System` IPC vocabulary: what `icedtea-system` tells the
//! bar and the settings app about sound, network, Bluetooth and power, and what
//! they can ask it to do.
//!
//! One object ([`SYSTEM_PATH`]) serves one interface per domain. Each has
//! `GetState() -> (State)` and the signal `Changed(State)`, always with the
//! whole state: a client subscribes, reads once, and from then on takes each
//! signal for what is. Nothing is sent while nothing has changed. The network has
//! [`Unplugged`] besides, by `GetUnplugged() -> as` and the signal
//! `UnpluggedChanged(as)`: a client that is older than that goes on without, and one
//! that is newer than the service gets an error for it, and takes it for none.
//!
//! | interface | methods besides `GetState` |
//! |---|---|
//! | [`AUDIO_IFACE`] | `SetOutputVolume(su)`, `SetOutputMute(sb)`, `SetDefaultOutput(s)`, the same three for `Input`, `SetStreamVolume(uu)`, `SetStreamMute(ub)` |
//! | [`NETWORK_IFACE`] | `Scan()`, `ConnectWifi(ayus)`, `ConnectHiddenWifi(ays)`, `Activate(s)`, `Deactivate(s)`, `Forget(s)`, `SetWifiEnabled(b)`, `SetNetworkingEnabled(b)` |
//! | [`BLUETOOTH_IFACE`] | `SetPowered(b)`, `StartDiscovery()`, `StopDiscovery()`, `Pair(s)`, `AnswerPairing(tbs)`, `CancelPairing()`, `Connect(s)`, `Disconnect(s)`, `Remove(s)`; the signal `PairingRequest` |
//! | [`POWER_IFACE`] | `SetProfile(s)` |
//! | [`BRIGHTNESS_IFACE`] | `SetBrightness(u)` |
//!
//! A command answers when it is done, or with one of [`SystemError`]. That may
//! take a while ([`COMMAND_LASTS`]), so a UI must not wait for it on the thread
//! that draws.
//!
//! Commands are carried out for the user of the session, as with our other
//! daemons. Any of the user's programs can give them, so **a sandboxed one must not
//! be let near this name**: neither `--talk-name=org.icedtea.System` nor the whole
//! session bus for a Flatpak. (Without either, its bus proxy keeps it out.) It
//! could join networks and pair devices, and read the names of those around.
//!
//! A key for the brightness sets [`BrightnessState::step`], which moves even a screen
//! with few levels.
//!
//! Much of this was picked by whoever is in radio range or plays a sound, so
//! the most of each is fixed here, and `bound` holds a state to it.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use zbus::Type;

pub const SYSTEM_BUS_NAME: &str = "org.icedtea.System";
pub const SYSTEM_PATH: &str = "/org/icedtea/System";
pub const AUDIO_IFACE: &str = "org.icedtea.System.Audio";
pub const NETWORK_IFACE: &str = "org.icedtea.System.Network";
pub const BLUETOOTH_IFACE: &str = "org.icedtea.System.Bluetooth";
pub const POWER_IFACE: &str = "org.icedtea.System.Power";
pub const BRIGHTNESS_IFACE: &str = "org.icedtea.System.Brightness";

/// Within this, every command has been answered. Pairing takes the longest: the
/// user may have several questions to answer.
pub const COMMAND_LASTS: Duration = Duration::from_secs(180);
/// How long the user has to answer a [`PairingRequest`]. No answer means no.
pub const PAIRING_ANSWER_WITHIN: Duration = Duration::from_secs(50);
/// A search for Bluetooth devices ends by itself after this.
pub const DISCOVERY_LASTS: Duration = Duration::from_secs(60);

/// The loudest volume that can be set, in percent. Above 100 the sound is
/// amplified, and may be distorted; the usual tools stop here as well.
pub const MAX_VOLUME: u32 = 150;

/// The darkest that a screen can be set to, in percent. At 0 many are black.
pub const MIN_BRIGHTNESS: u32 = 1;

/// The longest name, in bytes.
pub const MAX_NAME: usize = 256;
/// The most of each: sound devices of a direction, programs that play, Wi-Fi
/// networks, saved connections, Bluetooth devices, batteries of peripherals.
pub const MAX_AUDIO_DEVICES: usize = 32;
pub const MAX_AUDIO_STREAMS: usize = 64;
pub const MAX_WIFI_NETWORKS: usize = 64;
pub const MAX_CONNECTIONS: usize = 128;
pub const MAX_BLUETOOTH_DEVICES: usize = 64;
pub const MAX_PERIPHERALS: usize = 16;
pub const MAX_PROFILES: usize = 8;
/// The longest name of a Wi-Fi network there can be.
pub const MAX_SSID: usize = 32;

/// Why a command was not done. Goes over the bus as the D-Bus error
/// [`SystemError::name`], with a sentence for the log or the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemError {
    /// The service behind it (NetworkManager, BlueZ, ...) is not running.
    NotAvailable,
    /// It can't be done here: an enterprise network, say.
    NotSupported,
    /// There is no such device, network or connection any more.
    NotFound,
    /// The passphrase is wrong, or can't be one.
    BadPassphrase,
    /// The user, the other device or the system said no.
    Refused,
    /// The same thing is being done already, or too much at once.
    Busy,
    TimedOut,
    Failed,
}

impl SystemError {
    const ALL: [Self; 8] = [
        Self::NotAvailable,
        Self::NotSupported,
        Self::NotFound,
        Self::BadPassphrase,
        Self::Refused,
        Self::Busy,
        Self::TimedOut,
        Self::Failed,
    ];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::NotAvailable => "org.icedtea.System.Error.NotAvailable",
            Self::NotSupported => "org.icedtea.System.Error.NotSupported",
            Self::NotFound => "org.icedtea.System.Error.NotFound",
            Self::BadPassphrase => "org.icedtea.System.Error.BadPassphrase",
            Self::Refused => "org.icedtea.System.Error.Refused",
            Self::Busy => "org.icedtea.System.Error.Busy",
            Self::TimedOut => "org.icedtea.System.Error.TimedOut",
            Self::Failed => "org.icedtea.System.Error.Failed",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|error| error.name() == name)
    }
}

/// Sound. Not `available` without a sound server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct AudioState {
    pub available: bool,
    /// Loudspeakers and headphones, by description.
    pub outputs: Vec<AudioDevice>,
    /// Microphones, by description.
    pub inputs: Vec<AudioDevice>,
    /// What plays now, by program.
    pub streams: Vec<AudioStream>,
}

/// A commands' name for a device is `name`; an empty one stands for the default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct AudioDevice {
    /// The server's own, which stays the same.
    pub name: String,
    /// For the user.
    pub description: String,
    /// `headset`, `headphone`, `speaker`, `internal`, ...; empty if not known.
    pub form_factor: String,
    /// In percent, as the usual tools show it. Can be above [`MAX_VOLUME`] if
    /// another program made it so.
    pub volume: u32,
    /// Apart from the volume, which stays as it was for when it is let go.
    pub muted: bool,
    pub is_default: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct AudioStream {
    pub index: u32,
    pub app: String,
    /// An icon theme's name; may be empty.
    pub icon: String,
    /// What it plays; may be empty.
    pub title: String,
    pub volume: u32,
    pub muted: bool,
}

/// Network. Not `available` without NetworkManager.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct NetworkState {
    pub available: bool,
    pub enabled: bool,
    pub reach: Reach,
    /// What the traffic goes over: an entry of `connections`, by its uuid.
    /// Empty without one.
    pub primary: String,
    pub has_wifi: bool,
    pub wifi_enabled: bool,
    /// Off by a switch or key of the computer: `SetWifiEnabled` can't help.
    pub wifi_blocked: bool,
    pub scanning: bool,
    /// The one in use first, then those with a saved connection, then the
    /// others; each by strength.
    pub networks: Vec<WifiNetwork>,
    /// By name.
    pub connections: Vec<Connection>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub enum Reach {
    #[default]
    Offline,
    Connecting,
    /// Connected, but the internet can't be reached.
    Limited,
    /// Connected, and a web page wants a login first.
    Portal,
    Online,
}

/// All access points that go by one name and are secured alike.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct WifiNetwork {
    /// Its name as it is, to be handed to `ConnectWifi`. Need not be text.
    pub ssid: Vec<u8>,
    /// Its name to be read.
    pub name: String,
    pub security: WifiSecurity,
    /// Of the strongest, or of the one in use; 0 to 100, in coarse steps.
    pub strength: u32,
    /// The saved connection for it; empty without one.
    pub uuid: String,
    pub link: Link,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub enum WifiSecurity {
    /// For all to join and to listen in on.
    #[default]
    Open,
    /// No passphrase, but encrypted (OWE).
    Enhanced,
    /// A passphrase: WPA2, WPA3.
    Personal,
    /// A login (802.1X). `ConnectWifi` can't set one up.
    Enterprise,
    /// WEP, broken for decades. `ConnectWifi` can't set one up.
    Wep,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub enum Link {
    #[default]
    Off,
    Connecting,
    On,
}

/// One that NetworkManager has saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Connection {
    pub uuid: String,
    pub name: String,
    pub kind: ConnectionKind,
    pub link: Link,
}

/// The wired ones of [`NetworkState::connections`] that no cable is there for, by uuid:
/// they can't be activated. Not a field of theirs, as each client takes a state of one
/// signature only, and would know nothing of the network with another.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Unplugged(pub Vec<String>);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub enum ConnectionKind {
    #[default]
    Other,
    Wired,
    Wifi,
    Mobile,
    Vpn,
}

/// Bluetooth. Not `available` without BlueZ.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct BluetoothState {
    pub available: bool,
    pub has_adapter: bool,
    pub powered: bool,
    /// Whether `StartDiscovery` holds. Another program's search is not told.
    pub discovering: bool,
    /// The paired ones, and in a search the others; each by name.
    pub devices: Vec<BluetoothDevice>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct BluetoothDevice {
    pub address: String,
    pub name: String,
    /// An icon theme's name, such as `audio-headset`; may be empty.
    pub icon: String,
    pub paired: bool,
    pub connected: bool,
    pub has_battery: bool,
    /// In percent.
    pub battery: u32,
}

/// A question about the device that a client pairs, sent to that client alone. A
/// device without a way to show or take a code may be paired without any: the user
/// has said which one by `Pair`.
/// It answers `AnswerPairing(id, yes, code)`, within
/// [`PAIRING_ANSWER_WITHIN`]. A new question takes the place of the one before,
/// and the end of `Pair` ends the last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PairingRequest {
    pub id: u64,
    pub address: String,
    pub name: String,
    pub kind: PairingKind,
    /// The code to show; empty where there is none.
    pub code: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
pub enum PairingKind {
    /// Does the other device show this same code?
    Compare,
    /// To be typed on the other device. Needs no answer.
    Show,
    /// The other device's PIN: 1 to 16 characters.
    EnterPin,
    /// The code that the other device shows: up to 6 digits.
    EnterPasskey,
    /// There is no code. Is this the device?
    Authorize,
}

/// Power. Not `available` without UPower; the profiles are there without it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PowerState {
    pub available: bool,
    pub on_battery: bool,
    /// Whether the next four say anything: a desktop has none.
    pub has_battery: bool,
    pub percentage: u32,
    pub charge: Charge,
    /// Until it is empty or full, by the minute; 0 if not known.
    pub minutes_left: u32,
    pub warning: BatteryWarning,
    /// Mice, headsets and such, by name.
    pub peripherals: Vec<Peripheral>,
    /// `power-saver`, `balanced`, `performance`: those there are.
    pub profiles: Vec<String>,
    pub profile: String,
}

/// The built-in screen. Not `available` if it has no light that can be set, as
/// that of a desktop.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct BrightnessState {
    pub available: bool,
    pub percent: u32,
    /// How many there are above dark. A few screens have less than ten, and then
    /// most percentages are not one of them.
    pub levels: u32,
}

impl BrightnessState {
    /// The level for a percentage: the nearest, and never 0.
    pub fn level(levels: u32, percent: u32) -> u32 {
        let percent = u64::from(percent.clamp(MIN_BRIGHTNESS, 100));
        let level = (u64::from(levels) * percent + 50) / 100;
        u32::try_from(level).unwrap_or(levels).max(1)
    }

    /// The percentage of a level.
    pub fn percent_of(levels: u32, level: u32) -> u32 {
        let (all, level) = (u64::from(levels.max(1)), u64::from(level));
        u32::try_from((level.min(all) * 100 + all / 2) / all).unwrap_or(100)
    }

    /// What to set for a key that makes it lighter or darker by so many percent. It
    /// is at least one level away, unless there is none in that direction: with few
    /// levels, `percent + by` can be the one that it is at.
    pub fn step(&self, by: i32) -> u32 {
        let to = self
            .percent
            .saturating_add_signed(by)
            .clamp(MIN_BRIGHTNESS, 100);
        let now = Self::level(self.levels, self.percent);
        if by == 0 || Self::level(self.levels, to) != now {
            return to;
        }
        let next = now.saturating_add_signed(by.signum());
        Self::percent_of(self.levels, next.clamp(1, self.levels.max(1)))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub enum Charge {
    #[default]
    Unknown,
    Charging,
    Discharging,
    Empty,
    Full,
    /// Plugged in, and neither charging nor full: a charge limit, say.
    Holding,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub enum BatteryWarning {
    #[default]
    None,
    Low,
    Critical,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Peripheral {
    pub name: String,
    pub kind: PeripheralKind,
    pub percentage: u32,
    pub charging: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub enum PeripheralKind {
    #[default]
    Other,
    Mouse,
    Keyboard,
    Phone,
    Tablet,
    Gamepad,
    Touchpad,
    Headset,
    Speakers,
}

/// A name for people to read: on one line, without anything that would turn the
/// text around it (the writing direction's control characters), and not too long.
#[must_use]
pub fn readable(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        let hidden = matches!(c, '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
        let c = if c.is_control() || hidden { ' ' } else { c };
        if out.len() + c.len_utf8() > MAX_NAME {
            break;
        }
        out.push(c);
    }
    out.trim().to_owned()
}

fn cut(s: &mut String) {
    if s.len() > MAX_NAME {
        s.truncate(s.floor_char_boundary(MAX_NAME));
        s.shrink_to_fit();
    }
}

/// Cut a state down to the limits above. The daemon does this to what it sends,
/// and a client to what it got.
pub trait Bound {
    fn bound(&mut self);
}

impl Bound for AudioState {
    fn bound(&mut self) {
        for devices in [&mut self.outputs, &mut self.inputs] {
            // Not the default one, wherever it is.
            if let Some(at) = devices.iter().position(|d| d.is_default)
                && at >= MAX_AUDIO_DEVICES
            {
                devices.swap(MAX_AUDIO_DEVICES - 1, at);
            }
            // A name is handed back as it is: half of one is nobody's.
            devices.retain(|d| d.name.len() <= MAX_NAME);
            devices.truncate(MAX_AUDIO_DEVICES);
            for device in devices {
                cut(&mut device.description);
                cut(&mut device.form_factor);
            }
        }
        self.streams.truncate(MAX_AUDIO_STREAMS);
        for stream in &mut self.streams {
            cut(&mut stream.app);
            cut(&mut stream.icon);
            cut(&mut stream.title);
        }
    }
}

impl Bound for NetworkState {
    fn bound(&mut self) {
        cut(&mut self.primary);
        self.networks.retain(|n| n.ssid.len() <= MAX_SSID);
        self.networks.truncate(MAX_WIFI_NETWORKS);
        for network in &mut self.networks {
            cut(&mut network.name);
            cut(&mut network.uuid);
        }
        // Not what is in use, wherever it is.
        if self.connections.len() > MAX_CONNECTIONS {
            self.connections.sort_by_key(|c| c.link == Link::Off);
            self.connections.truncate(MAX_CONNECTIONS);
        }
        for connection in &mut self.connections {
            cut(&mut connection.uuid);
            cut(&mut connection.name);
        }
    }
}

impl Bound for Unplugged {
    fn bound(&mut self) {
        self.0.truncate(MAX_CONNECTIONS);
        self.0.iter_mut().for_each(cut);
    }
}

impl Bound for BluetoothState {
    fn bound(&mut self) {
        if self.devices.len() > MAX_BLUETOOTH_DEVICES {
            self.devices.sort_by_key(|d| (!d.connected, !d.paired));
            self.devices.truncate(MAX_BLUETOOTH_DEVICES);
        }
        for device in &mut self.devices {
            cut(&mut device.address);
            cut(&mut device.name);
            cut(&mut device.icon);
        }
    }
}

impl Bound for PowerState {
    fn bound(&mut self) {
        self.peripherals.truncate(MAX_PERIPHERALS);
        for peripheral in &mut self.peripherals {
            cut(&mut peripheral.name);
        }
        self.profiles.truncate(MAX_PROFILES);
        for profile in &mut self.profiles {
            cut(profile);
        }
        cut(&mut self.profile);
    }
}

impl Bound for BrightnessState {
    fn bound(&mut self) {
        self.percent = self.percent.min(100);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shell and the daemon are two programs: a change here is one to both.
    #[test]
    fn wire_signatures_are_locked() {
        let sig = |s: &zbus::Signature| s.to_string();
        assert_eq!(sig(AudioState::SIGNATURE), "(ba(sssubb)a(sssubb)a(usssub))");
        assert_eq!(sig(NetworkState::SIGNATURE), "(bbusbbbba(aysuusu)a(ssuu))");
        assert_eq!(sig(Unplugged::SIGNATURE), "as");
        assert_eq!(sig(BluetoothState::SIGNATURE), "(bbbba(sssbbbu))");
        assert_eq!(sig(PairingRequest::SIGNATURE), "(tssus)");
        assert_eq!(sig(BrightnessState::SIGNATURE), "(buu)");
        assert_eq!(sig(PowerState::SIGNATURE), "(bbbuuuua(suub)ass)");
    }

    #[test]
    fn an_error_is_known_by_its_name() {
        for error in SystemError::ALL {
            assert_eq!(SystemError::from_name(error.name()), Some(error));
        }
        assert_eq!(SystemError::from_name("org.bluez.Error.Failed"), None);
    }

    /// Mutation check: let any of the three kinds through.
    #[test]
    fn a_name_from_the_air_is_one_line_of_plain_text() {
        assert_eq!(readable(" Caf\u{e9}\n\u{7}net "), "Caf\u{e9}  net");
        // Would show as "Homegnp.exe" otherwise.
        assert_eq!(readable("Home\u{202e}exe"), "Home exe");
        // The Arabic letter mark is one of those too, far from the others.
        assert_eq!(readable("Home\u{61c}1"), "Home 1");
        let long = readable(&"\u{fc}".repeat(1000));
        assert_eq!(long.len(), MAX_NAME);
    }

    /// Mutation check: truncate without looking at what is in use.
    #[test]
    fn what_is_in_use_is_never_cut_off() {
        let mut audio = AudioState {
            outputs: vec![AudioDevice::default(); 100],
            ..Default::default()
        };
        audio.outputs[80].is_default = true;
        audio.bound();
        assert_eq!(audio.outputs.len(), MAX_AUDIO_DEVICES);
        assert!(audio.outputs.iter().any(|d| d.is_default));

        let mut network = NetworkState {
            connections: vec![Connection::default(); 500],
            ..Default::default()
        };
        network.connections[499].link = Link::On;
        network.networks = vec![WifiNetwork::default(); 500];
        network.bound();
        assert_eq!(network.connections.len(), MAX_CONNECTIONS);
        assert_eq!(network.networks.len(), MAX_WIFI_NETWORKS);
        assert!(network.connections.iter().any(|c| c.link == Link::On));

        let mut bluetooth = BluetoothState {
            devices: vec![BluetoothDevice::default(); 500],
            ..Default::default()
        };
        bluetooth.devices[499].connected = true;
        bluetooth.bound();
        assert_eq!(bluetooth.devices.len(), MAX_BLUETOOTH_DEVICES);
        assert!(bluetooth.devices[0].connected);
    }

    /// Mutation check: give `percent + by` alone.
    #[test]
    fn a_step_of_brightness_always_moves() {
        for levels in [1, 2, 7, 15, 20, 99, 100, 101, 255, 1000, u32::MAX] {
            for at in 1..=levels.min(300) {
                let state = BrightnessState {
                    available: true,
                    percent: BrightnessState::percent_of(levels, at),
                    levels,
                };
                for by in [-10, -5, -1, 1, 5, 10] {
                    let to = BrightnessState::level(levels, state.step(by));
                    let text = format!("{levels} levels, at {at}, by {by}: to {to}");
                    if by > 0 {
                        assert!(to > at || state.percent == 100, "{text}");
                    } else {
                        assert!(to < at || state.percent <= 1 || at == 1, "{text}");
                    }
                }
            }
        }
        // 4 of 7, and 5 % more would be 4 again.
        let state = BrightnessState {
            available: true,
            percent: 57,
            levels: 7,
        };
        assert_eq!((state.step(5), state.step(-5)), (71, 43));
        assert_eq!(state.step(20), 77);
        assert_eq!(state.step(0), 57);
        assert_eq!(BrightnessState::default().step(5), 100);
    }

    /// Mutation check: leave out one of the two limits.
    #[test]
    fn a_screen_is_never_set_to_dark() {
        assert_eq!(BrightnessState::level(1000, 0), 10);
        assert_eq!(BrightnessState::level(1000, 50), 500);
        assert_eq!(BrightnessState::level(1000, 4000), 1000);
        assert_eq!(BrightnessState::level(7, 1), 1);
        assert_eq!(BrightnessState::level(u32::MAX, 100), u32::MAX);
    }
}
