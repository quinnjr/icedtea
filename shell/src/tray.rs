//! The notification area: which icons there are, where each of them is, and how they are moved.
//!
//! An icon goes by its name, here and in the settings ([`Places`]). It is shown while there is
//! something behind it: a battery, a sound server. The place of one that is not shown stays.
//! What it looks like is for [`crate::tray_view`].

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use icedtea_contract::system::{
    AudioDevice, AudioState, BluetoothState, BrightnessState, Charge, Connection, ConnectionKind,
    Link, NetworkState, PairingRequest, PowerState, Reach, Unplugged,
};
use icedtea_registry_schema::tray::Places;
use icedtea_ui::widgets::picture::DecodedPicture;

use crate::system_client::{Outcome, Setting, Task};
use crate::tray_items::{Item, ItemUpdate};
use crate::tray_popup::Open;

/// What the system daemon says, each at a time.
#[derive(Clone, Debug, PartialEq)]
pub enum SystemUpdate {
    Audio(AudioState),
    Network(NetworkState),
    Unplugged(Unplugged),
    Bluetooth(BluetoothState),
    Power(PowerState),
    Brightness(BrightnessState),
    /// It is not there, and nothing is known.
    Gone,
    /// Setting this to that has ended so.
    Set(Setting, u32, Outcome),
    /// What was begun for this row of a pop-up has ended so.
    Done(String, Outcome),
    /// A device that is being paired asks something.
    Question(PairingRequest),
    /// Of the icons of other programs.
    Item(ItemUpdate),
}

/// What is known of the devices.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct System {
    pub audio: AudioState,
    pub network: NetworkState,
    pub unplugged: Unplugged,
    pub bluetooth: BluetoothState,
    pub power: PowerState,
    pub brightness: BrightnessState,
}

impl System {
    /// The loudspeaker or microphone in use.
    #[must_use]
    pub fn in_use(devices: &[AudioDevice]) -> Option<&AudioDevice> {
        let in_use = devices.iter().find(|it| it.is_default);
        in_use.or(devices.first())
    }

    fn value(&self, setting: Setting) -> u32 {
        let output = System::in_use(&self.audio.outputs);
        let input = System::in_use(&self.audio.inputs);
        let stream = |index| self.audio.streams.iter().find(|it| it.index == index);
        let value = match setting {
            Setting::Output => output.map(|it| it.volume),
            Setting::Input => input.map(|it| it.volume),
            Setting::Stream(index) => stream(index).map(|it| it.volume),
            Setting::OutputMuted => output.map(|it| it.muted.into()),
            Setting::InputMuted => input.map(|it| it.muted.into()),
            Setting::StreamMuted(index) => stream(index).map(|it| it.muted.into()),
            Setting::Brightness => Some(self.brightness.percent),
            Setting::Wifi => Some(self.network.wifi_enabled.into()),
            Setting::Bluetooth => Some(self.bluetooth.powered.into()),
            Setting::Search => Some(self.bluetooth.discovering.into()),
        };
        value.unwrap_or(0)
    }
}

/// What the user has set. It is shown from then on, or a slider would jump back to each value
/// that the devices had on the way.
#[derive(Clone, Debug)]
struct Wish {
    value: u32,
    /// The daemon has done it: its next state counts.
    is_done: bool,
}

/// Either place that an icon can have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Bar,
    /// Behind the arrow.
    Behind,
}

/// Where an icon is dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Before(String),
    After(String),
    End(Side),
}

/// A move by the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Back,
    Forth,
    Across,
}

/// How large the picture of an icon is at most: for an output of scale 4.
const LARGEST_IMAGE: u32 = 64;

/// What an icon shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Icon {
    /// In the icon theme.
    pub image: String,
    /// Its tooltip and accessible name.
    pub name: String,
    /// Shown where there is no `image`.
    pub picture: Option<DecodedPicture>,
}

#[derive(Clone, Debug)]
pub struct Tray {
    pub places: Places,
    pub system: System,
    /// Those that there are now.
    icons: BTreeMap<String, Icon>,
    /// Those of other programs, also what is not shown now.
    pub items: BTreeMap<String, Item>,
    /// The one that is dragged.
    pub dragged: Option<String>,
    /// Where that would go now.
    pub over: Option<Target>,
    /// The one that the right button chose, to be put elsewhere.
    pub chosen: Option<String>,
    /// The one that has the keyboard, or had it last.
    pub focused: Option<String>,
    /// Whether the icon theme has what is needed.
    pub has_images: bool,
    wishes: BTreeMap<Setting, Wish>,
    /// The rows of pop-ups for which something is under way.
    pub busy: BTreeSet<String>,
    /// What the user chose meanwhile for one of them, to be done next.
    pub next: BTreeMap<String, Task>,
    /// What there is only while a pop-up of an icon is open.
    pub open: Open,
    /// What time it is.
    pub clock: fn() -> Instant,
}

