//! Networks, with a mock of NetworkManager.

mod support;

use std::collections::HashMap;
use std::time::Duration;

use icedtea_contract::system::{
    ConnectionKind, Link, NETWORK_IFACE, NetworkState, Reach, SystemError, WifiSecurity,
};
use icedtea_system::client::network::NetworkProxyBlocking;
use support::{Mock, Reply, Stage, changes, error, path, wait, world};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const NM: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const WLAN: &str = "/org/freedesktop/NetworkManager/Devices/3";

const SECRET: &str = "correct horse battery";

fn point(n: u32) -> String {
    format!("{ROOT}/AccessPoint/{n}")
}

fn saved(n: u32) -> String {
    format!("{ROOT}/Settings/{n}")
}

type Settings = HashMap<String, HashMap<String, OwnedValue>>;

fn settings(of: &[(&str, &str, Value<'_>)]) -> Settings {
    let mut settings = Settings::new();
    for (group, key, value) in of {
        settings
            .entry((*group).to_owned())
            .or_default()
            .insert((*key).to_owned(), value.try_to_owned().unwrap());
    }
    settings
}

/// What is saved: a Wi-Fi network, a VPN, and the loopback device.
fn known(path: &str) -> Option<Settings> {
    if path == saved(1) {
        Some(settings(&[
            ("connection", "id", "Home".into()),
            ("connection", "uuid", "uuid-home".into()),
            ("connection", "type", "802-11-wireless".into()),
            ("802-11-wireless", "ssid", b"home".to_vec().into()),
            ("802-11-wireless-security", "key-mgmt", "wpa-psk".into()),
        ]))
    } else if path == saved(2) {
        Some(settings(&[
            ("connection", "id", "Work VPN".into()),
            ("connection", "uuid", "uuid-vpn".into()),
            ("connection", "type", "vpn".into()),
        ]))
    } else if path == saved(3) {
        Some(settings(&[
            ("connection", "id", "lo".into()),
            ("connection", "uuid", "uuid-lo".into()),
            ("connection", "type", "loopback".into()),
        ]))
    } else {
        None
    }
}

fn become_active(nm: &Stage, n: u32, uuid: &str) -> String {
    let active = format!("{ROOT}/ActiveConnection/{n}");
    nm.add(
        &active,
        ACTIVE,
        &[("Uuid", uuid.into()), ("State", 1_u32.into())],
    );
    active
}

/// The end of an attempt, as NetworkManager tells of it.
fn over(nm: &Stage, active: &str, up: bool, reason: u32) {
    let state = if up { 2_u32 } else { 4 };
    nm.set(active, ACTIVE, &[("State", state.into())]);
    nm.emit(active, ACTIVE, "StateChanged", &(state, reason));
    if !up {
        nm.remove(active);
    }
}

/// The passphrase in the settings of a call that adds a connection.
fn passphrase(settings: &Settings) -> String {
    settings
        .get("802-11-wireless-security")
        .and_then(|group| group.get("psk"))
        .and_then(|psk| psk.downcast_ref::<String>().ok())
        .unwrap_or_default()
}

fn network_manager(address: &str) -> Mock {
    let nm = Mock::new(address, NM, |nm, path, member, call| {
        let body = call.body();
        match member {
            "GetSettings" => match known(path) {
                Some(settings) => Reply::Settings(settings),
                None => Reply::Error(
                    "org.freedesktop.NetworkManager.Settings.PermissionDenied",
                    "no".into(),
                ),
            },
            "GetPermissions" => Reply::Names(HashMap::from([(
                "org.freedesktop.NetworkManager.settings.modify.system".to_owned(),
                "auth".to_owned(),
            )])),
            "ActivateConnection" => {
                let (profile, _, _): (OwnedObjectPath, OwnedObjectPath, OwnedObjectPath) =
                    body.deserialize().unwrap();
                let uuid = known(&profile).unwrap()["connection"]["uuid"]
                    .downcast_ref::<String>()
                    .unwrap();
                let active = become_active(nm, 5, &uuid);
                let (nm, path) = (nm.clone(), active.clone());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    over(&nm, &path, true, 1);
                });
                Reply::Path(active)
            }
            "AddAndActivateConnection" => {
                let (settings, _, _): (Settings, OwnedObjectPath, OwnedObjectPath) =
                    body.deserialize().unwrap();
                nm.add(&saved(9), PROFILE, &[("Flags", 0_u32.into())]);
                let n = nm.called("AddAndActivateConnection").len() as u32;
                let active = become_active(nm, 100 + n, "uuid-new");
                let good = passphrase(&settings) == SECRET;
                let (nm, path) = (nm.clone(), active.clone());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    over(&nm, &path, good, if good { 1 } else { 9 });
                });
                Reply::Two(saved(9), active)
            }
            "Update" => {
                let (settings,): (Settings,) = body.deserialize().unwrap();
                // Its words have the passphrase in them.
                Reply::Error(
                    "org.freedesktop.NetworkManager.Settings.Connection.InvalidProperty",
                    format!("psk: {} is not valid", passphrase(&settings)),
                )
            }
            "Delete" => {
                nm.remove(path);
                Reply::Done
            }
            "DeactivateConnection" => {
                let (active,): (OwnedObjectPath,) = body.deserialize().unwrap();
                nm.remove(&active);
                Reply::Done
            }
            _ => Reply::Done,
        }
    });
    nm.put(
        ROOT,
        NM,
        &[
            ("State", 70_u32.into()),
            ("Connectivity", 4_u32.into()),
            ("NetworkingEnabled", true.into()),
            ("WirelessEnabled", true.into()),
            ("WirelessHardwareEnabled", true.into()),
            ("PrimaryConnection", path("/")),
        ],
    );
    let points: Vec<OwnedObjectPath> = (1..=8)
        .map(|n| OwnedObjectPath::try_from(point(n)).unwrap())
        .collect();
    nm.put(WLAN, DEVICE, &[("ActiveConnection", path("/"))]);
    let wireless = support::properties(&[
        ("AccessPoints", points.into()),
        ("ActiveAccessPoint", path("/")),
        ("LastScan", 1000_i64.into()),
    ]);
    nm.put_more(WLAN, WIRELESS, wireless);
    let ap = |n: u32, ssid: &[u8], strength: u8, rsn: u32| {
        nm.put(
            &point(n),
            POINT,
            &[
                ("Ssid", ssid.to_vec().into()),
                ("Strength", strength.into()),
                ("Flags", u32::from(rsn != 0).into()),
                ("WpaFlags", 0_u32.into()),
                ("RsnFlags", rsn.into()),
            ],
        );
    };
    ap(1, b"home", 30, 0x188);
    ap(2, b"home", 71, 0x188);
    // The same name, and not the same network.
    ap(3, b"home", 90, 0);
    ap(4, b"caf\xe9\n", 50, 0);
    ap(5, b"campus", 95, 0x288);
    ap(6, b"", 99, 0x188);
    ap(7, b"next door", 40, 0x188);
    ap(8, b"\0\0\0\0", 99, 0x188);
    for n in 1..=3 {
        nm.put(&saved(n), PROFILE, &[("Flags", 0_u32.into())]);
    }
    nm
}

