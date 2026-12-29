//! The shell's side of `org.icedtea.System`: what it says of the devices, for the notification
//! area, and what the user has it do.
//!
//! Each state is read once the daemon is there, and followed from then on. A signal has the whole
//! state, and there is one for each change: whatever was read before it, the last one is what is.
//!
//! A command may take minutes. So each is on a thread of its own, which is there for as long as
//! it takes, and its end is an update like the others.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use icedtea_contract::system::{
    AUDIO_IFACE, BLUETOOTH_IFACE, BRIGHTNESS_IFACE, Bound, COMMAND_LASTS, NETWORK_IFACE,
    POWER_IFACE, PairingRequest, SYSTEM_BUS_NAME, SYSTEM_PATH, SystemError, WifiSecurity,
};
use zbus::message::Message;
use zeroize::Zeroizing;

use crate::bus_link::{Bus, BusLink, Line, LinkEvent, Service};
use crate::tray::SystemUpdate;
use crate::tray_items::{Items, Order};

const SERVICE: Service = Service {
    name: SYSTEM_BUS_NAME,
    path: SYSTEM_PATH,
};

/// What is read, in this order: a connection without a cable is known as that before it is shown.
const STATES: [(&str, &str); 6] = [
    (AUDIO_IFACE, "GetState"),
    (NETWORK_IFACE, "GetUnplugged"),
    (NETWORK_IFACE, "GetState"),
    (BLUETOOTH_IFACE, "GetState"),
    (POWER_IFACE, "GetState"),
    (BRIGHTNESS_IFACE, "GetState"),
];

/// The daemon ends what takes longer than [`COMMAND_LASTS`], and says so.
const PATIENCE: Duration = COMMAND_LASTS.saturating_add(Duration::from_secs(10));

/// A state is only looked up, and the daemon has it at hand.
const STATE_LASTS: Duration = Duration::from_secs(5);

/// What has a value that the user can set again before the last one is done: then only the newest
/// counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Setting {
    /// Volumes and brightness are in percent.
    Output,
    Input,
    /// By its index.
    Stream(u32),
    Brightness,
    /// The others are 1 or 0.
    OutputMuted,
    InputMuted,
    StreamMuted(u32),
    Wifi,
    Bluetooth,
    /// The search for Bluetooth devices.
    Search,
}

/// Something to be done once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Task {
    PlayOn(String),
    RecordWith(String),
    Profile(String),
    Scan,
    Join {
        ssid: Vec<u8>,
        security: WifiSecurity,
        passphrase: Secret,
    },
    /// Join one that does not tell its name. The passphrase is empty if there is none.
    JoinHidden {
        ssid: Vec<u8>,
        passphrase: Secret,
    },
    /// A saved connection, by its uuid.
    Activate(String),
    Deactivate(String),
    Forget(String),
    /// A device, by its address.
    Pair(String),
    Connect(String),
    Disconnect(String),
    /// Unpair it.
    Remove(String),
    /// The answer to the question of this number.
    Answer(u64, bool, String),
    CancelPairing,
}

/// A passphrase. It is wiped when it is dropped, and never printed.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    #[must_use]
    pub fn new(text: &str) -> Self {
        Secret(Zeroizing::new(text.to_string()))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// For the call that hands it over.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret")
    }
}

/// How a command ended, if not well: with the daemon's word, or without one.
pub type Outcome = Result<(), Option<SystemError>>;

/// What the user has the devices do. No call waits: how it ended is a [`SystemUpdate`].
pub trait SystemCommands: Send + Sync {
    /// [`SystemUpdate::Set`] tells of the end, of the newest value alone.
    fn set(&self, setting: Setting, value: u32);
    /// [`SystemUpdate::Done`] tells of the end, with this `row`.
    fn run(&self, row: &str, task: Task);
    /// For the icon of another program.
    fn order(&self, name: &str, order: Order);
}

/// For a bar without devices.
pub struct NoSystem;

impl SystemCommands for NoSystem {
    fn set(&self, _: Setting, _: u32) {}
    fn run(&self, _: &str, _: Task) {}
    fn order(&self, _: &str, _: Order) {}
}

