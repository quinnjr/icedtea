//! Network, by NetworkManager (1.42 and later: that of Debian 12).
//!
//! What it publishes is worked out by [`state`], a function of the mirror and
//! the saved connections. NetworkManager's settings never tell a secret by
//! themselves, and we never ask for one.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use async_io::Timer;
use futures_util::future::join3;
use icedtea_contract::system::{
    Connection as Saved, ConnectionKind, Link, NetworkState, Reach, SystemError, WifiNetwork,
    WifiSecurity, readable,
};
use zbus::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use crate::daemon::PACE;
use crate::fail::{Fail, fail};
use crate::service::{Ask, Dict, Door, Secret};
use crate::task::{Flag, or, within};
use crate::upstream::{ASK, Layout, Mirror, Recent, Spec, Upstream, bytes};

const MANAGER: &str = "org.freedesktop.NetworkManager";
const ROOT: &str = "/org/freedesktop/NetworkManager";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";

static SPEC: Spec = Spec {
    name: MANAGER,
    layout: Layout::Managed("/org/freedesktop"),
    watched: &[
        (
            MANAGER,
            &[
                "State",
                "Connectivity",
                "NetworkingEnabled",
                "WirelessEnabled",
                "WirelessHardwareEnabled",
                "PrimaryConnection",
            ],
        ),
        (DEVICE, &["ActiveConnection"]),
        (WIRELESS, &["AccessPoints", "ActiveAccessPoint", "LastScan"]),
        (
            POINT,
            &["Ssid", "Strength", "Flags", "WpaFlags", "RsnFlags"],
        ),
        (ACTIVE, &["Uuid", "State"]),
        (PROFILE, &["Flags"]),
    ],
    signals: &[
        (ACTIVE, "StateChanged"),
        (DEVICE, "StateChanged"),
        (PROFILE, "Updated"),
    ],
    start: false,
};

/// How long NetworkManager may take to get a connection up. A VPN or a slow
/// DHCP server takes its time.
const CONNECT: Duration = Duration::from_secs(60);
/// A scan takes a few seconds; after this it is over, whatever we heard.
const SCAN: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Scan,
    ConnectWifi {
        ssid: Vec<u8>,
        security: WifiSecurity,
        passphrase: Secret,
    },
    Activate(String),
    Deactivate(String),
    Forget(String),
    SetWifi(bool),
    SetNetworking(bool),
}

/// What we know of a saved connection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Profile {
    uuid: String,
    name: String,
    kind: ConnectionKind,
    ssid: Vec<u8>,
    security: WifiSecurity,
}

type Settings = HashMap<String, HashMap<String, OwnedValue>>;
type Profiles = BTreeMap<String, Profile>;

/// Read one. `None` for one that is not the user's to choose: the loopback
/// device, a computer's own hotspot.
fn profile(settings: &Settings) -> Option<Profile> {
    let text = |group: &str, key: &str| {
        let value = settings.get(group)?.get(key)?;
        value.downcast_ref::<&str>().ok()
    };
    let kind = match text("connection", "type")? {
        "802-11-wireless" => ConnectionKind::Wifi,
        "802-3-ethernet" | "pppoe" => ConnectionKind::Wired,
        "gsm" | "cdma" | "bluetooth" => ConnectionKind::Mobile,
        "vpn" | "wireguard" => ConnectionKind::Vpn,
        "loopback" => return None,
        _ => ConnectionKind::Other,
    };
    if text("802-11-wireless", "mode").is_some_and(|mode| mode != "infrastructure") {
        return None;
    }
    let ssid = settings
        .get("802-11-wireless")
        .and_then(|group| group.get("ssid"))
        .map(|value| bytes(value))
        .unwrap_or_default();
    let security = match text("802-11-wireless-security", "key-mgmt") {
        None if settings.contains_key("802-11-wireless-security") => WifiSecurity::Wep,
        None => WifiSecurity::Open,
        Some("none") => WifiSecurity::Wep,
        Some("owe") => WifiSecurity::Enhanced,
        Some("wpa-psk" | "sae") => WifiSecurity::Personal,
        Some(_) => WifiSecurity::Enterprise,
    };
    Some(Profile {
        uuid: text("connection", "uuid")?.to_owned(),
        name: readable(text("connection", "id").unwrap_or_default()),
        kind,
        ssid,
        security,
    })
}