impl Default for Tray {
    fn default() -> Self {
        Tray {
            places: Places::default(),
            system: System::default(),
            icons: BTreeMap::new(),
            items: BTreeMap::new(),
            dragged: None,
            over: None,
            chosen: None,
            focused: None,
            has_images: true,
            wishes: BTreeMap::new(),
            busy: BTreeSet::new(),
            next: BTreeMap::new(),
            open: Open::default(),
            clock: Instant::now,
        }
    }
}

impl Tray {
    /// The same icons at the same places, of which none is dragged, chosen or has the keyboard.
    #[must_use]
    pub fn for_another_surface(&self) -> Tray {
        Tray {
            places: self.places.clone(),
            system: self.system.clone(),
            icons: self.icons.clone(),
            items: self.items.clone(),
            has_images: self.has_images,
            wishes: self.wishes.clone(),
            busy: self.busy.clone(),
            clock: self.clock,
            ..Tray::default()
        }
    }

    pub fn apply(&mut self, update: SystemUpdate) {
        let is_of: fn(Setting) -> bool = match update {
            SystemUpdate::Audio(state) => {
                self.system.audio = state;
                |it| !matches!(it, Setting::Brightness) && !is_radio(it)
            }
            SystemUpdate::Network(state) => {
                self.system.network = state;
                |it| it == Setting::Wifi
            }
            SystemUpdate::Unplugged(unplugged) => {
                self.system.unplugged = unplugged;
                |_| false
            }
            SystemUpdate::Bluetooth(state) => {
                self.system.bluetooth = state;
                |it| is_radio(it) && it != Setting::Wifi
            }
            SystemUpdate::Power(state) => {
                self.system.power = state;
                |_| false
            }
            SystemUpdate::Brightness(state) => {
                self.system.brightness = state;
                |it| it == Setting::Brightness
            }
            SystemUpdate::Gone => {
                self.system = System::default();
                self.wishes.clear();
                |_| false
            }
            SystemUpdate::Set(setting, value, outcome) => {
                // Not one that was wished before what is wished now.
                if let Some(wish) = self.wishes.get_mut(&setting)
                    && wish.value == value
                {
                    wish.is_done = true;
                    if outcome.is_err() {
                        self.wishes.remove(&setting);
                    }
                }
                |_| false
            }
            SystemUpdate::Done(row, _) => {
                self.busy.remove(&row);
                |_| false
            }
            SystemUpdate::Item(update) => {
                self.item(update);
                |_| false
            }
            SystemUpdate::Question(_) => |_| false,
        };
        self.wishes
            .retain(|setting, wish| !(wish.is_done && is_of(*setting)));
        self.look();
        self.forget_what_went();
    }

    fn item(&mut self, update: ItemUpdate) {
        match update {
            ItemUpdate::Is(name, item) => {
                if item.is_passive {
                    self.icons.remove(&name);
                } else {
                    let icon = Icon {
                        image: item.icon.clone(),
                        name: item.name.clone(),
                        picture: self.picture(&name, &item),
                    };
                    self.icons.insert(name.clone(), icon);
                }
                self.items.insert(name, item);
            }
            ItemUpdate::Went(name) => {
                self.icons.remove(&name);
                self.items.remove(&name);
            }
            ItemUpdate::Gone => {
                for name in std::mem::take(&mut self.items).keys() {
                    self.icons.remove(name);
                }
            }
            // It is for the pop-up that asked.
            ItemUpdate::Menu(..) | ItemUpdate::NoMenu(_) | ItemUpdate::Activated(..) => {}
        }
    }

    /// The picture of `item`, if it is to be shown. The one that is there already stays for the
    /// same pixels: another would have all of the bar painted again.
    fn picture(&self, name: &str, item: &Item) -> Option<DecodedPicture> {
        if !item.icon.is_empty() {
            return None;
        }
        let pixels = item.pixels.as_ref()?;
        let last = self.items.get(name).and_then(|last| last.pixels.as_ref());
        let shown = self.icons.get(name).and_then(|icon| icon.picture.as_ref());
        match shown.filter(|_| last == Some(pixels)) {
            Some(shown) => Some(shown.clone()),
            None => DecodedPicture::from_pixels(pixels.clone(), LARGEST_IMAGE),
        }
    }