/// The devices, and the icons of other programs. Either may be missing.
#[derive(Default)]
pub struct Commands {
    pub devices: Option<SystemClient>,
    pub items: Option<Items>,
}

impl SystemCommands for Commands {
    fn set(&self, setting: Setting, value: u32) {
        if let Some(devices) = &self.devices {
            devices.set(setting, value);
        }
    }

    fn run(&self, row: &str, task: Task) {
        if let Some(devices) = &self.devices {
            devices.run(row, task);
        }
    }

    fn order(&self, name: &str, order: Order) {
        if let Some(items) = &self.items {
            items.order(name, order);
        }
    }
}

/// See the module's own doc.
pub struct SystemClient {
    link: Arc<BusLink>,
    tell: Tell,
    settings: Arc<Mutex<Settings>>,
}

type Tell = Arc<dyn Fn(SystemUpdate) -> bool + Send + Sync>;

#[derive(Default)]
struct Settings {
    wanted: BTreeMap<Setting, u32>,
    /// Those that a thread is at.
    busy: BTreeSet<Setting>,
}

fn locked(settings: &Mutex<Settings>) -> MutexGuard<'_, Settings> {
    settings.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SystemClient {
    fn set(&self, setting: Setting, value: u32) {
        {
            let mut settings = locked(&self.settings);
            settings.wanted.insert(setting, value);
            if !settings.busy.insert(setting) {
                return;
            }
        }
        let (tell, settings) = (Arc::clone(&self.tell), Arc::clone(&self.settings));
        let started = self.link.aside(move |line| {
            while let Some(value) = next(&settings, setting) {
                let outcome = outcome(set(line, setting, value));
                if let Err(err) = outcome {
                    tracing::warn!(?setting, ?err, "a device was not set");
                }
                tell(SystemUpdate::Set(setting, value, outcome));
            }
        });
        if let Err(err) = started {
            tracing::warn!(%err, "no thread to set a device");
            let mut settings = locked(&self.settings);
            settings.busy.remove(&setting);
            settings.wanted.remove(&setting);
            drop(settings);
            (self.tell)(SystemUpdate::Set(setting, value, Err(None)));
        }
    }

    fn run(&self, row: &str, task: Task) {
        let (tell, name) = (Arc::clone(&self.tell), row.to_string());
        let started = self.link.aside(move |line| {
            let outcome = outcome(do_task(line, &task));
            if let Err(err) = outcome {
                tracing::warn!(?err, what = what(&task), "a device did not do it");
            }
            tell(SystemUpdate::Done(name, outcome));
        });
        if let Err(err) = started {
            tracing::warn!(%err, "no thread for a device");
            (self.tell)(SystemUpdate::Done(row.to_string(), Err(None)));
        }
    }
}

/// The newest value for `setting`. Without one its thread is done, and the next one has another.
fn next(settings: &Mutex<Settings>, setting: Setting) -> Option<u32> {
    let mut settings = locked(settings);
    let value = settings.wanted.remove(&setting);
    if value.is_none() {
        settings.busy.remove(&setting);
    }
    value
}

fn outcome(done: zbus::Result<Message>) -> Outcome {
    let known = |err: &zbus::Error| match err {
        zbus::Error::MethodError(name, _, _) => SystemError::from_name(name.as_str()),
        _ => None,
    };
    done.map(drop).map_err(|err| known(&err))
}