fn state(network: &NetworkProxyBlocking<'_>, when: impl Fn(&NetworkState) -> bool) -> NetworkState {
    wait("a state", || {
        Some(network.get_state().unwrap()).filter(|state| when(state))
    })
}

fn told(state: &NetworkState) -> bool {
    state.available && state.connections.len() == 2
}

#[test]
fn what_there_is() {
    let Some(mut world) = world() else { return };
    let nm = network_manager(world.system());
    nm.appear();
    let client = world.start();
    let network = NetworkProxyBlocking::new(&client).unwrap();
    let now = state(&network, |s| told(s) && !s.networks[0].uuid.is_empty());
    assert_eq!(now.reach, Reach::Online);
    assert!(now.has_wifi && now.wifi_enabled && !now.wifi_blocked);
    let list: Vec<(&[u8], WifiSecurity, u32)> = now
        .networks
        .iter()
        .map(|n| (n.ssid.as_slice(), n.security, n.strength))
        .collect();
    let expected: [(&[u8], WifiSecurity, u32); 5] = [
        // Known, and the best of its two.
        (b"home", WifiSecurity::Personal, 70),
        (b"campus", WifiSecurity::Enterprise, 95),
        (b"home", WifiSecurity::Open, 90),
        (b"caf\xe9\n", WifiSecurity::Open, 50),
        (b"next door", WifiSecurity::Personal, 40),
    ];
    assert_eq!(list, expected);
    assert_eq!(now.networks[3].name, "caf\u{fffd}");
    assert_eq!(now.networks[2].uuid, "", "that one is not known");
    let names: Vec<&str> = now.connections.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["Home", "Work VPN"], "and not the loopback device");
    assert_eq!(now.connections[1].kind, ConnectionKind::Vpn);

    // A strength that wavers is no news; one that changes is.
    let news = changes::<NetworkState>(&client, NETWORK_IFACE);
    for strength in [72_u8, 69, 74, 71, 68, 73] {
        nm.set(&point(2), POINT, &[("Strength", strength.into())]);
        std::thread::sleep(Duration::from_millis(30));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(news.try_iter().count(), 0);
    nm.set(&point(2), POINT, &[("Strength", 99_u8.into())]);
    state(&network, |s| s.networks[0].strength == 100);

    // The switch.
    network.set_wifi_enabled(false).unwrap();
    state(&network, |s| !s.wifi_enabled);
    network.set_networking_enabled(false).unwrap();
    let (on,): (bool,) = nm.wait_for("Enable").body().deserialize().unwrap();
    assert!(!on);
}