    /// The value as it is, or as it will be.
    #[must_use]
    pub fn value(&self, setting: Setting) -> u32 {
        let wish = self.wishes.get(&setting);
        wish.map_or_else(|| self.system.value(setting), |wish| wish.value)
    }

    #[must_use]
    pub fn is_on(&self, setting: Setting) -> bool {
        self.value(setting) != 0
    }

    /// The user wants this, and it is being done.
    pub fn wish(&mut self, setting: Setting, value: u32) {
        let is_done = false;
        self.wishes.insert(setting, Wish { value, is_done });
        self.look();
    }

    /// Have the icons show what is.
    fn look(&mut self) {
        let system = &self.system;
        let all = [
            ("network", network_icon(&system.network)),
            ("sound", self.sound_icon()),
            ("battery", battery_icon(&system.power)),
            ("bluetooth", bluetooth_icon(&system.bluetooth)),
        ];
        for (name, icon) in all {
            match icon {
                Some(icon) => {
                    self.icons.insert(name.to_string(), icon);
                }
                None => {
                    self.icons.remove(name);
                }
            }
        }
    }

    fn sound_icon(&self) -> Option<Icon> {
        let audio = &self.system.audio;
        System::in_use(&audio.outputs).filter(|_| audio.available)?;
        let volume = self.value(Setting::Output);
        if self.is_on(Setting::OutputMuted) {
            return icon(sound_image(0), "Sound: muted");
        }
        icon(sound_image(volume), format!("Sound: {volume} %"))
    }

    /// The settings have changed.
    pub fn place(&mut self, places: Places) {
        self.places = places;
        self.forget_what_went();
    }

    fn forget_what_went(&mut self) {
        let is_there = |name: &String| self.icons.contains_key(name);
        self.dragged = self.dragged.take().filter(is_there);
        if self.dragged.is_none() {
            self.over = None;
        }
        let chosen = self.chosen.take();
        self.chosen = chosen.filter(is_there);
    }

    #[must_use]
    pub fn icon(&self, name: &str) -> Option<&Icon> {
        self.icons.get(name)
    }

    /// The icons that are shown at `side`, in their order. One that nobody has placed yet is
    /// behind the arrow, at the end.
    #[must_use]
    pub fn shown(&self, side: Side) -> Vec<(&str, &Icon)> {
        let there = |name: &String| self.icons.get_key_value(name);
        let placed = match side {
            Side::Bar => &self.places.bar,
            Side::Behind => &self.places.behind,
        };
        let mut shown: Vec<_> = placed.iter().filter_map(there).collect();
        if side == Side::Behind {
            shown.extend(self.icons.iter().filter(|(name, _)| !self.is_placed(name)));
        }
        shown
            .into_iter()
            .map(|(name, icon)| (name.as_str(), icon))
            .collect()
    }

    fn is_placed(&self, name: &str) -> bool {
        let mut placed = self.places.bar.iter().chain(&self.places.behind);
        placed.any(|other| other == name)
    }

    /// Where the icon is, if there is one.
    #[must_use]
    pub fn side(&self, name: &str) -> Option<Side> {
        self.icons.contains_key(name).then(|| {
            if self.places.bar.iter().any(|other| other == name) {
                Side::Bar
            } else {
                Side::Behind
            }
        })
    }

    /// Whether the arrow is there: for what is behind it, or for what is to go there.
    #[must_use]
    pub fn has_arrow(&self) -> bool {
        self.dragged.is_some() || !self.shown(Side::Behind).is_empty()
    }