/// `NM80211ApSecurityFlags`: the ways to get the keys.
const PSK: u32 = 0x100;
const EAP: u32 = 0x200;
const SAE: u32 = 0x400;
const OWE: u32 = 0x800;
const OWE_TRANSITION: u32 = 0x1000;

fn security(flags: u32, wpa: u32, rsn: u32) -> WifiSecurity {
    let ways = wpa | rsn;
    if ways & (PSK | SAE) != 0 {
        WifiSecurity::Personal
    } else if ways & EAP != 0 {
        WifiSecurity::Enterprise
    } else if ways & OWE != 0 {
        WifiSecurity::Enhanced
    } else if ways & !OWE_TRANSITION != 0 {
        // Some way of a later day: not one that a passphrase opens.
        WifiSecurity::Enterprise
    } else if flags & 1 != 0 {
        WifiSecurity::Wep
    } else {
        WifiSecurity::Open
    }
}

fn point_security(mirror: &Mirror, point: &str) -> WifiSecurity {
    let flags = |name| mirror.get::<u32>(point, POINT, name).unwrap_or(0);
    security(flags("Flags"), flags("WpaFlags"), flags("RsnFlags"))
}

/// `NMActiveConnectionState`.
fn link(state: Option<u32>) -> Link {
    match state {
        Some(1) => Link::Connecting,
        Some(2) => Link::On,
        _ => Link::Off,
    }
}

/// `NMState` and `NMConnectivityState`.
fn reach(state: u32, connectivity: u32) -> Reach {
    match (state, connectivity) {
        (50.., 2) => Reach::Portal,
        (70.., 3) | (50..70, _) => Reach::Limited,
        (70.., _) => Reach::Online,
        (40, _) => Reach::Connecting,
        _ => Reach::Offline,
    }
}

/// A strength in steps of 5, that stays where it was as long as it is near: it
/// is never the same twice, and nobody can see the difference.
fn steady(now: u32, before: Option<u32>) -> u32 {
    let now = now.min(100);
    match before {
        Some(before) if now.abs_diff(before) < 8 => before,
        _ => (now + 2) / 5 * 5,
    }
}