fn set(line: &Line, setting: Setting, value: u32) -> zbus::Result<Message> {
    let on = value != 0;
    // Without a name it is the one in use.
    let of = |member| line.call(AUDIO_IFACE, member, &("", value));
    match setting {
        Setting::Output => of("SetOutputVolume"),
        Setting::Input => of("SetInputVolume"),
        Setting::Stream(index) => line.call(AUDIO_IFACE, "SetStreamVolume", &(index, value)),
        Setting::OutputMuted => line.call(AUDIO_IFACE, "SetOutputMute", &("", on)),
        Setting::InputMuted => line.call(AUDIO_IFACE, "SetInputMute", &("", on)),
        Setting::StreamMuted(index) => line.call(AUDIO_IFACE, "SetStreamMute", &(index, on)),
        Setting::Brightness => line.call(BRIGHTNESS_IFACE, "SetBrightness", &value),
        Setting::Wifi => line.call(NETWORK_IFACE, "SetWifiEnabled", &on),
        Setting::Bluetooth => line.call(BLUETOOTH_IFACE, "SetPowered", &on),
        Setting::Search if on => line.call(BLUETOOTH_IFACE, "StartDiscovery", &()),
        Setting::Search => line.call(BLUETOOTH_IFACE, "StopDiscovery", &()),
    }
}

/// For the log, which is told neither a name nor a passphrase.
fn what(task: &Task) -> &'static str {
    match task {
        Task::PlayOn(_) => "play on",
        Task::RecordWith(_) => "record with",
        Task::Profile(_) => "profile",
        Task::Scan => "scan",
        Task::Join { .. } => "join",
        Task::JoinHidden { .. } => "join a hidden one",
        Task::Forget(_) => "forget",
        Task::Remove(_) => "remove",
        Task::Activate(_) => "activate",
        Task::Deactivate(_) => "deactivate",
        Task::Pair(_) => "pair",
        Task::Connect(_) => "connect",
        Task::Disconnect(_) => "disconnect",
        Task::Answer(..) => "answer",
        Task::CancelPairing => "cancel pairing",
    }
}

fn do_task(line: &Line, task: &Task) -> zbus::Result<Message> {
    let network = |member, uuid: &String| line.call(NETWORK_IFACE, member, uuid);
    let bluetooth = |member, address: &String| line.call(BLUETOOTH_IFACE, member, address);
    match task {
        Task::PlayOn(name) => line.call(AUDIO_IFACE, "SetDefaultOutput", name),
        Task::RecordWith(name) => line.call(AUDIO_IFACE, "SetDefaultInput", name),
        Task::Profile(name) => line.call(POWER_IFACE, "SetProfile", name),
        Task::Scan => line.call(NETWORK_IFACE, "Scan", &()),
        Task::Join {
            ssid,
            security,
            passphrase,
        } => {
            let args = (ssid, security, passphrase.expose());
            line.call(NETWORK_IFACE, "ConnectWifi", &args)
        }
        Task::JoinHidden { ssid, passphrase } => {
            let args = (ssid, passphrase.expose());
            line.call(NETWORK_IFACE, "ConnectHiddenWifi", &args)
        }
        Task::Activate(uuid) => network("Activate", uuid),
        Task::Forget(uuid) => network("Forget", uuid),
        Task::Deactivate(uuid) => network("Deactivate", uuid),
        Task::Pair(address) => bluetooth("Pair", address),
        Task::Connect(address) => bluetooth("Connect", address),
        Task::Disconnect(address) => bluetooth("Disconnect", address),
        Task::Remove(address) => bluetooth("Remove", address),
        Task::Answer(id, yes, code) => {
            line.call(BLUETOOTH_IFACE, "AnswerPairing", &(id, yes, code))
        }
        Task::CancelPairing => line.call(BLUETOOTH_IFACE, "CancelPairing", &()),
    }
}

/// Tell `tell` of the devices from now on, on threads of their own, until it says that nobody
/// listens. Without the daemon the bar has no icons for them, and runs on.
pub fn follow(
    bus: Bus,
    tell: impl Fn(SystemUpdate) -> bool + Send + Sync + 'static,
) -> Option<SystemClient> {
    let (events, inbox) = channel();
    let sink = move |event| events.send(event).is_ok();
    let start = || {
        let link = Arc::new(BusLink::patient(bus, SERVICE, PATIENCE, sink)?);
        link.connect()?;
        let client = SystemClient {
            link: Arc::clone(&link),
            tell: Arc::new(tell),
            settings: Arc::default(),
        };
        let tell = Arc::clone(&client.tell);
        let thread = std::thread::Builder::new().name("system-state".into());
        thread.spawn(move || read_and_follow(&link, &inbox, &*tell))?;
        std::io::Result::Ok(client)
    };
    start()
        .inspect_err(|err| tracing::error!(%err, "the bar has no icons for the devices"))
        .ok()
}