    /// Put an icon elsewhere. Whether it was: then the places are to be saved.
    pub fn put(&mut self, name: &str, target: &Target) -> bool {
        if !self.icons.contains_key(name) {
            return false;
        }
        let mut places = self.places.clone();
        // Those that nobody has placed are so from now on, or this one could not go beside them.
        let unplaced = self.icons.keys().filter(|name| !self.is_placed(name));
        places.behind.extend(unplaced.cloned());
        places.bar.retain(|other| other != name);
        places.behind.retain(|other| other != name);
        let place = match target {
            Target::End(Side::Bar) => Some((&mut places.bar, usize::MAX)),
            Target::End(Side::Behind) => Some((&mut places.behind, usize::MAX)),
            Target::Before(other) | Target::After(other) => {
                let after = usize::from(matches!(target, Target::After(_)));
                [&mut places.bar, &mut places.behind]
                    .into_iter()
                    .find_map(|list| {
                        let at = list.iter().position(|it| it == other)?;
                        Some((list, at + after))
                    })
            }
        };
        // It is beside itself, or beside one that has gone.
        let Some((list, at)) = place else {
            return false;
        };
        list.insert(at.min(list.len()), name.to_string());
        let places = Places::from_lists(places.bar, places.behind);
        let is_other = places != self.places;
        self.place(places);
        is_other
    }

    /// Put an icon one further among those that are shown, or to the end of the other side.
    pub fn step(&mut self, name: &str, step: Step) -> bool {
        let Some(side) = self.side(name) else {
            return false;
        };
        let shown = self.shown(side);
        let at = shown.iter().position(|(other, _)| *other == name);
        let beside = |at: Option<usize>| Some(shown.get(at?)?.0.to_string());
        let target = match step {
            Step::Back => beside(at.and_then(|at| at.checked_sub(1))).map(Target::Before),
            Step::Forth => beside(at.map(|at| at + 1)).map(Target::After),
            Step::Across => Some(Target::End(match side {
                Side::Bar => Side::Behind,
                Side::Behind => Side::Bar,
            })),
        };
        target.is_some_and(|target| self.put(name, &target))
    }
}

fn icon(image: impl Into<String>, name: impl Into<String>) -> Option<Icon> {
    Some(Icon {
        image: image.into(),
        name: name.into(),
        picture: None,
    })
}

/// The symbolic icon for a Wi-Fi signal of so many percent.
#[must_use]
pub fn signal_image(strength: u32) -> &'static str {
    match strength {
        80.. => "network-wireless-signal-excellent-symbolic",
        55..80 => "network-wireless-signal-good-symbolic",
        30..55 => "network-wireless-signal-ok-symbolic",
        5..30 => "network-wireless-signal-weak-symbolic",
        _ => "network-wireless-signal-none-symbolic",
    }
}

/// The connection that the traffic goes over. Without any, one that leads somewhere, though not
/// to the internet: a cable to a printer, say.
fn in_use(state: &NetworkState) -> Option<&Connection> {
    use ConnectionKind::{Mobile, Wifi, Wired};
    let on = || state.connections.iter().filter(|it| it.link == Link::On);
    let primary = on().find(|it| it.uuid == state.primary && !it.uuid.is_empty());
    primary.or_else(|| on().find(|it| matches!(it.kind, Wired | Wifi | Mobile)))
}

/// How far what is connected gets. The service may take the one without a way to the internet for
/// no connection.
#[must_use]
pub fn reach(state: &NetworkState) -> Reach {
    let is_primary = |it: &Connection| it.uuid == state.primary && !it.uuid.is_empty();
    match state.reach {
        Reach::Offline | Reach::Online if in_use(state).is_some_and(|it| !is_primary(it)) => {
            Reach::Limited
        }
        reach => reach,
    }
}

fn network_icon(state: &NetworkState) -> Option<Icon> {
    if !state.available {
        return None;
    }
    let on = in_use(state);
    let wifi = state.networks.iter().find(|it| it.link == Link::On);
    let name = on.map(|it| crate::panel::clamp_label(&it.name));
    let reach = reach(state);
    let about = |name: Option<String>| match (reach, name) {
        (Reach::Connecting, _) => "Network: connecting".to_string(),
        (Reach::Limited, Some(name)) => format!("Network: {name}, no internet"),
        (Reach::Portal, Some(name)) => format!("Network: {name}, sign in needed"),
        (_, Some(name)) => format!("Network: {name}"),
        (_, None) => "Network: not connected".to_string(),
    };
    let is_wired = on.is_some_and(|it| it.kind == ConnectionKind::Wired);
    let image = match (reach, wifi) {
        (Reach::Connecting, _) if state.has_wifi && state.wifi_enabled => {
            "network-wireless-acquiring-symbolic"
        }
        (Reach::Connecting, _) => "network-wired-acquiring-symbolic",
        (Reach::Limited, _) if is_wired => "network-wired-no-route-symbolic",
        _ if is_wired => "network-wired-symbolic",
        (Reach::Limited, Some(_)) => "network-wireless-no-route-symbolic",
        (_, Some(wifi)) => signal_image(wifi.strength),
        (Reach::Limited, None) if on.is_some() => "network-wired-no-route-symbolic",
        _ if on.is_some() => "network-wired-symbolic",
        _ if state.has_wifi => "network-wireless-offline-symbolic",
        _ => "network-wired-disconnected-symbolic",
    };
    icon(image, about(name))
}