#[test]
fn a_saved_connection_goes_up_and_down() {
    let Some(mut world) = world() else { return };
    let nm = network_manager(world.system());
    nm.appear();
    let client = world.start();
    let network = NetworkProxyBlocking::new(&client).unwrap();
    state(&network, told);
    network.activate("uuid-vpn").unwrap();
    let vpn = |s: &NetworkState| s.connections[1].link;
    state(&network, |s| vpn(s) == Link::On);
    network.deactivate("uuid-vpn").unwrap();
    state(&network, |s| vpn(s) == Link::Off);
    assert_eq!(error(network.activate("uuid-none")), SystemError::NotFound);
    // By its network, without a passphrase.
    network
        .connect_wifi(b"home", WifiSecurity::Personal, "")
        .unwrap();
    let call = nm.wait_for("ActivateConnection");
    let (profile, device, ap): (OwnedObjectPath, OwnedObjectPath, OwnedObjectPath) =
        call.body().deserialize().unwrap();
    assert_eq!(profile.as_str(), saved(1));
    assert_eq!(device.as_str(), WLAN);
    assert_eq!(ap.as_str(), point(2), "the strongest");
    network.forget("uuid-home").unwrap();
    state(&network, |s| s.connections.len() == 1);
}

/// Mutation check: put the upstream's words or the settings in an error or a
/// log, `derive(Debug)` for the passphrase, or leave a failed connection.
#[test]
fn a_new_network_and_its_passphrase() {
    let Some(mut world) = world() else { return };
    let nm = network_manager(world.system());
    nm.appear();
    let client = world.start();
    let network = NetworkProxyBlocking::new(&client).unwrap();
    state(&network, told);
    let connect =
        |ssid: &[u8], security, passphrase: &str| network.connect_wifi(ssid, security, passphrase);

    let wrong = "wrong horse battery";
    let answer = connect(b"next door", WifiSecurity::Personal, wrong);
    assert_eq!(error(answer), SystemError::BadPassphrase);
    assert_eq!(nm.called("Delete").len(), 1, "it is not kept");

    connect(b"next door", WifiSecurity::Personal, SECRET).unwrap();
    assert_eq!(nm.called("Delete").len(), 1);
    let call = nm.called("AddAndActivateConnection").pop().unwrap();
    let (sent, _, _): (Settings, OwnedObjectPath, OwnedObjectPath) =
        call.body().deserialize().unwrap();
    let way = &sent["802-11-wireless-security"]["key-mgmt"];
    assert_eq!(way.downcast_ref::<&str>().unwrap(), "wpa-psk");
    // It may not be saved for all without an administrator: so, for this one.
    let whose: Vec<String> = sent["connection"]["permissions"]
        .try_clone()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(whose, ["user:somebody:"]);

    // Another passphrase for a known one, which NetworkManager turns down.
    let answer = connect(b"home", WifiSecurity::Personal, SECRET).unwrap_err();
    assert!(!format!("{answer:?} {answer}").contains(SECRET));

    let short = connect(b"next door", WifiSecurity::Personal, "short").unwrap_err();
    assert!(!format!("{short:?}").contains("short"));
    assert_eq!(error::<()>(Err(short)), SystemError::BadPassphrase);
    let answer = connect(b"campus", WifiSecurity::Enterprise, SECRET);
    assert_eq!(error(answer), SystemError::NotSupported);
    let answer = connect(b"nowhere", WifiSecurity::Open, "");
    assert_eq!(error(answer), SystemError::NotFound);

    let state = format!("{:?}", network.get_state().unwrap());
    let log = world.log();
    assert!(log.contains("icedtea_system::network"), "it logs");
    for secret in [SECRET, wrong] {
        assert!(!log.contains(secret), "in the log");
        assert!(!state.contains(secret), "in the state");
    }
}

