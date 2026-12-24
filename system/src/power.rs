//! Power, by UPower (0.99.20 and later: that of Debian 12), and the power
//! profiles of power-profiles-daemon, or of tuned-ppd in its place.

use std::rc::Rc;

use async_io::Timer;
use futures_util::future::join;
use icedtea_contract::system::{
    BatteryWarning, Charge, Peripheral, PeripheralKind, PowerState, SystemError, readable,
};
use zbus::Connection;
use zbus::zvariant::Value;

use crate::daemon::PACE;
use crate::fail::fail;
use crate::service::{Ask, Door};
use crate::task::{Flag, or};
use crate::upstream::{Layout, Mirror, Spec, Upstream};

const UPOWER: &str = "org.freedesktop.UPower";
const UPOWER_PATH: &str = "/org/freedesktop/UPower";
const DEVICE: &str = "org.freedesktop.UPower.Device";
/// All batteries of the computer, taken together.
const DISPLAY: &str = "/org/freedesktop/UPower/devices/DisplayDevice";

static BATTERIES: Spec = Spec {
    name: UPOWER,
    layout: Layout::Listed {
        fixed: &[(UPOWER_PATH, UPOWER), (DISPLAY, DEVICE)],
        list: Some((UPOWER_PATH, UPOWER, "EnumerateDevices")),
        added: "DeviceAdded",
        removed: "DeviceRemoved",
    },
    watched: &[
        (UPOWER, &["OnBattery"]),
        (
            DEVICE,
            &[
                "Type",
                "PowerSupply",
                "Model",
                "IsPresent",
                "State",
                "Percentage",
                "TimeToEmpty",
                "TimeToFull",
                "WarningLevel",
            ],
        ),
    ],
    signals: &[],
    start: true,
};

/// The name since 0.20 (2024), and the one that Debian 12's 0.12 has. Newer ones
/// answer to both.
const PROFILES: &str = "org.freedesktop.UPower.PowerProfiles";
const PROFILES_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
const OLD_PROFILES: &str = "net.hadess.PowerProfiles";
const OLD_PROFILES_PATH: &str = "/net/hadess/PowerProfiles";

static NEW: Spec = Spec {
    name: PROFILES,
    layout: Layout::Listed {
        fixed: &[(PROFILES_PATH, PROFILES)],
        list: None,
        added: "",
        removed: "",
    },
    watched: &[(PROFILES, &["ActiveProfile", "Profiles"])],
    signals: &[],
    start: true,
};

static OLD: Spec = Spec {
    name: OLD_PROFILES,
    layout: Layout::Listed {
        fixed: &[(OLD_PROFILES_PATH, OLD_PROFILES)],
        list: None,
        added: "",
        removed: "",
    },
    watched: &[(OLD_PROFILES, &["ActiveProfile", "Profiles"])],
    signals: &[],
    start: true,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    SetProfile(String),
}

/// `UpDeviceState`.
fn charge(state: u32) -> Charge {
    match state {
        1 => Charge::Charging,
        2 => Charge::Discharging,
        3 => Charge::Empty,
        4 => Charge::Full,
        5 | 6 => Charge::Holding,
        _ => Charge::Unknown,
    }
}

/// `UpDeviceKind`.
fn kind(kind: u32) -> PeripheralKind {
    match kind {
        5 => PeripheralKind::Mouse,
        6 => PeripheralKind::Keyboard,
        8 => PeripheralKind::Phone,
        10 | 13 => PeripheralKind::Tablet,
        12 => PeripheralKind::Gamepad,
        14 => PeripheralKind::Touchpad,
        17 | 19 => PeripheralKind::Headset,
        18 => PeripheralKind::Speakers,
        _ => PeripheralKind::Other,
    }
}

/// Whole percents, of a number that may be none.
fn percent(value: Option<f64>) -> u32 {
    // Casts saturate, and take what is no number for 0.
    value.map_or(0, |p| p.round() as u32).min(100)
}