fn state(
    mirror: &Mirror,
    profiles: &Profiles,
    scanning: bool,
    last: &NetworkState,
) -> NetworkState {
    let flag = |name| mirror.get::<bool>(ROOT, MANAGER, name).unwrap_or(false);
    let number = |name| mirror.get::<u32>(ROOT, MANAGER, name).unwrap_or(0);

    let mut links: HashMap<&str, Link> = HashMap::new();
    for path in mirror.paths(ACTIVE) {
        let now = link(mirror.get(path, ACTIVE, "State"));
        let kept = links.entry(mirror.text(path, ACTIVE, "Uuid")).or_default();
        if rank(now) < rank(*kept) {
            *kept = now;
        }
    }
    let link_of = |uuid: &str| links.get(uuid).copied().unwrap_or_default();

    // The access points in use, and how far each is.
    let mut in_use: HashMap<String, Link> = HashMap::new();
    for device in mirror.paths(WIRELESS) {
        let point = mirror.object(device, WIRELESS, "ActiveAccessPoint");
        let active = mirror.object(device, DEVICE, "ActiveConnection");
        if let (Some(point), Some(active)) = (point, active) {
            in_use.insert(point, link(mirror.get(&active, ACTIVE, "State")));
        }
    }

    let mut networks: BTreeMap<(Vec<u8>, u8), WifiNetwork> = BTreeMap::new();
    for point in mirror.paths(POINT) {
        let ssid = mirror.bytes(point, POINT, "Ssid");
        // One that hides its name, in either of the two ways.
        if ssid.iter().all(|b| *b == 0) {
            continue;
        }
        let security = point_security(mirror, point);
        let strength = u32::from(mirror.get::<u8>(point, POINT, "Strength").unwrap_or(0));
        let link = in_use.get(point).copied().unwrap_or_default();
        let network = networks
            .entry((ssid.clone(), security as u8))
            .or_insert_with(|| WifiNetwork {
                name: readable(&String::from_utf8_lossy(&ssid)),
                uuid: profiles
                    .values()
                    .filter(|p| p.ssid == ssid && p.security == security)
                    // Of several, the one in use.
                    .min_by_key(|p| rank(link_of(&p.uuid)))
                    .map(|p| p.uuid.clone())
                    .unwrap_or_default(),
                ssid,
                security,
                ..WifiNetwork::default()
            });
        let (new, old) = (rank(link), rank(network.link));
        if new < old || (new == old && strength > network.strength) {
            network.link = link;
            network.strength = strength;
        }
    }
    let mut networks: Vec<WifiNetwork> = networks.into_values().collect();
    for network in &mut networks {
        let before = last
            .networks
            .iter()
            .find(|n| n.ssid == network.ssid && n.security == network.security);
        network.strength = steady(network.strength, before.map(|n| n.strength));
    }
    networks.sort_by(|a, b| {
        let key = |n: &WifiNetwork| (rank(n.link), n.uuid.is_empty(), u32::MAX - n.strength);
        key(a).cmp(&key(b)).then_with(|| a.name.cmp(&b.name))
    });

    // One that NetworkManager made up for a device that another program set up.
    let made_up = |path: &str| mirror.get::<u32>(path, PROFILE, "Flags").unwrap_or(0) & 2 != 0;
    let mut connections: Vec<Saved> = profiles
        .iter()
        .filter(|(path, p)| !p.uuid.is_empty() && !made_up(path))
        .map(|(_, p)| Saved {
            uuid: p.uuid.clone(),
            name: p.name.clone(),
            kind: p.kind,
            link: link_of(&p.uuid),
        })
        .collect();
    connections.sort_by(|a, b| (&a.name, &a.uuid).cmp(&(&b.name, &b.uuid)));

    let has_wifi = mirror.paths(WIRELESS).next().is_some();
    NetworkState {
        available: true,
        enabled: flag("NetworkingEnabled"),
        reach: reach(number("State"), number("Connectivity")),
        primary: mirror
            .object(ROOT, MANAGER, "PrimaryConnection")
            .map(|path| mirror.text(&path, ACTIVE, "Uuid").to_owned())
            .unwrap_or_default(),
        has_wifi,
        wifi_enabled: flag("WirelessEnabled"),
        wifi_blocked: has_wifi && !flag("WirelessHardwareEnabled"),
        scanning,
        networks,
        connections,
    }
}

/// The most connected first.
fn rank(link: Link) -> u8 {
    match link {
        Link::On => 0,
        Link::Connecting => 1,
        Link::Off => 2,
    }
}