fn read_and_follow(
    link: &BusLink,
    inbox: &Receiver<LinkEvent>,
    tell: &dyn Fn(SystemUpdate) -> bool,
) {
    while let Ok(event) = inbox.recv() {
        let is_heard = match event {
            LinkEvent::Up | LinkEvent::Stale => STATES
                .iter()
                .all(|(iface, member)| read(link, iface, member).is_none_or(tell)),
            LinkEvent::Down => tell(SystemUpdate::Gone),
            LinkEvent::Signal(signal) => changed(&signal).is_none_or(tell),
        };
        if !is_heard {
            return;
        }
    }
}

/// What the daemon answers `member` of `iface` now. It may not know that one.
fn read(link: &BusLink, iface: &str, member: &str) -> Option<SystemUpdate> {
    fn state<T: Bound + Default + serde::de::DeserializeOwned + zbus::Type>(
        link: &BusLink,
        (iface, member): (&str, &str),
        update: fn(T) -> SystemUpdate,
    ) -> Option<SystemUpdate> {
        let state = link.read_within::<_, T>(STATE_LASTS, iface, member, &());
        // What was known may be of another daemon, or long past.
        let state = state.unwrap_or_else(|err| {
            tracing::warn!(%err, iface, member, "a device's state is not known");
            T::default()
        });
        Some(bounded(state, update))
    }
    let of = (iface, member);
    match of {
        (NETWORK_IFACE, "GetUnplugged") => state(link, of, SystemUpdate::Unplugged),
        (AUDIO_IFACE, _) => state(link, of, SystemUpdate::Audio),
        (NETWORK_IFACE, _) => state(link, of, SystemUpdate::Network),
        (BLUETOOTH_IFACE, _) => state(link, of, SystemUpdate::Bluetooth),
        (POWER_IFACE, _) => state(link, of, SystemUpdate::Power),
        (BRIGHTNESS_IFACE, _) => state(link, of, SystemUpdate::Brightness),
        _ => None,
    }
}

/// What a signal says, if it is about a state.
fn changed(signal: &Message) -> Option<SystemUpdate> {
    fn state<T: Bound + serde::de::DeserializeOwned + zbus::Type>(
        signal: &Message,
        update: fn(T) -> SystemUpdate,
    ) -> Option<SystemUpdate> {
        let state = signal.body().deserialize::<T>();
        let state = state.inspect_err(|err| tracing::warn!(%err, "a device's state is garbled"));
        Some(bounded(state.ok()?, update))
    }
    let header = signal.header();
    if header.member()?.as_str() == "PairingRequest" && header.interface()? == BLUETOOTH_IFACE {
        let request = signal.body().deserialize::<PairingRequest>();
        let request = request.inspect_err(|err| tracing::warn!(%err, "a question is garbled"));
        return Some(SystemUpdate::Question(request.ok()?));
    }
    if header.member()?.as_str() == "UnpluggedChanged" && header.interface()? == NETWORK_IFACE {
        return state(signal, SystemUpdate::Unplugged);
    }
    if header.member()?.as_str() != "Changed" {
        return None;
    }
    match header.interface()?.as_str() {
        AUDIO_IFACE => state(signal, SystemUpdate::Audio),
        NETWORK_IFACE => state(signal, SystemUpdate::Network),
        BLUETOOTH_IFACE => state(signal, SystemUpdate::Bluetooth),
        POWER_IFACE => state(signal, SystemUpdate::Power),
        BRIGHTNESS_IFACE => state(signal, SystemUpdate::Brightness),
        _ => None,
    }
}

/// What came, held to the contract's limits.
fn bounded<T: Bound>(mut state: T, update: fn(T) -> SystemUpdate) -> SystemUpdate {
    state.bound();
    update(state)
}