fn is_radio(setting: Setting) -> bool {
    use Setting::{Bluetooth, Search, Wifi};
    matches!(setting, Wifi | Bluetooth | Search)
}

/// The symbolic icon for a volume.
#[must_use]
pub fn sound_image(volume: u32) -> &'static str {
    match volume {
        0 => "audio-volume-muted-symbolic",
        1..34 => "audio-volume-low-symbolic",
        34..67 => "audio-volume-medium-symbolic",
        _ => "audio-volume-high-symbolic",
    }
}

fn battery_icon(state: &PowerState) -> Option<Icon> {
    if !state.available || !state.has_battery {
        return None;
    }
    let percent = state.percentage.min(100);
    let level = percent / 10 * 10;
    let image = match state.charge {
        Charge::Full => "battery-level-100-charged-symbolic".to_string(),
        Charge::Charging if level == 100 => "battery-level-100-charged-symbolic".to_string(),
        Charge::Charging => format!("battery-level-{level}-charging-symbolic"),
        _ => format!("battery-level-{level}-symbolic"),
    };
    let more = match state.charge {
        Charge::Charging => ", charging",
        Charge::Full => ", full",
        _ if state.warning != icedtea_contract::system::BatteryWarning::None => ", low",
        _ => "",
    };
    icon(image, format!("Battery: {percent} %{more}"))
}