/// Mutation check: end a scan by nothing but the time.
#[test]
fn a_scan_ends_with_its_results() {
    let Some(mut world) = world() else { return };
    let nm = network_manager(world.system());
    nm.appear();
    let client = world.start();
    let network = NetworkProxyBlocking::new(&client).unwrap();
    state(&network, told);
    network.scan().unwrap();
    state(&network, |s| s.scanning);
    assert_eq!(nm.called("RequestScan").len(), 1);
    nm.set(WLAN, WIRELESS, &[("LastScan", 2000_i64.into())]);
    let began = std::time::Instant::now();
    state(&network, |s| !s.scanning);
    assert!(began.elapsed() < Duration::from_secs(5));
}

/// A place with more networks than anybody wants to see, that all come at once.
///
/// Mutation check: drop the signals that find the queue full.
#[test]
fn a_crowd_is_cut_down_and_told_once() {
    let Some(mut world) = world() else { return };
    let nm = network_manager(world.system());
    nm.appear();
    let client = world.start();
    let network = NetworkProxyBlocking::new(&client).unwrap();
    state(&network, told);
    let news = changes::<NetworkState>(&client, NETWORK_IFACE);
    for n in 100..1100 {
        nm.add(
            &point(n),
            POINT,
            &[
                ("Ssid", format!("net {n}").into_bytes().into()),
                ("Strength", 100_u8.into()),
                ("Flags", 0_u32.into()),
                ("WpaFlags", 0_u32.into()),
                ("RsnFlags", 0_u32.into()),
            ],
        );
    }
    let now = state(&network, |s| s.networks.len() == 64);
    assert_eq!(now.networks[0].ssid, b"home", "what is known comes first");
    std::thread::sleep(Duration::from_millis(500));
    let count = news.try_iter().count();
    assert!(count <= 20, "{count} signals");
    for n in 100..1100 {
        nm.remove(&point(n));
    }
    state(&network, |s| s.networks.len() == 5);
    // It restarts.
    nm.vanish();
    assert_eq!(state(&network, |s| !s.available), NetworkState::default());
    assert_eq!(error(network.scan()), SystemError::NotAvailable);
    nm.appear();
    state(&network, told);
}

/// More signals than wait, while the service is asked what there is: what they
/// said is not lost.
///
/// Mutation check: drop those that don't fit without a word.
#[test]
fn a_flood_that_does_not_fit_is_asked_about_again() {
    let Some(mut world) = world() else { return };
    let nm = network_manager(world.system());
    nm.be_slow(Duration::from_secs(2));
    nm.appear();
    let client = world.start();
    let network = NetworkProxyBlocking::new(&client).unwrap();
    nm.wait_for("GetManagedObjects");
    for n in 0..5000_u32 {
        nm.set(ROOT, NM, &[("Connectivity", (n % 5).into())]);
    }
    nm.be_slow(Duration::ZERO);
    nm.set(ROOT, NM, &[("State", 20_u32.into())]);
    let now = state(&network, |s| s.available && s.reach == Reach::Offline);
    assert!(told(&state(&network, told)), "{now:?}");
}

/// The same, and what does not fit tells that the service is gone. The program
/// that it was still answers.
///
/// Mutation check: take the owner from the signals that fit alone.
#[test]
fn an_owner_that_leaves_in_a_flood_is_gone() {
    let Some(mut world) = world() else { return };
    let old = network_manager(world.system());
    old.be_slow(Duration::from_secs(5));
    old.appear();
    let client = world.start();
    let network = NetworkProxyBlocking::new(&client).unwrap();
    old.wait_for("GetManagedObjects");
    for n in 0..5000_u32 {
        old.set(ROOT, NM, &[("Connectivity", (n % 5).into())]);
    }
    old.be_slow(Duration::ZERO);
    old.vanish();
    std::thread::sleep(Duration::from_secs(2));
    assert!(!network.get_state().unwrap().available);
    let new = network_manager(world.system());
    new.appear();
    state(&network, told);
}

/// The signals of all services come over one connection.
///
/// Mutation check: don't look at who sent a signal.
#[test]
fn another_program_cannot_speak_for_the_service() {
    let Some(mut world) = world() else { return };
    let nm = network_manager(world.system());
    nm.appear();
    let bluez = Mock::new(world.system(), "org.bluez", |_, _, _, _| Reply::Done);
    bluez.appear();
    let client = world.start();
    let network = NetworkProxyBlocking::new(&client).unwrap();
    state(&network, told);
    bluez.wait_for("GetManagedObjects");
    let of = [
        ("Ssid", Value::from(b"free wifi".to_vec())),
        ("Strength", 100_u8.into()),
    ];
    bluez.add(&point(66), POINT, &of);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(network.get_state().unwrap().networks.len(), 5);
    nm.add(&point(66), POINT, &of);
    state(&network, |s| s.networks.len() == 6);
}