fn batteries(mirror: &Mirror) -> PowerState {
    let has_battery = mirror.get(DISPLAY, DEVICE, "IsPresent").unwrap_or(false)
        // 2 a battery, 3 a UPS.
        && matches!(mirror.get::<u32>(DISPLAY, DEVICE, "Type"), Some(2 | 3));
    let number = |name| mirror.get::<u32>(DISPLAY, DEVICE, name).unwrap_or(0);
    let mut state = PowerState {
        available: true,
        on_battery: mirror
            .get(UPOWER_PATH, UPOWER, "OnBattery")
            .unwrap_or(false),
        has_battery,
        ..PowerState::default()
    };
    if has_battery {
        state.percentage = percent(mirror.get(DISPLAY, DEVICE, "Percentage"));
        state.charge = charge(number("State"));
        let left = match state.charge {
            Charge::Charging => "TimeToFull",
            _ => "TimeToEmpty",
        };
        let seconds = mirror.get::<i64>(DISPLAY, DEVICE, left).unwrap_or(0);
        // Longer than a week is a guess at nothing.
        let minutes = u32::try_from(seconds / 60).unwrap_or(0);
        state.minutes_left = if minutes > 7 * 24 * 60 { 0 } else { minutes };
        state.warning = match number("WarningLevel") {
            3 => BatteryWarning::Low,
            4 | 5 => BatteryWarning::Critical,
            _ => BatteryWarning::None,
        };
    }
    state.peripherals = mirror
        .paths(DEVICE)
        .filter(|path| *path != DISPLAY)
        .filter(|path| mirror.get(path, DEVICE, "PowerSupply") == Some(false))
        // One that has been switched off or gone out of reach.
        .filter(|path| mirror.get(path, DEVICE, "IsPresent") == Some(true))
        .filter(|path| !mirror.text(path, DEVICE, "Model").is_empty())
        .map(|path| Peripheral {
            name: readable(mirror.text(path, DEVICE, "Model")),
            kind: kind(mirror.get(path, DEVICE, "Type").unwrap_or(0)),
            percentage: percent(mirror.get(path, DEVICE, "Percentage")),
            charging: mirror.get::<u32>(path, DEVICE, "State") == Some(1),
        })
        .collect();
    state.peripherals.sort_by(|a, b| a.name.cmp(&b.name));
    state
}

/// The profiles there are, and the one that is on.
fn profiles(mirror: &Mirror, path: &str, iface: &str) -> (Vec<String>, String) {
    let mut names = Vec::new();
    if let Some(Value::Array(all)) = mirror.get::<&Value<'_>>(path, iface, "Profiles") {
        for profile in all.iter() {
            let Value::Dict(profile) = profile else {
                continue;
            };
            if let Ok(Some(name)) = profile.get::<&str, &str>(&"Profile") {
                names.push(readable(name));
            }
        }
    }
    (names, readable(mirror.text(path, iface, "ActiveProfile")))
}

pub async fn run(conn: &Connection, door: &Door<PowerState, Command>) {
    let dirty = Rc::new(Flag::default());
    let follow = |spec| {
        let flags = vec![Rc::clone(&dirty)];
        Upstream::new(conn, spec, flags, Box::new(|_, _, _| {}))
    };
    let (upower, new, old) = (follow(&BATTERIES), follow(&NEW), follow(&OLD));
    let service = || {
        if new.ready() {
            Some((&new, PROFILES_PATH, PROFILES))
        } else if old.ready() {
            Some((&old, OLD_PROFILES_PATH, OLD_PROFILES))
        } else {
            None
        }
    };
    let publish = async {
        loop {
            dirty.taken().await;
            let mut now = if upower.ready() {
                batteries(&upower.mirror.borrow())
            } else {
                PowerState::default()
            };
            if let Some((service, path, iface)) = service() {
                (now.profiles, now.profile) = profiles(&service.mirror.borrow(), path, iface);
            }
            door.publish(now).await;
            Timer::after(PACE).await;
        }
    };
    let commands = door.serve(|ask: Ask<Command>| async move {
        let Command::SetProfile(profile) = &ask.command;
        let answer = match service() {
            None => Err(fail(
                SystemError::NotAvailable,
                "power-profiles-daemon is not running",
            )),
            Some(_) if !door.last().profiles.contains(profile) => {
                Err(fail(SystemError::NotFound, "there is no such profile"))
            }
            Some((service, path, iface)) => {
                let value = Value::from(profile.as_str());
                service.set(path, iface, "ActiveProfile", value).await
            }
        };
        ask.answer(answer);
    });
    let follow = join(upower.run(), join(new.run(), old.run()));
    or(
        async {
            follow.await;
        },
        async {
            join(publish, commands).await;
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_number_is_too_strange_for_a_battery() {
        assert_eq!(percent(Some(49.6)), 50);
        assert_eq!(percent(Some(f64::NAN)), 0);
        assert_eq!(percent(Some(f64::INFINITY)), 100);
        assert_eq!(percent(Some(-3.0)), 0);
        assert_eq!(percent(None), 0);
    }
}