/// How a new connection gets its keys; or why there can't be one.
fn keys(security: WifiSecurity, ways: u32, passphrase: &Secret) -> Result<Option<Dict<'_>>, Fail> {
    let secret = passphrase.0.as_str();
    match security {
        WifiSecurity::Open => Ok(None),
        WifiSecurity::Enhanced => Ok(Some(Dict::from([("key-mgmt", "owe".into())]))),
        WifiSecurity::Enterprise => Err(fail(
            SystemError::NotSupported,
            "a network with a login (802.1X) can't be set up here",
        )),
        WifiSecurity::Wep => Err(fail(
            SystemError::NotSupported,
            "WEP is not safe, and can't be set up here",
        )),
        WifiSecurity::Personal => {
            let sae_only = ways & PSK == 0;
            let hex = secret.len() == 64 && secret.bytes().all(|b| b.is_ascii_hexdigit());
            let text = (8..=63).contains(&secret.len()) && secret.bytes().all(|b| b >= b' ');
            if !(hex || text || (sae_only && !secret.is_empty())) {
                return Err(fail(
                    SystemError::BadPassphrase,
                    "a passphrase has 8 to 63 characters",
                ));
            }
            let way = if sae_only { "sae" } else { "wpa-psk" };
            Ok(Some(Dict::from([
                ("key-mgmt", way.into()),
                ("psk", secret.into()),
            ])))
        }
    }
}

struct Network<'a> {
    nm: Rc<Upstream>,
    door: &'a Door<NetworkState, Command>,
    profiles: RefCell<Profiles>,
    /// Those that were changed since they were read.
    outdated: Rc<RefCell<HashSet<String>>>,
    /// Why a connection or a device gave up.
    reasons: Rc<Recent>,
    scans: Cell<u32>,
    dirty: Rc<Flag>,
    unread: Rc<Flag>,
}

pub async fn run(conn: &Connection, door: &Door<NetworkState, Command>) {
    let dirty = Rc::new(Flag::default());
    let unread = Rc::new(Flag::default());
    let outdated = Rc::new(RefCell::new(HashSet::new()));
    let reasons = Rc::new(Recent::default());
    let heard = {
        let (outdated, reasons) = (Rc::clone(&outdated), Rc::clone(&reasons));
        move |path: &str, member: &str, msg: &zbus::Message| {
            let body = msg.body();
            if member == "Updated" {
                outdated.borrow_mut().insert(path.to_owned());
            } else if let Ok((4, reason)) = body.deserialize::<(u32, u32)>() {
                // Of an active connection: it is over.
                reasons.put(path, reason);
            } else if let Ok((120, _, reason)) = body.deserialize::<(u32, u32, u32)>() {
                // Of a device: it failed.
                reasons.put(path, reason);
            }
        }
    };
    let flags = vec![Rc::clone(&dirty), Rc::clone(&unread)];
    let network = Network {
        nm: Upstream::new(conn, &SPEC, flags, Box::new(heard)),
        door,
        profiles: RefCell::default(),
        outdated,
        reasons,
        scans: Cell::new(0),
        dirty,
        unread,
    };
    or(network.nm.run(), async {
        let commands = door.serve(|ask| network.carry_out(ask));
        join3(network.publish(), network.read_profiles(), commands).await;
    })
    .await;
}