fn bluetooth_icon(state: &BluetoothState) -> Option<Icon> {
    if !state.available || !state.has_adapter {
        return None;
    }
    if !state.powered {
        return icon("bluetooth-disabled-symbolic", "Bluetooth: off");
    }
    let connected: Vec<_> = state.devices.iter().filter(|it| it.connected).collect();
    match connected.as_slice() {
        [] => icon(
            "bluetooth-active-symbolic",
            "Bluetooth: no device connected",
        ),
        [one] => icon(
            "bluetooth-active-symbolic",
            format!("Bluetooth: {}", crate::panel::clamp_label(&one.name)),
        ),
        more => icon(
            "bluetooth-active-symbolic",
            format!("Bluetooth: {} devices connected", more.len()),
        ),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use icedtea_contract::system::{
        AudioDevice, BatteryWarning, BluetoothDevice, Connection, WifiNetwork,
    };
    use icedtea_ui::anim::ManualClock;
    use icedtea_ui::icons::IconTheme;
    use icedtea_ui::text::FontDatabase;
    use icedtea_ui::view::{App, Painting, ScriptStep, Work};
    use icedtea_ui::window::{InputEvent, SurfaceTarget};
    use std::rc::Rc;
    use std::time::Duration;

    /// A laptop with all that there is an icon for.
    pub(crate) fn laptop() -> System {
        System {
            audio: AudioState {
                available: true,
                outputs: vec![AudioDevice {
                    name: "out".into(),
                    volume: 45,
                    is_default: true,
                    ..AudioDevice::default()
                }],
                ..AudioState::default()
            },
            network: NetworkState {
                available: true,
                enabled: true,
                reach: Reach::Online,
                primary: "1".into(),
                has_wifi: true,
                wifi_enabled: true,
                networks: vec![WifiNetwork {
                    name: "Home".into(),
                    strength: 82,
                    uuid: "1".into(),
                    link: Link::On,
                    ..WifiNetwork::default()
                }],
                connections: vec![Connection {
                    uuid: "1".into(),
                    name: "Home".into(),
                    kind: ConnectionKind::Wifi,
                    link: Link::On,
                }],
                ..NetworkState::default()
            },
            unplugged: Unplugged::default(),
            bluetooth: BluetoothState {
                available: true,
                has_adapter: true,
                powered: true,
                ..BluetoothState::default()
            },
            power: PowerState {
                available: true,
                on_battery: true,
                has_battery: true,
                percentage: 82,
                charge: Charge::Discharging,
                ..PowerState::default()
            },
            brightness: BrightnessState::default(),
        }
    }

    pub(crate) fn updates(system: System) -> [SystemUpdate; 5] {
        [
            SystemUpdate::Audio(system.audio),
            SystemUpdate::Network(system.network),
            SystemUpdate::Bluetooth(system.bluetooth),
            SystemUpdate::Power(system.power),
            SystemUpdate::Brightness(system.brightness),
        ]
    }

    /// A program's icon, which has only pixels, all of this colour.
    pub(crate) fn mail(colour: [u8; 4]) -> SystemUpdate {
        let item = Item {
            name: "Mail".into(),
            icon: String::new(),
            pixels: icedtea_contract::Pixels::new(32, 32, colour.repeat(32 * 32)),
            is_passive: false,
            is_menu: false,
            has_menu: false,
        };
        SystemUpdate::Item(ItemUpdate::Is("app:mail".into(), item))
    }

    /// What `last` costs an app after `begin`, once all that is owed for that is done.
    pub(crate) fn work_of<M: 'static, Msg: Clone + 'static>(
        app: impl Fn() -> App<M, Msg>,
        size: (u32, u32),
        begin: &[Msg],
        last: impl Fn() -> Vec<ScriptStep<Msg>>,
    ) -> Work {
        let run = |last: Vec<ScriptStep<Msg>>| {
            let settle = || (0..4).map(|_| ScriptStep::Advance(Duration::from_secs(1)));
            let steps = begin.iter().cloned().map(ScriptStep::Message);
            let steps = steps.chain(settle()).chain(last).collect();
            let app = app().with_painting(Painting::Changes);
            let frames = app.run_offscreen(size, Rc::new(ManualClock::new()), steps);
            frames.expect("it runs").work()
        };
        run(last()).since(run(Vec::new()))
    }

    /// The pointer comes to there, and nothing is owed for it any more. Its tooltip is yet to come.
    pub(crate) fn hover<Msg>((x, y): (f64, f64)) -> Vec<ScriptStep<Msg>> {
        let enter = ScriptStep::Event(InputEvent::PointerEnter {
            x,
            y,
            serial: 1,
            target: SurfaceTarget::Window,
        });
        let settle = (0..4).map(|_| ScriptStep::Advance(Duration::from_millis(50)));
        std::iter::once(enter).chain(settle).collect()
    }

    /// The middle of what has this id.
    pub(crate) fn middle_of<M: 'static, Msg: Clone + 'static>(
        app: App<M, Msg>,
        size: (u32, u32),
        id: &str,
    ) -> (f64, f64) {
        let sheet = crate::style::sheet_for(icedtea_ui::gallery::Theme::Dark);
        let icons = IconTheme::with_name_and_roots("hicolor", Vec::new());
        let clock = Rc::new(ManualClock::new());
        let probe = app.probe(size, sheet, FontDatabase::new(), icons, clock);
        let probe = probe.expect("it lays out");
        let mut all = probe.root().descendants();
        let node = all.find(|node| node.id().is_some_and(|it| it.as_str() == id));
        let at = probe.allocation(&node.expect("it is there"));
        let at = at.expect("it has a place").border_box;
        let middle = (at.x + at.width / 2.0, at.y + at.height / 2.0);
        (middle.0.into(), middle.1.into())
    }

    /// The picture of an icon is made once, and again only for other pixels.
    // Mutation checks: keep it whatever the pixels are; make it each time; make it of an icon that
    // the theme has.
    #[test]
    fn the_picture_of_an_icon_is_there_for_as_long_as_its_pixels() {
        let picture = |tray: &Tray| tray.icon("app:mail").and_then(|icon| icon.picture.clone());
        let mut tray = tray();
        tray.apply(mail([255, 0, 0, 255]));
        let red = picture(&tray).expect("a picture");
        tray.apply(mail([255, 0, 0, 255]));
        assert_eq!(picture(&tray).as_ref(), Some(&red));
        assert_eq!(picture(&tray.for_another_surface()).as_ref(), Some(&red));
        tray.apply(mail([0, 0, 255, 255]));
        let blue = picture(&tray).expect("another");
        assert_ne!(blue, red);

        let mut named = mail([0, 0, 255, 255]);
        if let SystemUpdate::Item(ItemUpdate::Is(_, item)) = &mut named {
            item.icon = "mail".into();
        }
        tray.apply(named);
        assert_eq!(picture(&tray), None);
        tray.apply(mail([0, 0, 255, 255]));
        assert!(picture(&tray).is_some());
    }

    pub(crate) fn tray() -> Tray {
        let mut tray = Tray::default();
        for update in updates(laptop()) {
            tray.apply(update);
        }
        tray
    }

    fn names(tray: &Tray, side: Side) -> Vec<&str> {
        tray.shown(side).into_iter().map(|(name, _)| name).collect()
    }

    /// An icon is shown for as long as there is what it stands for, and comes back to its place.
    // Mutation checks: show all that are placed; drop the place of one that is not shown.
    #[test]
    fn an_icon_that_goes_comes_back_to_its_place() {
        let mut tray = tray();
        assert_eq!(names(&tray, Side::Bar), ["network", "sound", "battery"]);
        assert_eq!(names(&tray, Side::Behind), ["bluetooth"]);
        tray.apply(SystemUpdate::Audio(AudioState::default()));
        tray.apply(SystemUpdate::Bluetooth(BluetoothState::default()));
        assert_eq!(names(&tray, Side::Bar), ["network", "battery"]);
        assert!(!tray.has_arrow());
        // It goes before the battery, and so after the sound.
        assert!(tray.put("network", &Target::Before("battery".into())));
        for update in updates(laptop()) {
            tray.apply(update);
        }
        assert_eq!(names(&tray, Side::Bar), ["sound", "network", "battery"]);
        assert_eq!(names(&tray, Side::Behind), ["bluetooth"]);
        tray.apply(SystemUpdate::Gone);
        assert_eq!(names(&tray, Side::Bar), [""; 0]);
        assert!(!tray.has_arrow());
        assert_eq!(tray.places.bar, ["sound", "network", "battery"]);
    }

    /// To every place there is, and nowhere if it is there already.
    // Mutation checks: insert after instead of before; tell of a move when there was none.
    #[test]
    fn an_icon_goes_where_it_is_dropped() {
        let before = |name: &str| Target::Before(name.to_string());
        let after = |name: &str| Target::After(name.to_string());
        for (name, target, bar, behind) in [
            (
                "battery",
                before("network"),
                vec!["battery", "network", "sound"],
                vec!["bluetooth"],
            ),
            (
                "network",
                after("sound"),
                vec!["sound", "network", "battery"],
                vec!["bluetooth"],
            ),
            (
                "sound",
                before("bluetooth"),
                vec!["network", "battery"],
                vec!["sound", "bluetooth"],
            ),
            (
                "sound",
                Target::End(Side::Behind),
                vec!["network", "battery"],
                vec!["bluetooth", "sound"],
            ),
            (
                "bluetooth",
                Target::End(Side::Bar),
                vec!["network", "sound", "battery", "bluetooth"],
                vec![],
            ),
            (
                "bluetooth",
                after("network"),
                vec!["network", "bluetooth", "sound", "battery"],
                vec![],
            ),
        ] {
            let mut tray = tray();
            assert!(tray.put(name, &target), "{name} {target:?}");
            assert_eq!(names(&tray, Side::Bar), bar, "{name} {target:?}");
            assert_eq!(names(&tray, Side::Behind), behind, "{name} {target:?}");
            assert!(!tray.put(name, &target), "{name} is there");
        }
        let mut tray = tray();
        for (name, target) in [
            ("sound", before("sound")),
            ("sound", after("network")),
            ("sound", before("app:none")),
            ("app:none", before("sound")),
            ("battery", Target::End(Side::Bar)),
        ] {
            assert!(!tray.put(name, &target), "{name} {target:?}");
        }
        assert_eq!(tray.places, Places::default());
    }

    // Mutation check: step over what is hidden as over what is shown.
    #[test]
    fn an_icon_steps_over_those_that_are_shown() {
        let mut tray = tray();
        tray.apply(SystemUpdate::Audio(AudioState::default()));
        assert!(!tray.step("network", Step::Back));
        assert!(tray.step("network", Step::Forth));
        assert_eq!(names(&tray, Side::Bar), ["battery", "network"]);
        assert!(!tray.step("network", Step::Forth));
        assert!(tray.step("network", Step::Back));
        assert!(tray.step("network", Step::Across));
        assert_eq!(names(&tray, Side::Behind), ["bluetooth", "network"]);
        assert!(tray.step("network", Step::Across));
        assert_eq!(names(&tray, Side::Bar), ["battery", "network"]);
        assert!(!tray.step("sound", Step::Across), "it is not shown");
    }

    /// The arrow is something to drop on while there is nothing behind it.
    // Mutation check: leave the drag out of it.
    #[test]
    fn a_drag_has_an_arrow_to_drop_on() {
        let mut tray = tray();
        tray.apply(SystemUpdate::Bluetooth(BluetoothState::default()));
        assert!(!tray.has_arrow());
        tray.dragged = Some("sound".to_string());
        assert!(tray.has_arrow());
        // What is dragged may go.
        tray.apply(SystemUpdate::Audio(AudioState::default()));
        assert!(!tray.has_arrow());
    }

    fn told(update: SystemUpdate, name: &str) -> (String, String) {
        let mut tray = tray();
        tray.apply(update);
        let icon = tray.icon(name).expect("an icon");
        (icon.image.clone(), icon.name.clone())
    }

    #[test]
    fn an_icon_tells_the_state() {
        let system = laptop();
        let expect = |update: SystemUpdate, name: &str, image: &str, text: &str| {
            let expected = (format!("{image}-symbolic"), text.to_string());
            assert_eq!(told(update, name), expected);
        };
        let network = |change: fn(&mut NetworkState)| {
            let mut state = system.network.clone();
            change(&mut state);
            SystemUpdate::Network(state)
        };
        let excellent = "network-wireless-signal-excellent";
        expect(network(|_| ()), "network", excellent, "Network: Home");
        expect(
            network(|it| it.networks[0].strength = 20),
            "network",
            "network-wireless-signal-weak",
            "Network: Home",
        );
        expect(
            network(|it| it.reach = Reach::Limited),
            "network",
            "network-wireless-no-route",
            "Network: Home, no internet",
        );
        expect(
            network(|it| it.reach = Reach::Connecting),
            "network",
            "network-wireless-acquiring",
            "Network: connecting",
        );
        expect(
            network(|it| {
                it.reach = Reach::Offline;
                it.primary.clear();
                it.networks.clear();
                it.connections[0].link = Link::Off;
            }),
            "network",
            "network-wireless-offline",
            "Network: not connected",
        );
        expect(
            network(|it| it.connections[0].kind = ConnectionKind::Wired),
            "network",
            "network-wired",
            "Network: Home",
        );

        let sound = |volume: u32, muted: bool| {
            let mut state = system.audio.clone();
            state.outputs[0].volume = volume;
            state.outputs[0].muted = muted;
            SystemUpdate::Audio(state)
        };
        expect(
            sound(45, false),
            "sound",
            "audio-volume-medium",
            "Sound: 45 %",
        );
        expect(
            sound(100, false),
            "sound",
            "audio-volume-high",
            "Sound: 100 %",
        );
        expect(
            sound(45, true),
            "sound",
            "audio-volume-muted",
            "Sound: muted",
        );

        let battery = |percentage: u32, charge: Charge, warning: BatteryWarning| {
            SystemUpdate::Power(PowerState {
                percentage,
                charge,
                warning,
                ..system.power.clone()
            })
        };
        let none = BatteryWarning::None;
        expect(
            battery(82, Charge::Discharging, none),
            "battery",
            "battery-level-80",
            "Battery: 82 %",
        );
        expect(
            battery(7, Charge::Discharging, BatteryWarning::Low),
            "battery",
            "battery-level-0",
            "Battery: 7 %, low",
        );
        expect(
            battery(55, Charge::Charging, none),
            "battery",
            "battery-level-50-charging",
            "Battery: 55 %, charging",
        );
        expect(
            battery(100, Charge::Full, none),
            "battery",
            "battery-level-100-charged",
            "Battery: 100 %, full",
        );

        let bluetooth = |powered: bool, connected: usize| {
            let device = |n: usize| BluetoothDevice {
                name: format!("Mouse {n}"),
                connected: true,
                ..BluetoothDevice::default()
            };
            SystemUpdate::Bluetooth(BluetoothState {
                powered,
                devices: (0..connected).map(device).collect(),
                ..system.bluetooth.clone()
            })
        };
        let active = "bluetooth-active";
        expect(
            bluetooth(false, 0),
            "bluetooth",
            "bluetooth-disabled",
            "Bluetooth: off",
        );
        expect(
            bluetooth(true, 1),
            "bluetooth",
            active,
            "Bluetooth: Mouse 0",
        );
        expect(
            bluetooth(true, 2),
            "bluetooth",
            active,
            "Bluetooth: 2 devices connected",
        );
    }
}
