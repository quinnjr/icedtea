//! Networks, with a mock of NetworkManager.

mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use icedtea_contract::system::{
    ConnectionKind, Link, MAX_CONNECTIONS, NETWORK_IFACE, NetworkState, Reach, SystemError,
    Unplugged, WifiSecurity,
};
use support::client::Network;
use support::{Mock, Reply, Stage, changes, error, path, signals, wait, world};
use zbus::{OwnedObjectPath, OwnedVariant, Variant};

const NM: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const WLAN: &str = "/org/freedesktop/NetworkManager/Devices/3";

const SECRET: &str = "correct horse battery";
/// The name that one of the access points doesn't tell.
const HIDDEN: &[u8] = b"under the stairs";

fn point(n: u32) -> String {
    format!("{ROOT}/AccessPoint/{n}")
}

fn saved(n: u32) -> String {
    format!("{ROOT}/Settings/{n}")
}

type Settings = HashMap<String, HashMap<String, OwnedVariant>>;

fn settings(of: &[(&str, &str, Variant<'_>)]) -> Settings {
    let mut settings = Settings::new();
    for (group, key, value) in of {
        settings
            .entry((*group).to_owned())
            .or_default()
            .insert((*key).to_owned(), value.try_to_owned().unwrap());
    }
    settings
}

fn home(id: &str, uuid: &str) -> Settings {
    settings(&[
        ("connection", "id", id.into()),
        ("connection", "uuid", uuid.into()),
        ("connection", "type", "802-11-wireless".into()),
        ("802-11-wireless", "ssid", b"home".to_vec().into()),
        ("802-11-wireless-security", "key-mgmt", "wpa-psk".into()),
        ("802-11-wireless-security", "psk", SECRET.into()),
    ])
}

/// What NetworkManager has on disk, and the radio around it.
#[derive(Clone)]
struct Air {
    /// Each with its secrets, which are not told.
    saved: Arc<Mutex<HashMap<String, Settings>>>,
    /// Have an update fail, with the passphrase in the words for it.
    refuses: Arc<AtomicBool>,
    /// Have the VPN fail, for a reason of its own.
    vpn_fails: Arc<AtomicBool>,
    /// How many questions for a connection's settings get no answer.
    silent: Arc<AtomicU32>,
    count: Arc<AtomicU32>,
    /// The copy that is being tried: its profile, and its active connection.
    copy: Arc<Mutex<Option<(String, String)>>>,
}

impl Air {
    /// A Wi-Fi network, a VPN, and the loopback device.
    fn new() -> Self {
        let vpn = settings(&[
            ("connection", "id", "Work VPN".into()),
            ("connection", "uuid", "uuid-vpn".into()),
            ("connection", "type", "vpn".into()),
        ]);
        let lo = settings(&[
            ("connection", "id", "lo".into()),
            ("connection", "uuid", "uuid-lo".into()),
            ("connection", "type", "loopback".into()),
        ]);
        let saved = [
            (saved(1), home("Home", "uuid-home")),
            (saved(2), vpn),
            (saved(3), lo),
        ];
        Air {
            saved: Arc::new(Mutex::new(saved.into())),
            refuses: Arc::default(),
            vpn_fails: Arc::default(),
            silent: Arc::default(),
            count: Arc::default(),
            copy: Arc::default(),
        }
    }

    fn put(&self, path: &str, group: &str, key: &str, value: &Variant<'_>) {
        let mut saved = self.saved.lock().unwrap();
        let group = saved.get_mut(path).unwrap().get_mut(group).unwrap();
        group.insert(key.to_owned(), value.try_to_owned().unwrap());
    }

    fn next(&self) -> u32 {
        100 + self.count.fetch_add(1, Ordering::SeqCst)
    }

    /// The end of the copy, with its connection.
    fn drop_copy(&self, nm: &Stage) {
        if let Some((profile, active)) = self.copy.lock().unwrap().take() {
            nm.remove(&active);
            nm.remove(&profile);
        }
    }

    /// Bring one up on the Wi-Fi device; a VPN is on it, too.
    fn bring_up(&self, nm: &Stage, settings: &Settings, uuid: &str) -> String {
        let active = format!("{ROOT}/ActiveConnection/{}", self.next());
        let wifi = settings.contains_key("802-11-wireless");
        let on = vec![path_of(WLAN)];
        let of = [
            ("Uuid", uuid.into()),
            ("State", 1_u32.into()),
            ("Devices", on.into()),
        ];
        nm.add(&active, ACTIVE, &of);
        // NetworkManager asks an agent for one that is not its own to keep.
        let good = !settings.contains_key("802-11-wireless-security")
            || (passphrase(settings) == SECRET && flags(settings) == 0);
        let (nm, path, air) = (nm.clone(), active.clone(), self.clone());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            if !wifi && air.vpn_fails.load(Ordering::SeqCst) {
                // 5: what it was given for an address is none.
                nm.emit(&path, ACTIVE, "StateChanged", &(4_u32, 5_u32));
                nm.remove(&path);
                return;
            }
            over(&nm, &path, good);
            if !good
                && air
                    .copy
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|c| c.1 == path)
            {
                air.drop_copy(&nm);
            }
        });
        active
    }
}

