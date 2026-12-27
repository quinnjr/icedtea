//! The shell's side of `org.icedtea.System`: what it says of the devices, for the notification
//! area.
//!
//! Each state is read once the daemon is there, and followed from then on. A signal has the whole
//! state, and there is one for each change: whatever was read before it, the last one is what is.

use std::sync::mpsc::{Receiver, channel};

use icedtea_contract::system::{
    AUDIO_IFACE, BLUETOOTH_IFACE, BRIGHTNESS_IFACE, Bound, NETWORK_IFACE, POWER_IFACE,
    SYSTEM_BUS_NAME, SYSTEM_PATH,
};
use zbus::message::Message;

use crate::bus_link::{Bus, BusLink, LinkEvent, Service};
use crate::tray::SystemUpdate;

const SERVICE: Service = Service {
    name: SYSTEM_BUS_NAME,
    path: SYSTEM_PATH,
};

const IFACES: [&str; 5] = [
    AUDIO_IFACE,
    NETWORK_IFACE,
    BLUETOOTH_IFACE,
    POWER_IFACE,
    BRIGHTNESS_IFACE,
];

/// Tell `tell` of the devices from now on, on threads of their own, until it says that nobody
/// listens. Without the daemon the bar has no icons for them, and runs on.
pub fn follow(bus: Bus, tell: impl Fn(SystemUpdate) -> bool + Send + 'static) {
    let (events, inbox) = channel();
    let link = BusLink::new(bus, SERVICE, move |event| events.send(event).is_ok());
    let started = link.and_then(|link| {
        let thread = std::thread::Builder::new().name("system-state".into());
        link.connect()?;
        thread.spawn(move || read_and_follow(&link, &inbox, &tell))
    });
    if let Err(err) = started {
        tracing::error!(%err, "the bar has no icons for the devices");
    }
}

fn read_and_follow(
    link: &BusLink,
    inbox: &Receiver<LinkEvent>,
    tell: &impl Fn(SystemUpdate) -> bool,
) {
    while let Ok(event) = inbox.recv() {
        let is_heard = match event {
            LinkEvent::Up | LinkEvent::Stale => IFACES.iter().all(|iface| {
                let news = read(link, iface);
                news.is_none_or(tell)
            }),
            LinkEvent::Down => tell(SystemUpdate::Gone),
            LinkEvent::Signal(signal) => changed(&signal).is_none_or(tell),
        };
        if !is_heard {
            return;
        }
    }
}

/// What the daemon says of `iface` now. It may not know that one.
fn read(link: &BusLink, iface: &str) -> Option<SystemUpdate> {
    fn state<T: Bound + serde::de::DeserializeOwned + zbus::Type>(
        link: &BusLink,
        iface: &str,
        update: fn(T) -> SystemUpdate,
    ) -> Option<SystemUpdate> {
        match link.read::<_, T>(iface, "GetState", &()) {
            Ok(state) => Some(bounded(state, update)),
            Err(err) => {
                tracing::warn!(%err, iface, "a device's state is not known");
                None
            }
        }
    }
    match iface {
        AUDIO_IFACE => state(link, iface, SystemUpdate::Audio),
        NETWORK_IFACE => state(link, iface, SystemUpdate::Network),
        BLUETOOTH_IFACE => state(link, iface, SystemUpdate::Bluetooth),
        POWER_IFACE => state(link, iface, SystemUpdate::Power),
        BRIGHTNESS_IFACE => state(link, iface, SystemUpdate::Brightness),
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