impl Network<'_> {
    async fn publish(&self) {
        loop {
            self.dirty.taken().await;
            let now = if self.nm.ready() {
                let last = self.door.last();
                let scanning = self.scans.get() > 0;
                state(
                    &self.nm.mirror.borrow(),
                    &self.profiles.borrow(),
                    scanning,
                    &last,
                )
            } else {
                // Another one counts its connections from the start.
                self.reasons.clear();
                NetworkState::default()
            };
            self.door.publish(now).await;
            Timer::after(PACE).await;
        }
    }

    /// Read each saved connection once, and again when it was changed.
    async fn read_profiles(&self) {
        loop {
            let unread = {
                let mirror = self.nm.mirror.borrow();
                let mut profiles = self.profiles.borrow_mut();
                let mut outdated = self.outdated.borrow_mut();
                profiles.retain(|path, _| mirror.has(path, PROFILE));
                outdated.retain(|path| mirror.has(path, PROFILE));
                let next = mirror
                    .paths(PROFILE)
                    .find(|path| !profiles.contains_key(*path) || outdated.contains(*path))
                    .map(str::to_owned);
                if let Some(path) = &next {
                    outdated.remove(path);
                }
                next
            };
            let Some(path) = unread else {
                self.unread.taken().await;
                continue;
            };
            // Another user's says no, and is none of ours.
            let read = self
                .settings(&path)
                .await
                .ok()
                .and_then(|settings| profile(&settings));
            self.profiles
                .borrow_mut()
                .insert(path, read.unwrap_or_default());
            self.dirty.raise();
        }
    }

    async fn settings(&self, path: &str) -> Result<Settings, Fail> {
        let reply = self
            .nm
            .call((path, PROFILE, "GetSettings"), &(), ASK)
            .await?;
        let settings = reply.body().deserialize();
        settings.map_err(|_| fail(SystemError::Failed, "settings that can't be read"))
    }

    async fn carry_out(&self, ask: Ask<Command>) {
        // The passphrase in it does not print.
        tracing::debug!(command = ?ask.command, "asked");
        if !self.nm.ready() {
            ask.answer(Err(fail(
                SystemError::NotAvailable,
                "NetworkManager is not running",
            )));
            return;
        }
        let answer = match &ask.command {
            Command::Scan => self.scan(&ask).await,
            Command::ConnectWifi {
                ssid,
                security,
                passphrase,
            } => self.connect_wifi(ssid, *security, passphrase).await,
            Command::Activate(uuid) => self.activate(uuid).await,
            Command::Deactivate(uuid) => self.deactivate(uuid).await,
            Command::Forget(uuid) => match self.profile_path(uuid) {
                Ok(path) => {
                    let gone = self.nm.call((&path, PROFILE, "Delete"), &(), ASK).await;
                    gone.map(|_| ())
                }
                Err(err) => Err(err),
            },
            Command::SetWifi(on) => {
                self.nm
                    .set(ROOT, MANAGER, "WirelessEnabled", Value::from(*on))
                    .await
            }
            Command::SetNetworking(on) if *on == self.door.last().enabled => Ok(()),
            Command::SetNetworking(on) => {
                let done = self.nm.call((ROOT, MANAGER, "Enable"), &(*on,), ASK).await;
                done.map(|_| ())
            }
        };
        ask.answer(answer);
    }

    async fn scan(&self, ask: &Ask<Command>) -> Result<(), Fail> {
        let scans = |mirror: &Mirror| -> Vec<(String, i64)> {
            mirror
                .paths(WIRELESS)
                .map(|d| {
                    (
                        d.to_owned(),
                        mirror.get(d, WIRELESS, "LastScan").unwrap_or(-1),
                    )
                })
                .collect()
        };
        let before = scans(&self.nm.mirror.borrow());
        if before.is_empty() {
            return Err(fail(SystemError::NotFound, "there is no Wi-Fi"));
        }
        let mut asked = Err(fail(SystemError::Failed, "no scan"));
        for (device, _) in &before {
            let options = Dict::new();
            let said = self
                .nm
                .call((device, WIRELESS, "RequestScan"), &(options,), ASK)
                .await;
            if said.is_ok() || asked.is_err() {
                asked = said.map(|_| ());
            }
        }
        asked?;
        ask.answer(Ok(()));
        self.scans.set(self.scans.get() + 1);
        self.dirty.raise();
        // The devices come and go, and so does their number.
        self.nm
            .until(SCAN, |mirror| (scans(mirror) != before).then_some(()))
            .await;
        self.scans.set(self.scans.get() - 1);
        self.dirty.raise();
        Ok(())
    }

    fn profile_path(&self, uuid: &str) -> Result<String, Fail> {
        self.profiles
            .borrow()
            .iter()
            .find(|(_, p)| p.uuid == uuid && !uuid.is_empty())
            .map(|(path, _)| path.clone())
            .ok_or_else(|| fail(SystemError::NotFound, "there is no such connection"))
    }

    async fn activate(&self, uuid: &str) -> Result<(), Fail> {
        let path = self.profile_path(uuid)?;
        // For Wi-Fi, NetworkManager finds the device and the access point.
        self.bring_up(&path, "/", "/").await
    }

    async fn bring_up(&self, profile: &str, device: &str, point: &str) -> Result<(), Fail> {
        self.reasons.forget(device);
        let reply = self
            .nm
            .call(
                (ROOT, MANAGER, "ActivateConnection"),
                &(object(profile)?, object(device)?, object(point)?),
                ASK,
            )
            .await?;
        let active: OwnedObjectPath = reply.body().deserialize().map_err(|_| garbled())?;
        self.come_up(&active, device).await
    }

    async fn deactivate(&self, uuid: &str) -> Result<(), Fail> {
        let active: Vec<String> = {
            let mirror = self.nm.mirror.borrow();
            mirror
                .paths(ACTIVE)
                .filter(|path| mirror.text(path, ACTIVE, "Uuid") == uuid)
                .map(str::to_owned)
                .collect()
        };
        for path in active {
            let done = self
                .nm
                .call(
                    (ROOT, MANAGER, "DeactivateConnection"),
                    &(object(&path)?,),
                    ASK,
                )
                .await;
            match done {
                // It went by itself.
                Err(err) if err.error == SystemError::NotFound => {}
                done => {
                    done?;
                }
            }
        }
        Ok(())
    }

    /// The strongest access point of a network, and the device that sees it.
    fn best(&self, ssid: &[u8], security: WifiSecurity) -> Option<(String, String)> {
        let mirror = self.nm.mirror.borrow();
        mirror
            .paths(WIRELESS)
            .flat_map(|device| {
                let points: Vec<String> = mirror
                    .get::<&Value<'_>>(device, WIRELESS, "AccessPoints")
                    .map(paths)
                    .unwrap_or_default();
                points.into_iter().map(move |point| (device, point))
            })
            .filter(|(_, point)| {
                mirror.bytes(point, POINT, "Ssid") == ssid
                    && point_security(&mirror, point) == security
            })
            .max_by_key(|(_, point)| mirror.get::<u8>(point, POINT, "Strength"))
            .map(|(device, point)| (device.to_owned(), point))
    }

    async fn connect_wifi(
        &self,
        ssid: &[u8],
        security: WifiSecurity,
        passphrase: &Secret,
    ) -> Result<(), Fail> {
        let known = self
            .profiles
            .borrow()
            .iter()
            .filter(|(_, p)| p.kind == ConnectionKind::Wifi)
            .find(|(_, p)| p.ssid == ssid && p.security == security && !p.uuid.is_empty())
            .map(|(path, _)| path.clone());
        let Some((device, point)) = self.best(ssid, security) else {
            return Err(fail(SystemError::NotFound, "the network is out of reach"));
        };
        if let Some(path) = &known
            && passphrase.0.is_empty()
        {
            return self.bring_up(path, &device, &point).await;
        }
        let ways = {
            let mirror = self.nm.mirror.borrow();
            let flags = |name| mirror.get::<u32>(&point, POINT, name).unwrap_or(0);
            flags("WpaFlags") | flags("RsnFlags")
        };
        let keys = keys(security, ways, passphrase)?;
        if let Some(path) = known {
            // Another passphrase for one that is known: the router has a new one.
            let mut settings = self.settings(&path).await?;
            if let Some(keys) = keys {
                let group = settings
                    .entry("802-11-wireless-security".to_owned())
                    .or_default();
                for (key, value) in keys {
                    let value = value.try_to_owned().map_err(|_| garbled())?;
                    group.insert(key.to_owned(), value);
                }
            }
            self.nm
                .call_with(&path, PROFILE, "Update", &(settings,), ASK, true)
                .await?;
            return self.bring_up(&path, &device, &point).await;
        }
        self.add(ssid, keys, &device, &point).await
    }

    /// Save a new connection, and forget it again if it does not come up: it
    /// would be tried again and again, and stand there as a known one.
    async fn add(
        &self,
        ssid: &[u8],
        keys: Option<Dict<'_>>,
        device: &str,
        point: &str,
    ) -> Result<(), Fail> {
        let mut connection = Dict::from([("type", "802-11-wireless".into())]);
        if !self.may_share().await
            && let Ok(user) = std::env::var("USER")
        {
            // For this user alone, which needs no administrator.
            connection.insert("permissions", Value::from(vec![format!("user:{user}:")]));
        }
        let mut settings = HashMap::from([
            ("connection", connection),
            (
                "802-11-wireless",
                Dict::from([("ssid", Value::from(ssid.to_vec()))]),
            ),
        ]);
        if let Some(keys) = keys {
            settings.insert("802-11-wireless-security", keys);
        }
        self.reasons.forget(device);
        let reply = self
            .nm
            .call_with(
                ROOT,
                MANAGER,
                "AddAndActivateConnection",
                &(settings, object(device)?, object(point)?),
                ASK,
                true,
            )
            .await?;
        let (profile, active): (OwnedObjectPath, OwnedObjectPath) =
            reply.body().deserialize().map_err(|_| garbled())?;
        let up = self.come_up(&active, device).await;
        if up.is_err() {
            let gone = self.nm.call((&profile, PROFILE, "Delete"), &(), ASK).await;
            if let Err(err) = gone
                && err.error != SystemError::NotFound
            {
                tracing::warn!(%err, "a connection that failed is still saved");
            }
        }
        up
    }

    /// Whether this user may save a connection for all users.
    async fn may_share(&self) -> bool {
        let reply = self
            .nm
            .call((ROOT, MANAGER, "GetPermissions"), &(), ASK)
            .await;
        let Ok(reply) = reply else {
            return false;
        };
        let body = reply.body();
        body.deserialize::<HashMap<&str, &str>>().is_ok_and(|may| {
            may.get("org.freedesktop.NetworkManager.settings.modify.system") == Some(&"yes")
        })
    }

    /// Wait until a connection is up, or is not going to be.
    async fn come_up(&self, active: &str, device: &str) -> Result<(), Fail> {
        let mut seen = false;
        let up = self
            .nm
            .until(CONNECT, |mirror| {
                let there = mirror.has(active, ACTIVE);
                seen |= there;
                match mirror.get::<u32>(active, ACTIVE, "State") {
                    Some(2) => Some(true),
                    Some(3 | 4) => Some(false),
                    _ if self.reasons.get(active).is_some() || (seen && !there) => Some(false),
                    _ => None,
                }
            })
            .await;
        match up {
            Some(true) => return Ok(()),
            None => {
                let _ = self
                    .nm
                    .call(
                        (ROOT, MANAGER, "DeactivateConnection"),
                        &(object(active)?,),
                        ASK,
                    )
                    .await;
                return Err(fail(SystemError::TimedOut, "it does not get connected"));
            }
            Some(false) => {}
        }
        // The reason comes by a message of its own.
        let reason = within(Duration::from_millis(300), async {
            while self.reasons.get(active).is_none() {
                self.nm.until(ASK, |_| self.reasons.get(active)).await;
            }
        });
        reason.await;
        // `NMActiveConnectionStateReason`: 9 no secrets, 10 login failed;
        // `NMDeviceStateReason`: 7 no secrets.
        let no_secrets =
            matches!(self.reasons.get(active), Some(9 | 10)) || self.reasons.get(device) == Some(7);
        Err(if no_secrets {
            fail(
                SystemError::BadPassphrase,
                "the passphrase is wrong or missing",
            )
        } else {
            fail(SystemError::Failed, "it did not get connected")
        })
    }
}