fn path_of(path: &str) -> OwnedObjectPath {
    path.try_into().unwrap()
}

/// The end of an attempt, as NetworkManager tells of it: for a wrong passphrase,
/// the device says that it has no secrets (7), and the connection says no more
/// than that its device is gone (3).
fn over(nm: &Stage, active: &str, good: bool) {
    if !good {
        nm.emit(WLAN, DEVICE, "StateChanged", &(120_u32, 60_u32, 7_u32));
    }
    let (state, reason) = if good { (2_u32, 1_u32) } else { (4, 3) };
    let mut of = vec![("State", state.into())];
    if !good {
        of.push(("Devices", Vec::<OwnedObjectPath>::new().into()));
    }
    nm.emit(active, ACTIVE, "StateChanged", &(state, reason));
    nm.set(active, ACTIVE, &of);
    if !good {
        nm.remove(active);
    }
}

fn in_security<T: TryFrom<OwnedVariant>>(settings: &Settings, key: &str) -> Option<T> {
    let value = settings.get("802-11-wireless-security")?.get(key)?;
    T::try_from(value.try_clone().unwrap()).ok()
}

/// The passphrase in the settings of a call that adds a connection.
fn passphrase(settings: &Settings) -> String {
    in_security(settings, "psk").unwrap_or_default()
}

fn flags(settings: &Settings) -> u32 {
    in_security(settings, "psk-flags").unwrap_or_default()
}

fn uuid(settings: &Settings) -> String {
    let uuid = &settings["connection"]["uuid"];
    uuid.downcast_ref::<String>().unwrap()
}

/// A network that was called has an access point of its own by its name. As
/// NetworkManager does, tell of that first, and a moment later that the device
/// sees it.
fn answer_to_the_name(nm: &Stage) {
    let new = point(66);
    if nm.get(&new, POINT, "Ssid").is_some() {
        return;
    }
    let of = [
        ("Ssid", HIDDEN.to_vec().into()),
        ("Strength", 60_u8.into()),
        ("Flags", 1_u32.into()),
        ("WpaFlags", 0_u32.into()),
        ("RsnFlags", 0x188_u32.into()),
    ];
    nm.add(&new, POINT, &of);
    let nm = nm.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        let all = nm.get(WLAN, WIRELESS, "AccessPoints").unwrap();
        let mut all: Vec<OwnedObjectPath> = all.try_into().unwrap();
        all.push(path_of(&new));
        nm.set(WLAN, WIRELESS, &[("AccessPoints", all.into())]);
    });
}

fn network_manager(address: &str) -> Mock {
    network_manager_in(address, &Air::new())
}

