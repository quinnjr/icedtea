//! Batteries and power profiles, with mocks of UPower and power-profiles-daemon.

mod support;

use std::collections::HashMap;
use std::time::Duration;

use icedtea_contract::system::{
    BatteryWarning, Charge, POWER_IFACE, PeripheralKind, PowerState, SystemError,
};
use icedtea_system::client::power::PowerProxyBlocking;
use support::{Mock, Reply, changes, error, wait, world};
use zbus::zvariant::Value;

const UPOWER: &str = "org.freedesktop.UPower";
const UPOWER_PATH: &str = "/org/freedesktop/UPower";
const DEVICE: &str = "org.freedesktop.UPower.Device";
const DISPLAY: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const BATTERY: &str = "/org/freedesktop/UPower/devices/battery_BAT0";
const MOUSE: &str = "/org/freedesktop/UPower/devices/mouse_1";
const HEADSET: &str = "/org/freedesktop/UPower/devices/headset_1";

fn upower(address: &str) -> Mock {
    let mock = Mock::new(address, UPOWER, |stage, _, member, _| match member {
        "EnumerateDevices" => {
            let mut paths = vec![BATTERY.to_owned(), MOUSE.to_owned()];
            if stage.has(HEADSET) {
                paths.push(HEADSET.to_owned());
            }
            Reply::Paths(paths)
        }
        _ => Reply::Error("org.freedesktop.DBus.Error.UnknownMethod", member.into()),
    });
    mock.put(UPOWER_PATH, UPOWER, &[("OnBattery", true.into())]);
    let battery = [
        ("Type", 2_u32.into()),
        ("PowerSupply", true.into()),
        ("IsPresent", true.into()),
        ("State", 2_u32.into()),
        ("Percentage", 61.4_f64.into()),
        ("TimeToEmpty", 5430_i64.into()),
        ("TimeToFull", 0_i64.into()),
        ("WarningLevel", 1_u32.into()),
        ("Model", "".into()),
    ];
    mock.put(DISPLAY, DEVICE, &battery);
    mock.put(BATTERY, DEVICE, &battery);
    mock.put(MOUSE, DEVICE, &peripheral("A mouse", 5, 80.0));
    mock
}

fn peripheral(model: &'static str, kind: u32, percent: f64) -> [(&'static str, Value<'static>); 6] {
    [
        ("Type", kind.into()),
        ("PowerSupply", false.into()),
        ("IsPresent", true.into()),
        ("State", 2_u32.into()),
        ("Percentage", percent.into()),
        ("Model", model.into()),
    ]
}

fn profiles(address: &str, name: &'static str, path: &str, active: &'static str) -> Mock {
    let mock = Mock::new(address, name, |_, _, member, _| {
        Reply::Error("org.freedesktop.DBus.Error.UnknownMethod", member.into())
    });
    let all: Vec<HashMap<&str, Value<'_>>> = ["power-saver", "balanced"]
        .iter()
        .map(|name| HashMap::from([("Profile", Value::from(*name)), ("Driver", "none".into())]))
        .collect();
    let of = [("ActiveProfile", active.into()), ("Profiles", all.into())];
    mock.put(path, name, &of);
    mock
}

fn state(power: &PowerProxyBlocking<'_>, when: impl Fn(&PowerState) -> bool) -> PowerState {
    wait("a state", || {
        Some(power.get_state().unwrap()).filter(|state| when(state))
    })
}