fn object(path: &str) -> Result<ObjectPath<'_>, Fail> {
    ObjectPath::try_from(path).map_err(|_| garbled())
}

fn garbled() -> Fail {
    fail(
        SystemError::Failed,
        "NetworkManager says what makes no sense",
    )
}

/// An array of object paths.
fn paths(value: &Value<'_>) -> Vec<String> {
    let Value::Array(array) = value else {
        return Vec::new();
    };
    let mut all = BTreeSet::new();
    for path in array.iter() {
        if let Value::ObjectPath(path) = path {
            all.insert(path.to_string());
        }
    }
    all.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The flags as NetworkManager gives them for real networks.
    ///
    /// Mutation check: swap the first two branches.
    #[test]
    fn a_network_is_known_by_the_way_to_its_keys() {
        let (ccmp, ccmp_group) = (0x8, 0x80);
        let with = |way| security(1, 0, ccmp | ccmp_group | way);
        assert_eq!(security(0, 0, 0), WifiSecurity::Open);
        assert_eq!(security(1, 0, 0), WifiSecurity::Wep);
        assert_eq!(with(PSK), WifiSecurity::Personal);
        assert_eq!(with(PSK | SAE), WifiSecurity::Personal);
        assert_eq!(with(SAE), WifiSecurity::Personal);
        assert_eq!(with(EAP), WifiSecurity::Enterprise);
        assert_eq!(with(PSK | EAP), WifiSecurity::Personal);
        assert_eq!(with(0x2000), WifiSecurity::Enterprise);
        assert_eq!(with(OWE), WifiSecurity::Enhanced);
        assert_eq!(security(0, 0, OWE_TRANSITION), WifiSecurity::Open);
    }

    /// Mutation check: round without looking at what was there before.
    #[test]
    fn a_strength_that_wavers_stands_still() {
        let first = steady(72, None);
        assert_eq!(first, 70);
        for now in [73, 77, 68, 63] {
            assert_eq!(steady(now, Some(first)), first);
        }
        assert_eq!(steady(80, Some(first)), 80);
        assert_eq!(steady(255, None), 100);
    }

    #[test]
    fn the_reach_is_what_the_user_can_do() {
        assert_eq!(reach(70, 4), Reach::Online);
        // It may not check at all.
        assert_eq!(reach(70, 0), Reach::Online);
        assert_eq!(reach(60, 2), Reach::Portal);
        assert_eq!(reach(70, 3), Reach::Limited);
        assert_eq!(reach(50, 1), Reach::Limited);
        assert_eq!(reach(40, 1), Reach::Connecting);
        assert_eq!(reach(20, 0), Reach::Offline);
        assert_eq!(reach(0, 0), Reach::Offline);
    }

    /// Mutation check: put the passphrase in a message, or `derive(Debug)`.
    #[test]
    fn a_passphrase_is_checked_and_never_repeated() {
        let secret = |s: &str| Secret(s.to_owned());
        let short = keys(WifiSecurity::Personal, PSK, &secret("hunter2")).unwrap_err();
        assert_eq!(short.error, SystemError::BadPassphrase);
        assert!(!format!("{short:?}").contains("hunter2"));
        assert!(keys(WifiSecurity::Personal, SAE, &secret("hunter2")).is_ok());
        assert!(keys(WifiSecurity::Personal, SAE, &secret("")).is_err());
        assert!(keys(WifiSecurity::Personal, PSK, &secret(&"a".repeat(64))).is_ok());
        assert!(keys(WifiSecurity::Personal, PSK, &secret(&"z".repeat(64))).is_err());
        for no in [WifiSecurity::Enterprise, WifiSecurity::Wep] {
            let err = keys(no, EAP, &secret("a passphrase")).unwrap_err();
            assert_eq!(err.error, SystemError::NotSupported);
        }
        let command = Command::ConnectWifi {
            ssid: b"net".to_vec(),
            security: WifiSecurity::Personal,
            passphrase: secret("a passphrase"),
        };
        assert!(!format!("{command:?}").contains("a passphrase"));
    }
}