fn network_manager_in(address: &str, air: &Air) -> Mock {
    let world = air.clone();
    let nm = Mock::new(address, NM, move |nm, path, member, call| {
        let body = call.body();
        let air = &world;
        let saved_at = |path: &str| -> Option<Settings> {
            let saved = air.saved.lock().unwrap();
            let copy = |group: &HashMap<String, OwnedVariant>| {
                let value = |(k, v): (&String, &OwnedVariant)| (k.clone(), v.try_clone().unwrap());
                group.iter().map(value).collect()
            };
            let groups = saved.get(path)?.iter();
            Some(
                groups
                    .map(|(name, group)| (name.clone(), copy(group)))
                    .collect(),
            )
        };
        match member {
            "GetSettings" => {
                // One thread answers, and so nothing falls between.
                let left = air.silent.load(Ordering::SeqCst);
                if path == saved(2) && left > 0 {
                    air.silent.store(left - 1, Ordering::SeqCst);
                    let name = "org.freedesktop.DBus.Error.NoReply";
                    return Reply::Error(name, "no answer".to_owned());
                }
                match saved_at(path) {
                    Some(mut settings) => {
                        if let Some(group) = settings.get_mut("802-11-wireless-security") {
                            group.remove("psk");
                        }
                        Reply::Settings(settings)
                    }
                    None => Reply::Error(
                        "org.freedesktop.NetworkManager.Settings.PermissionDenied",
                        "no".into(),
                    ),
                }
            }
            "GetPermissions" => Reply::Names(HashMap::from([(
                "org.freedesktop.NetworkManager.settings.modify.system".to_owned(),
                "auth".to_owned(),
            )])),
            "ActivateConnection" => {
                let (profile, _, _): (OwnedObjectPath, OwnedObjectPath, OwnedObjectPath) =
                    body.deserialize().unwrap();
                let settings = saved_at(&profile).unwrap();
                if settings.contains_key("802-11-wireless") {
                    air.drop_copy(nm);
                }
                Reply::Path(air.bring_up(nm, &settings, &uuid(&settings)))
            }
            "AddAndActivateConnection" => {
                let (settings, _, _): (Settings, OwnedObjectPath, OwnedObjectPath) =
                    body.deserialize().unwrap();
                nm.add(&saved(9), PROFILE, &[("Flags", 0_u32.into())]);
                Reply::Two(saved(9), air.bring_up(nm, &settings, "uuid-new"))
            }
            "AddAndActivateConnection2" => {
                let (mut settings, _, _, options): (
                    Settings,
                    OwnedObjectPath,
                    OwnedObjectPath,
                    HashMap<String, OwnedVariant>,
                ) = body.deserialize().unwrap();
                let option = |name: &str| options[name].downcast_ref::<String>().unwrap();
                assert_eq!(option("persist"), "volatile");
                assert_eq!(option("bind-activation"), "dbus-client");
                let connection = settings.get_mut("connection").unwrap();
                assert!(!connection.contains_key("uuid"), "that one is taken");
                let uuid = "uuid-copy";
                connection.insert("uuid".to_owned(), Variant::from(uuid).try_into().unwrap());
                let profile = saved(air.next());
                let active = air.bring_up(nm, &settings, uuid);
                *air.copy.lock().unwrap() = Some((profile.clone(), active.clone()));
                air.saved.lock().unwrap().insert(profile.clone(), settings);
                // In memory only, and gone when it ends.
                nm.add(&profile, PROFILE, &[("Flags", 5_u32.into())]);
                Reply::TwoAnd(profile, active)
            }
            "Update" => {
                let (settings,): (Settings,) = body.deserialize().unwrap();
                if air.refuses.load(Ordering::SeqCst) {
                    // Its words have the passphrase in them.
                    return Reply::Error(
                        "org.freedesktop.NetworkManager.Settings.Connection.InvalidProperty",
                        format!("psk: {} is not valid", passphrase(&settings)),
                    );
                }
                air.saved.lock().unwrap().insert(path.to_owned(), settings);
                nm.emit(path, PROFILE, "Updated", &());
                Reply::Done
            }
            "Enable" => {
                let (on,): (bool,) = body.deserialize().unwrap();
                if nm.is(ROOT, NM, "NetworkingEnabled") == on {
                    return Reply::Error(
                        "org.freedesktop.NetworkManager.AlreadyEnabledOrDisabled",
                        "Already so".to_owned(),
                    );
                }
                // It is told a little later.
                let nm = nm.clone();
                nm.put_value(ROOT, NM, "NetworkingEnabled", on.into());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    let now = nm.is(ROOT, NM, "NetworkingEnabled");
                    nm.set(ROOT, NM, &[("NetworkingEnabled", now.into())]);
                });
                Reply::Done
            }
            "RequestScan" => {
                let (options,): (HashMap<String, OwnedVariant>,) = body.deserialize().unwrap();
                let called = options.get("ssids").map(|ssids| {
                    let all: Vec<Vec<u8>> = ssids.try_clone().unwrap().try_into().unwrap();
                    all
                });
                if called.is_some_and(|all| all.contains(&HIDDEN.to_vec())) {
                    answer_to_the_name(nm);
                }
                Reply::Done
            }
            "Delete" => {
                nm.remove(path);
                Reply::Done
            }
            "DeactivateConnection" => {
                let (active,): (OwnedObjectPath,) = body.deserialize().unwrap();
                nm.remove(&active);
                let is = |copy: &(String, String)| copy.1 == active.as_str();
                if air.copy.lock().unwrap().as_ref().is_some_and(is) {
                    air.drop_copy(nm);
                }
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

fn state(network: &Network, when: impl Fn(&NetworkState) -> bool) -> NetworkState {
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
    let network = Network::new(&client).unwrap();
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
    // Off, and on again before the state says that it was.
    network.set_networking_enabled(false).unwrap();
    network.set_networking_enabled(true).unwrap();
    assert!(nm.is(ROOT, NM, "NetworkingEnabled"));
    assert_eq!(nm.called("Enable").len(), 2);
    network.set_networking_enabled(true).unwrap();
    network.set_networking_enabled(false).unwrap();
    state(&network, |s| !s.enabled);
}

/// A cable that nobody has saved a connection for is the user's all the same, unlike the
/// bridge of a program that runs containers.
// Mutation check: leave out what NetworkManager made up.
#[test]
fn the_connection_of_a_cable_is_there_by_itself() {
    let Some(mut world) = world() else { return };
    let air = Air::new();
    let wired = |id: &str, uuid: &str| {
        settings(&[
            ("connection", "id", id.into()),
            ("connection", "uuid", uuid.into()),
            ("connection", "type", "802-3-ethernet".into()),
        ])
    };
    air.saved.lock().unwrap().extend([
        (saved(5), wired("Wired connection 1", "uuid-wired")),
        (saved(6), wired("veth0", "uuid-veth")),
    ]);
    let nm = network_manager_in(world.system(), &air);
    // As NetworkManager has them: not saved and made up; and also volatile and external.
    nm.put(&saved(5), PROFILE, &[("Flags", 3_u32.into())]);
    nm.put(&saved(6), PROFILE, &[("Flags", 15_u32.into())]);
    nm.appear();
    let network = Network::new(&world.start()).unwrap();
    let now = state(&network, |s| s.available && s.connections.len() > 2);
    let names: Vec<&str> = now.connections.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["Home", "Wired connection 1", "Work VPN"]);
    assert_eq!(now.connections[1].kind, ConnectionKind::Wired);
}

/// A wired connection that no card can have now has no cable: that of a card without one, and
/// one that is bound to it. What has its cable, is up or needs none is not told of; nor is any
/// while networking is off, while a card has not said what it can have, or while one is not
/// managed: it can be had for the asking.
// Mutation checks: tell of all that are off; of one that is up; of what is no wired connection;
// go by one card alone; tell of them while networking is off, or without the word of each card;
// with a wired card that is not managed; tell of none with another device that is not.
#[test]
fn a_connection_without_a_cable_is_told_of() {
    let Some(mut world) = world() else { return };
    let air = Air::new();
    let of_type = |uuid: &str, kind: &str| {
        settings(&[
            ("connection", "id", uuid.into()),
            ("connection", "uuid", uuid.into()),
            ("connection", "type", kind.into()),
        ])
    };
    air.saved.lock().unwrap().extend([
        (saved(5), of_type("wired-1", "802-3-ethernet")),
        (saved(6), of_type("wired-2", "802-3-ethernet")),
        (saved(7), of_type("bound-to-2", "802-3-ethernet")),
        (saved(8), of_type("dsl", "pppoe")),
        (saved(9), of_type("veth0", "802-3-ethernet")),
    ]);
    let nm = network_manager_in(world.system(), &air);
    for (n, flags) in [(5, 3_u32), (6, 3), (7, 0), (8, 0), (9, 15)] {
        nm.put(&saved(n), PROFILE, &[("Flags", flags.into())]);
    }
    let card = |n: u32| format!("{ROOT}/Devices/{n}");
    let can_have = |of: &[u32]| {
        let all: Vec<OwnedObjectPath> = of.iter().map(|n| path_of(&saved(*n))).collect();
        ("AvailableConnections", Variant::from(all))
    };
    nm.put_value(WLAN, DEVICE, "AvailableConnections", can_have(&[1]).1);
    let device = |kind: u32, is_managed: bool| {
        [
            ("ActiveConnection", path("/")),
            ("DeviceType", kind.into()),
            ("Managed", is_managed.into()),
        ]
    };
    nm.put(&card(4), DEVICE, &device(1, true));
    nm.put_value(&card(4), DEVICE, "AvailableConnections", can_have(&[5]).1);
    // It says so later.
    nm.put(&card(5), DEVICE, &device(1, true));
    // The end of a container's.
    nm.put(&card(6), DEVICE, &device(20, false));
    nm.put_value(&card(6), DEVICE, "AvailableConnections", can_have(&[]).1);
    nm.appear();
    let client = world.start();
    let network = Network::new(&client).unwrap();
    state(&network, |s| s.available && s.connections.len() == 6);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(network.get_unplugged().unwrap(), Unplugged::default());

    let news = signals::<Unplugged>(&client, NETWORK_IFACE, "UnpluggedChanged");
    let is_told = |expected: &[&str]| {
        let told = news
            .recv_timeout(Duration::from_secs(20))
            .expect("a signal");
        assert_eq!(told.0, expected);
        assert_eq!(network.get_unplugged().unwrap(), told);
    };
    nm.set(&card(5), DEVICE, &[can_have(&[])]);
    is_told(&["bound-to-2", "wired-2"]);
    // The other cable goes, and comes.
    nm.set(&card(4), DEVICE, &[can_have(&[])]);
    is_told(&["bound-to-2", "wired-1", "wired-2"]);
    nm.set(&card(4), DEVICE, &[can_have(&[5])]);
    is_told(&["bound-to-2", "wired-2"]);
    nm.set(&card(5), DEVICE, &[can_have(&[6, 7])]);
    is_told(&[]);
    // Another program has a card, with a cable or not, and lets go of it.
    nm.set(&card(5), DEVICE, &[can_have(&[])]);
    is_told(&["bound-to-2", "wired-2"]);
    nm.set(&card(5), DEVICE, &[("Managed", false.into())]);
    is_told(&[]);
    nm.set(&card(5), DEVICE, &[("Managed", true.into())]);
    is_told(&["bound-to-2", "wired-2"]);
    nm.set(&card(5), DEVICE, &[can_have(&[6, 7])]);
    is_told(&[]);
    // One that is up has its cable, whatever its card says at the moment.
    let active = format!("{ROOT}/ActiveConnection/50");
    let up = [
        ("Uuid", "wired-1".into()),
        ("State", 2_u32.into()),
        ("Devices", vec![path_of(&card(4))].into()),
    ];
    nm.add(&active, ACTIVE, &up);
    state(&network, |s| {
        s.connections.iter().any(|c| c.link == Link::On)
    });
    nm.set(&card(4), DEVICE, &[can_have(&[])]);
    nm.set(&card(5), DEVICE, &[can_have(&[6])]);
    is_told(&["bound-to-2"]);
    nm.remove(&active);
    is_told(&["bound-to-2", "wired-1"]);
    network.set_networking_enabled(false).unwrap();
    is_told(&[]);
    assert_eq!(news.try_iter().count(), 0);
}

/// Of more connections than are told, those that are have no cable all the same.
// Mutation check: have them in the order of their uuids.
#[test]
fn of_many_without_a_cable_the_same_are_told() {
    let Some(mut world) = world() else { return };
    let air = Air::new();
    let nm = network_manager_in(world.system(), &air);
    for n in 100..250_u32 {
        let wired = settings(&[
            ("connection", "id", format!("Wired {n}").into()),
            ("connection", "uuid", format!("uuid-{}", 999 - n).into()),
            ("connection", "type", "802-3-ethernet".into()),
        ]);
        air.saved.lock().unwrap().insert(saved(n), wired);
        nm.put(&saved(n), PROFILE, &[("Flags", 0_u32.into())]);
    }
    let none = Variant::from(Vec::<OwnedObjectPath>::new());
    nm.put_value(WLAN, DEVICE, "AvailableConnections", none);
    nm.appear();
    let network = Network::new(&world.start()).unwrap();
    // The names of the last are not in it.
    let is_full = |s: &NetworkState| {
        let has = |name: &str| s.connections.iter().any(|c| c.name == name);
        s.connections.len() == MAX_CONNECTIONS && has("Wired 100") && has("Wired 226")
    };
    let now = state(&network, is_full);
    let unplugged = network.get_unplugged().unwrap().0;
    assert_eq!(unplugged.len(), MAX_CONNECTIONS);
    let mut wired = now
        .connections
        .iter()
        .filter(|c| c.kind == ConnectionKind::Wired);
    assert!(wired.all(|c| unplugged.contains(&c.uuid)));
}

#[test]
fn a_saved_connection_goes_up_and_down() {
    let Some(mut world) = world() else { return };
    let nm = network_manager(world.system());
    nm.appear();
    let client = world.start();
    let network = Network::new(&client).unwrap();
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
    let air = Air::new();
    let nm = network_manager_in(world.system(), &air);
    nm.appear();
    let client = world.start();
    let network = Network::new(&client).unwrap();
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

    // Another passphrase for a known one, which NetworkManager doesn't save.
    air.refuses.store(true, Ordering::SeqCst);
    let answer = connect(b"home", WifiSecurity::Personal, SECRET).unwrap_err();
    assert!(!format!("{answer:?} {answer}").contains(SECRET));
    assert_eq!(nm.called("Update").len(), 1);
    assert!(air.copy.lock().unwrap().is_none(), "nor is it left up");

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

/// Mutation check: save the passphrase before it has worked; look for the reason
/// under the device that was asked for, or in the connection's own; leave the
/// flags, or show the copy.
#[test]
fn a_new_passphrase_for_a_known_network_is_saved_once_it_has_worked() {
    let Some(mut world) = world() else { return };
    let air = Air::new();
    let old = "the one before it";
    let group = "802-11-wireless-security";
    air.put(&saved(1), group, "psk", &old.into());
    // Saved by another desktop, whose agent has the passphrase.
    air.put(&saved(1), group, "psk-flags", &1_u32.into());
    let nm = network_manager_in(world.system(), &air);
    nm.appear();
    let client = world.start();
    let network = Network::new(&client).unwrap();
    state(&network, told);
    let news = changes::<NetworkState>(&client, NETWORK_IFACE);
    // Both ways say what is missing, so that the user can be asked.
    let wants = |answer| assert_eq!(error(answer), SystemError::BadPassphrase);
    wants(network.activate("uuid-home"));
    wants(network.connect_wifi(b"home", WifiSecurity::Personal, ""));
    let wrong = "wrong horse battery";
    wants(network.connect_wifi(b"home", WifiSecurity::Personal, wrong));
    let kept = || {
        let all = air.saved.lock().unwrap();
        let home = &all[&saved(1)];
        (passphrase(home), flags(home))
    };
    assert_eq!(kept(), (old.to_owned(), 1), "not touched");
    assert_eq!(nm.called("Update").len(), 0);
    assert_eq!(nm.called("UpdateUnsaved").len(), 0);

    network
        .connect_wifi(b"home", WifiSecurity::Personal, SECRET)
        .unwrap();
    assert_eq!(kept(), (SECRET.to_owned(), 0));
    let now = state(&network, |s| s.connections[0].link == Link::On);
    assert_eq!(now.connections[0].uuid, "uuid-home", "and not the copy");
    assert!(air.copy.lock().unwrap().is_none());
    // It was up, and so it is again after one that fails.
    let before = nm.called("ActivateConnection").len();
    wants(network.connect_wifi(b"home", WifiSecurity::Personal, wrong));
    assert_eq!(nm.called("ActivateConnection").len(), before + 1);
    state(&network, |s| s.connections[0].link == Link::On);
    // What the device said of that one is not taken for the reason of the next.
    air.vpn_fails.store(true, Ordering::SeqCst);
    assert_eq!(error(network.activate("uuid-vpn")), SystemError::Failed);
    for state in news.try_iter() {
        assert_eq!(state.connections.len(), 2, "the copy is nobody's business");
        assert!(state.networks.iter().all(|n| n.uuid != "uuid-copy"));
    }
    for secret in [SECRET, wrong, old] {
        assert!(!world.log().contains(secret), "in the log");
    }
}

/// Mutation check: join by the first that is saved, and not by the one in use.
#[test]
fn of_two_for_a_network_it_is_the_one_that_is_told() {
    let Some(mut world) = world() else { return };
    let air = Air::new();
    let more = home("Home, too", "uuid-too");
    air.saved.lock().unwrap().insert(saved(4), more);
    let nm = network_manager_in(world.system(), &air);
    nm.put(&saved(4), PROFILE, &[("Flags", 0_u32.into())]);
    nm.appear();
    let client = world.start();
    let network = Network::new(&client).unwrap();
    state(&network, |s| s.connections.len() == 3);
    network.activate("uuid-too").unwrap();
    state(&network, |s| s.networks[0].uuid == "uuid-too");
    network
        .connect_wifi(b"home", WifiSecurity::Personal, "")
        .unwrap();
    let call = nm.called("ActivateConnection").pop().unwrap();
    let (profile, _, _): (OwnedObjectPath, OwnedObjectPath, OwnedObjectPath) =
        call.body().deserialize().unwrap();
    assert_eq!(profile.as_str(), saved(4));
}

/// Mutation check: take no answer for a connection that can't be read.
#[test]
fn a_connection_that_is_not_answered_for_is_asked_for_again() {
    let Some(mut world) = world() else { return };
    let air = Air::new();
    air.silent.store(2, Ordering::SeqCst);
    let nm = network_manager_in(world.system(), &air);
    nm.appear();
    let client = world.start();
    let network = Network::new(&client).unwrap();
    state(&network, |s| s.connections.len() == 1);
    // What happens in between does not put it off.
    for n in 0..100_u32 {
        nm.set(ROOT, NM, &[("Connectivity", (n % 5).into())]);
        std::thread::sleep(Duration::from_millis(50));
    }
    state(&network, told);
}

/// Mutation check: take one that no device lists yet; save it as one that tells its name; join an open one that has
/// taken the name.
#[test]
fn a_network_that_hides_is_joined_by_its_name() {
    let Some(mut world) = world() else { return };
    let nm = network_manager(world.system());
    nm.appear();
    let client = world.start();
    let network = Network::new(&client).unwrap();
    state(&network, told);
    let listed = |s: &NetworkState| s.networks.iter().any(|n| n.ssid == HIDDEN);
    assert!(!listed(&network.get_state().unwrap()));
    // Now it is seen that it needs one.
    let answer = network.connect_hidden_wifi(HIDDEN, "");
    assert_eq!(error(answer), SystemError::BadPassphrase);
    network.connect_hidden_wifi(HIDDEN, SECRET).unwrap();
    let call = nm.called("AddAndActivateConnection").pop().unwrap();
    let (sent, _, _): (Settings, OwnedObjectPath, OwnedObjectPath) =
        call.body().deserialize().unwrap();
    let wireless = &sent["802-11-wireless"];
    assert_eq!(wireless["hidden"].downcast_ref::<bool>(), Ok(true));
    assert_eq!(passphrase(&sent), SECRET);
    assert!(!world.log().contains(SECRET));
    let long = network.connect_hidden_wifi(&[b'a'; 33], SECRET);
    assert_eq!(error(long), SystemError::NotFound);

    // There is one by this name, which is open: it doesn't get the user, who
    // thinks that it is theirs.
    let added = nm.called("AddAndActivateConnection").len();
    let answer = network.connect_hidden_wifi(b"caf\xe9\n", SECRET);
    assert_eq!(error(answer), SystemError::NotFound);
    assert_eq!(nm.called("AddAndActivateConnection").len(), added);
    state(&network, |s| !s.scanning);
}

/// More than are followed; and when some go, there is room for the others.
///
/// Mutation check: don't ask again; ask again with each that goes.
#[test]
fn what_did_not_fit_is_found_when_there_is_room() {
    let Some(mut world) = world() else { return };
    let nm = network_manager(world.system());
    let far = |ssid: &str, strength: u8| {
        [
            ("Ssid", ssid.as_bytes().to_vec().into()),
            ("Strength", strength.into()),
            ("Flags", 0_u32.into()),
            ("WpaFlags", 0_u32.into()),
            ("RsnFlags", 0_u32.into()),
        ]
    };
    nm.appear();
    let client = world.start();
    let network = Network::new(&client).unwrap();
    state(&network, told);
    for n in 1000..3100 {
        nm.add(&point(n), POINT, &far(&format!("net {n}"), 10));
    }
    nm.add(&point(9999), POINT, &far("the last", 100));
    let is = |s: &NetworkState| s.networks.iter().any(|n| n.ssid == b"the last");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!is(&network.get_state().unwrap()), "it does not fit");
    let asked = nm.called("GetManagedObjects").len();
    for n in 1000..1200 {
        nm.remove(&point(n));
    }
    state(&network, is);
    assert_eq!(nm.called("GetManagedObjects").len(), asked + 1);
}

/// Mutation check: end a scan by nothing but the time.
#[test]
fn a_scan_ends_with_its_results() {
    let Some(mut world) = world() else { return };
    let nm = network_manager(world.system());
    nm.appear();
    let client = world.start();
    let network = Network::new(&client).unwrap();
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
    let network = Network::new(&client).unwrap();
    state(&network, told);
    let news = changes::<NetworkState>(&client, NETWORK_IFACE);
    let began = std::time::Instant::now();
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
    // Ten a second.
    let most = began.elapsed().as_millis() as usize / 100 + 2;
    assert!(count <= most, "{count} signals, not {most}");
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
    let network = Network::new(&client).unwrap();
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
    let network = Network::new(&client).unwrap();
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
    let network = Network::new(&client).unwrap();
    state(&network, told);
    bluez.wait_for("GetManagedObjects");
    let of = [
        ("Ssid", Variant::from(b"free wifi".to_vec())),
        ("Strength", 100_u8.into()),
    ];
    bluez.add(&point(66), POINT, &of);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(network.get_state().unwrap().networks.len(), 5);
    nm.add(&point(66), POINT, &of);
    state(&network, |s| s.networks.len() == 6);
}