#[test]
fn a_battery_a_mouse_and_a_headset() {
    let Some(mut world) = world() else { return };
    let upower = upower(world.system());
    let client = world.start();
    let power = PowerProxyBlocking::new(&client).unwrap();
    // Without the service, and then with it.
    assert!(!power.get_state().unwrap().available);
    upower.appear();
    let now = state(&power, |s| s.available);
    assert!(now.on_battery && now.has_battery);
    assert_eq!((now.percentage, now.charge), (61, Charge::Discharging));
    assert_eq!(now.minutes_left, 90);
    assert_eq!(now.warning, BatteryWarning::None);
    assert_eq!(now.peripherals.len(), 1, "the battery itself is none");
    assert_eq!(now.peripherals[0].kind, PeripheralKind::Mouse);

    // Plugged in.
    let plugged = [
        ("State", 1_u32.into()),
        ("TimeToFull", 600_i64.into()),
        ("Percentage", 62.0_f64.into()),
    ];
    upower.set(DISPLAY, DEVICE, &plugged);
    upower.set(UPOWER_PATH, UPOWER, &[("OnBattery", false.into())]);
    let now = state(&power, |s| !s.on_battery && s.percentage == 62);
    assert_eq!((now.charge, now.minutes_left), (Charge::Charging, 10));

    // What we don't tell of, we don't tell.
    let told = changes::<PowerState>(&client, POWER_IFACE);
    for time in 0..30_i64 {
        let of = [
            ("TimeToFull", (600 + time).into()),
            ("EnergyRate", 5.5_f64.into()),
        ];
        upower.set(DISPLAY, DEVICE, &of);
    }
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(told.try_iter().count(), 0);

    // It is gone, and so is all we knew.
    upower.vanish();
    assert_eq!(state(&power, |s| !s.available), PowerState::default());
    upower.appear();
    state(&power, |s| s.available);
    // A device that goes.
    let gone = zbus::zvariant::ObjectPath::try_from(MOUSE).unwrap();
    upower.emit(UPOWER_PATH, UPOWER, "DeviceRemoved", &(gone,));
    state(&power, |s| s.peripherals.is_empty());
    // One that comes is asked for, with the rest.
    upower.put(HEADSET, DEVICE, &peripheral("A headset", 17, 30.0));
    let new = zbus::zvariant::ObjectPath::try_from(HEADSET).unwrap();
    upower.emit(UPOWER_PATH, UPOWER, "DeviceAdded", &(new,));
    state(&power, |s| {
        s.peripherals
            .iter()
            .any(|p| p.kind == PeripheralKind::Headset)
    });
}

/// Mutation check: forget the old name, or prefer it.
#[test]
fn the_profiles_go_by_a_new_name_and_an_old_one() {
    let Some(mut world) = world() else { return };
    let old = profiles(
        world.system(),
        "net.hadess.PowerProfiles",
        "/net/hadess/PowerProfiles",
        "power-saver",
    );
    old.appear();
    let client = world.start();
    let power = PowerProxyBlocking::new(&client).unwrap();
    let now = state(&power, |s| !s.profiles.is_empty());
    assert_eq!(now.profiles, ["power-saver", "balanced"]);
    assert_eq!(now.profile, "power-saver");
    assert!(!now.available, "that is UPower");
    power.set_profile("balanced").unwrap();
    state(&power, |s| s.profile == "balanced");
    assert_eq!(error(power.set_profile("warp")), SystemError::NotFound);

    let new = profiles(
        world.system(),
        "org.freedesktop.UPower.PowerProfiles",
        "/org/freedesktop/UPower/PowerProfiles",
        "power-saver",
    );
    new.appear();
    state(&power, |s| s.profile == "power-saver");
    power.set_profile("balanced").unwrap();
    state(&power, |s| s.profile == "balanced");
    assert_eq!(new.called("Set").len(), 1);
    assert_eq!(old.called("Set").len(), 1);
}

/// Mutation check: load the domains one after the other, or have no limit.
#[test]
fn an_upstream_that_hangs_holds_nobody_up() {
    let Some(mut world) = world() else { return };
    let address = world.system().to_owned();
    let hangs = Mock::new(&address, UPOWER, |_, _, _, _| Reply::Hang);
    // `GetAll` is answered with an error; the list of devices never.
    hangs.put(UPOWER_PATH, UPOWER, &[("OnBattery", true.into())]);
    hangs.put(DISPLAY, DEVICE, &peripheral("x", 2, 1.0));
    hangs.appear();
    let profiles = profiles(
        &address,
        "org.freedesktop.UPower.PowerProfiles",
        "/org/freedesktop/UPower/PowerProfiles",
        "balanced",
    );
    profiles.appear();
    let client = world.start();
    let power = PowerProxyBlocking::new(&client).unwrap();
    let now = state(&power, |s| s.profile == "balanced");
    assert!(!now.available);
    hangs.wait_for("EnumerateDevices");
    power.set_profile("power-saver").unwrap();
    // One in its place that does answer is asked at once.
    hangs.vanish();
    let upower = upower(&address);
    let began = std::time::Instant::now();
    upower.appear();
    state(&power, |s| s.available);
    assert!(began.elapsed() < Duration::from_secs(5));
}
