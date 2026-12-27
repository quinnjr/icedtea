//! The pop-ups of the own icons: the network, the sound, the battery and Bluetooth.
//!
//! What one shows is what the [`Tray`] knows of the devices, and [`Open`], which is there only
//! while it is open. Each part of it has a height, so that the pop-up can be as high as they are
//! together ([`size`]).

use std::collections::BTreeSet;

use icedtea_contract::system::{
    BluetoothDevice, Charge, Connection, ConnectionKind, Link, PairingKind, PairingRequest,
    PeripheralKind, PowerState, Reach, SystemError, WifiNetwork, WifiSecurity,
};
use icedtea_ui::layout::Align;
use icedtea_ui::text::Ellipsize;
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{
    BoxExt, ImageExt, LabelExt, PasswordEntryExt, ScaleExt, ScrolledWindowExt, box_, button,
    button_from, entry, image_named, label, password_entry, scale, scrolled_window, switch,
};
use icedtea_ui::widgets::{Orientation, Policy};

use crate::panel::clamp_label;
use crate::system_client::{Secret, Setting, SystemCommands, Task};
use crate::tray::{Side, System, SystemUpdate, Tray, signal_image, sound_image};
use crate::tray_items::{Entry, EntryKind, ItemUpdate, Order};
use crate::tray_view::{PUT_BEHIND, TrayMsg, Wrap};

/// How wide each is, and what is around its parts: the padding and the border.
const WIDTH: i32 = 348;
const AROUND: i32 = 17;
const INNER: i32 = WIDTH - 2 * AROUND;
/// The highest. What is more is scrolled to.
const MOST: i32 = 560;
const ROW: i32 = 44;
/// An entry of a menu.
const ENTRY: i32 = 32;

/// How many percent a notch of the wheel is.
const WHEEL: f64 = 5.0;

/// The most of an answer to a device: that is a PIN.
const MAX_CODE: usize = 16;
/// The most of a passphrase that can be one: 64 hexadecimal digits.
const MAX_PASSPHRASE: usize = 64;

/// The ids of what takes text.
const PASSPHRASE: &str = "tray_passphrase";
const CODE: &str = "tray_code";
/// What has the keyboard first.
pub const FIRST: &str = "tray_first";

/// What there is while the pop-up of an icon is open, and goes with it.
#[derive(Clone, Debug, Default)]
pub struct Open {
    /// Whose it is.
    name: Option<String>,
    /// The row that shows more than its first line.
    unfolded: Option<String>,
    passphrase: Secret,
    /// Another number is another entry, which is empty.
    entry: u32,
    /// Why the last thing that was tried did not work, and for which row. The pop-up's own is its
    /// name.
    problem: Option<(String, &'static str)>,
    question: Option<PairingRequest>,
    code: String,
    /// The menu of another program's icon, once it has said it, and which of its menus are unfolded.
    menu: Option<Vec<Entry>>,
    menus: BTreeSet<i32>,
}

/// What is done in one.
#[derive(Clone, Debug, PartialEq)]
pub enum PopupMsg {
    Set(Setting, u32),
    /// Show more of this row, or no more.
    Unfold(String),
    Passphrase(Secret),
    /// Join the network of this row, with what was typed.
    Join(String),
    /// Do that, for this row.
    Do(String, Task),
    Code(String),
    /// The answer to the question.
    Answer(bool),
    /// This menu in a menu.
    Menu(i32),
    /// This entry of the menu: that closes it.
    Press(i32),
}

/// The pop-up of this icon is the one that is open now, or none is. Whatever went with the last
/// one is ended.
pub fn show(tray: &mut Tray, name: Option<&str>, commands: &dyn SystemCommands) {
    if tray.open.name.as_deref() == name {
        return;
    }
    let last = std::mem::take(&mut tray.open);
    if last.name.as_deref() == Some("bluetooth") {
        commands.set(Setting::Search, 0);
        // Nobody would see the next question.
        if last.question.is_some() {
            commands.run("", Task::CancelPairing);
        }
    }
    tray.open.name = name.map(str::to_string);
    match name {
        Some("network") if tray.is_on(Setting::Wifi) => commands.run("", Task::Scan),
        Some("bluetooth") if tray.is_on(Setting::Bluetooth) => commands.set(Setting::Search, 1),
        Some(name) if tray.items.contains_key(name) => commands.order(name, Order::OpenMenu),
        _ => {}
    }
}

/// Take news of the devices, and do what follows from it for the pop-up that is open. The id of
/// what is to have the keyboard then, if that is another.
pub fn news(
    tray: &mut Tray,
    update: SystemUpdate,
    commands: &dyn SystemCommands,
) -> Option<&'static str> {
    let mut focus = None;
    let was_on = tray.system.bluetooth.powered;
    let is_bluetooth = tray.open.name.as_deref() == Some("bluetooth");
    match &update {
        SystemUpdate::Question(question) => {
            if is_bluetooth {
                let mut question = question.clone();
                question.name = clamp_label(&question.name);
                question.code = question.code.chars().take(MAX_CODE).collect();
                let asks = [PairingKind::EnterPin, PairingKind::EnterPasskey];
                focus = asks.contains(&question.kind).then_some(CODE);
                tray.open.question = Some(question);
                tray.open.code = String::new();
            } else {
                commands.run("", Task::Answer(question.id, false, String::new()));
            }
        }
        SystemUpdate::Item(ItemUpdate::Menu(name, menu)) => {
            if tray.open.name.as_ref() == Some(name) {
                tray.open.menu = Some(menu.clone());
            }
        }
        SystemUpdate::Done(row, outcome) => {
            // The end of pairing is that of its questions.
            let asked = tray.open.question.as_ref();
            if asked.is_some_and(|question| device_row(&question.address) == *row) {
                tray.open.question = None;
            }
            match outcome {
                Err(err) if tray.open.name.is_some() && !row.is_empty() => {
                    tray.open.problem = Some((row.clone(), sentence(row, *err)));
                    if tray.open.unfolded.as_ref() == Some(row)
                        && network_of(tray, row).is_some_and(needs_passphrase)
                    {
                        focus = Some(PASSPHRASE);
                    }
                }
                _ => {}
            }
            if outcome.is_ok() && tray.open.unfolded.as_ref() == Some(row) {
                tray.open.unfolded = None;
            }
        }
        SystemUpdate::Set(setting, _, Err(err)) if *setting != Setting::Search => {
            if let Some(name) = tray.open.name.clone() {
                let sentence = sentence("", *err);
                tray.open.problem = Some((name, sentence));
            }
        }
        _ => {}
    }
    tray.apply(update);
    if is_bluetooth && !was_on && tray.system.bluetooth.powered {
        commands.set(Setting::Search, 1);
    }
    let rows = &tray.open.unfolded;
    if rows.as_ref().is_some_and(|row| !has_row(tray, row)) {
        fold(&mut tray.open);
    }
    focus
}

/// A turn of the wheel over the sound's icon, up or down.
pub fn wheel(tray: &mut Tray, notches: f64, commands: &dyn SystemCommands) {
    let now = f64::from(tray.value(Setting::Output));
    let to = (now + notches * WHEEL).max(0.0);
    // Louder than all is for the other tools, and stays as it is.
    let to = if notches > 0.0 {
        to.min(now.max(100.0))
    } else {
        to
    };
    if to != now {
        set(tray, Setting::Output, to as u32, commands);
    }
}

/// Have the sound off, or on again.
pub fn toggle_mute(tray: &mut Tray, commands: &dyn SystemCommands) {
    let value = u32::from(!tray.is_on(Setting::OutputMuted));
    set(tray, Setting::OutputMuted, value, commands);
}

fn set(tray: &mut Tray, setting: Setting, value: u32, commands: &dyn SystemCommands) {
    tray.wish(setting, value);
    commands.set(setting, value);
}

/// Why it did not work, in words.
fn sentence(row: &str, err: Option<SystemError>) -> &'static str {
    let is_radio = row.starts_with(NETWORK_ROW) || row.starts_with(DEVICE_ROW);
    match err {
        Some(SystemError::BadPassphrase) => "The password is wrong.",
        Some(SystemError::NotAvailable) => "The service for this is not running.",
        Some(SystemError::NotSupported) => "That can't be set up here.",
        Some(SystemError::NotFound) => "It is not there any more.",
        Some(SystemError::Refused) if row.starts_with(DEVICE_ROW) => "The device said no.",
        Some(SystemError::Refused) => "That is not allowed.",
        Some(SystemError::Busy) => "That is being done already.",
        Some(SystemError::TimedOut) if is_radio => "It did not answer. Is it near enough?",
        Some(SystemError::TimedOut) => "That took too long.",
        Some(SystemError::Failed) | None => "That did not work.",
    }
}

fn fold(open: &mut Open) {
    open.unfolded = None;
    open.passphrase = Secret::default();
    open.entry = open.entry.wrapping_add(1);
}

/// Do what the user wants. The id of what is to have the keyboard then, if that is another.
pub fn update(
    tray: &mut Tray,
    msg: PopupMsg,
    commands: &dyn SystemCommands,
) -> Option<&'static str> {
    match msg {
        PopupMsg::Set(setting, value) => {
            tray.open.problem = None;
            set(tray, setting, value, commands);
        }
        PopupMsg::Unfold(row) => {
            let is_other = tray.open.unfolded.as_ref() != Some(&row);
            fold(&mut tray.open);
            tray.open.problem = None;
            if is_other {
                let network = network_of(tray, &row);
                let asks = network.is_some_and(needs_passphrase);
                tray.open.unfolded = Some(row);
                return asks.then_some(PASSPHRASE);
            }
        }
        PopupMsg::Passphrase(passphrase) => tray.open.passphrase = passphrase,
        PopupMsg::Join(row) => {
            let network = network_of(tray, &row)?;
            let task = Task::Join {
                ssid: network.ssid.clone(),
                security: network.security,
                passphrase: std::mem::take(&mut tray.open.passphrase),
            };
            tray.open.entry = tray.open.entry.wrapping_add(1);
            begin(tray, row, task, commands);
        }
        PopupMsg::Do(row, task) => begin(tray, row, task, commands),
        PopupMsg::Code(code) => tray.open.code = code,
        PopupMsg::Answer(yes) => {
            let question = tray.open.question.take()?;
            let code = std::mem::take(&mut tray.open.code);
            commands.run("", Task::Answer(question.id, yes, code));
        }
        PopupMsg::Menu(id) => {
            if !tray.open.menus.remove(&id) {
                tray.open.menus.insert(id);
            }
        }
        PopupMsg::Press(id) => {
            if let Some(name) = &tray.open.name {
                commands.order(name, Order::Press(id));
            }
        }
    }
    None
}

fn begin(tray: &mut Tray, row: String, task: Task, commands: &dyn SystemCommands) {
    tray.open.problem = None;
    if tray.busy.insert(row.clone()) {
        commands.run(&row, task);
    }
}

// The rows.

const NETWORK_ROW: &str = "wifi ";
const DEVICE_ROW: &str = "device ";
const OUTPUTS: &str = "outputs";
const INPUTS: &str = "inputs";

fn network_row(network: &WifiNetwork) -> String {
    format!("{NETWORK_ROW}{:?} {:?}", network.security, network.ssid)
}

fn device_row(address: &str) -> String {
    format!("{DEVICE_ROW}{address}")
}

fn network_of<'a>(tray: &'a Tray, row: &str) -> Option<&'a WifiNetwork> {
    let mut networks = tray.system.network.networks.iter();
    networks.find(|network| network_row(network) == row)
}

fn has_row(tray: &Tray, row: &str) -> bool {
    !row.starts_with(NETWORK_ROW) || network_of(tray, row).is_some()
}

/// Whether one has to be typed: not for one that is saved.
fn needs_passphrase(network: &WifiNetwork) -> bool {
    network.uuid.is_empty() && network.security == WifiSecurity::Personal
}

/// A part of a pop-up, and how high it is.
struct Part<Msg>(View<Msg>, i32);

struct Parts<'a, Msg> {
    tray: &'a Tray,
    wrap: Wrap<Msg>,
    parts: Vec<Part<Msg>>,
    /// How many can be pressed as a whole.
    rows: u32,
}

/// How large the pop-up of an icon is.
#[must_use]
pub fn size(tray: &Tray, name: &str) -> (u32, u32) {
    let parts = parts::<TrayMsg>(tray, name, |msg| msg);
    let height: i32 = parts.iter().map(|part| part.1).sum();
    let height = height.min(MOST) + 2 * AROUND;
    (WIDTH.unsigned_abs(), height.unsigned_abs())
}

/// The pop-up of an icon.
pub fn view<Msg: Clone + 'static>(tray: &Tray, name: &str, wrap: Wrap<Msg>) -> View<Msg> {
    let parts = parts(tray, name, wrap).into_iter();
    let rows = parts.map(|Part(view, height)| view.height_request(height).halign(Align::Fill));
    let body = scrolled_window(box_(Orientation::Vertical, rows).width_request(INNER))
        .hscrollbar_policy(Policy::Never)
        .hexpand(true)
        .vexpand(true);
    box_(Orientation::Vertical, [body])
        .id("tray_popup")
        .halign(Align::Fill)
        .vexpand(true)
}

fn parts<Msg: Clone + 'static>(tray: &Tray, name: &str, wrap: Wrap<Msg>) -> Vec<Part<Msg>> {
    let mut parts = Parts {
        tray,
        wrap,
        parts: Vec::new(),
        rows: 0,
    };
    match name {
        "network" => parts.network(),
        "sound" => parts.sound(),
        "battery" => parts.battery(),
        "bluetooth" => parts.bluetooth(),
        _ => parts.other(name),
    }
    parts.parts
}

fn row<Msg: Clone + 'static>(parts: impl IntoIterator<Item = View<Msg>>) -> View<Msg> {
    let parts = parts.into_iter().map(|part| part.valign(Align::Center));
    box_(Orientation::Horizontal, parts)
        .spacing(12)
        .hexpand(true)
        .halign(Align::Fill)
}

fn small<Msg: Clone + 'static>(text: &str) -> View<Msg> {
    label(text)
        .class("dim")
        .ellipsize(Ellipsize::End)
        .xalign(0.0)
}

/// A name with what it is like below.
fn two_lines<Msg: Clone + 'static>(name: &str, state: &str) -> View<Msg> {
    let name = label(&clamp_label(name)).ellipsize(Ellipsize::End);
    let lines = [name.xalign(0.0), small(state)];
    box_(Orientation::Vertical, lines).hexpand(true)
}

impl<Msg: Clone + 'static> Parts<'_, Msg> {
    fn msg(&self, msg: PopupMsg) -> Msg {
        (self.wrap)(TrayMsg::Popup(msg))
    }

    fn add(&mut self, view: View<Msg>, height: i32) {
        self.parts.push(Part(view, height));
    }

    fn image(&self, name: &str) -> View<Msg> {
        image_named(name).pixel_size(16)
    }

    fn head(&mut self, title: &str, end: Option<View<Msg>>) {
        let title = label(title).class("title").xalign(0.0);
        let parts = std::iter::once(title.hexpand(true)).chain(end);
        self.add(row(parts), 40);
        let name = self.tray.open.name.clone().unwrap_or_default();
        self.problem(&name);
    }

    /// What went wrong with that row.
    fn problem(&mut self, row: &str) {
        let problem = self.tray.open.problem.as_ref();
        if let Some((_, sentence)) = problem.filter(|(of, _)| of == row) {
            let sentence = label(sentence)
                .id("tray_problem")
                .class("problem")
                .xalign(0.0);
            self.add(sentence, 28);
        }
    }

    fn sentence(&mut self, text: &str) {
        self.add(small(text).valign(Align::Center), 36);
    }

    fn line(&mut self) {
        let line = box_(Orientation::Horizontal, Vec::new()).class("line");
        let line = line.height_request(1).valign(Align::Center);
        let line = line.hexpand(true);
        self.add(box_(Orientation::Horizontal, [line]), 25);
    }

    fn switch(&self, name: &str, setting: Setting) -> View<Msg> {
        let wrap = self.wrap;
        let set = move |on: bool| PopupMsg::Set(setting, on.into());
        switch(self.tray.is_on(setting))
            .id(FIRST)
            .accessible_name(name)
            .on_toggle(move |on| wrap(TrayMsg::Popup(set(on))))
    }

    /// A row that is pressed as a whole.
    fn choice(&mut self, id: &str, content: View<Msg>, does: Option<PopupMsg>) {
        let is_busy = self.tray.busy.contains(id);
        let button = button_from(content)
            .key(id)
            .id(&format!("tray_row_{}", self.rows))
            .class("tray-row");
        self.rows += 1;
        let button = match does {
            Some(does) if !is_busy => button.on_click(self.msg(does)),
            _ => button.sensitive(false),
        };
        self.add(button, ROW);
        self.problem(id);
    }

    /// A slider with its value beside it.
    fn slider(&mut self, start: View<Msg>, name: &str, setting: Setting) {
        let wrap = self.wrap;
        let value = self.tray.value(setting);
        let least = u32::from(setting == Setting::Brightness);
        let set = move |to: f64| PopupMsg::Set(setting, to.round().clamp(0.0, 100.0) as u32);
        let slider = scale(f64::from(least), 100.0)
            .value(f64::from(value.min(100)))
            .draw_value(false)
            .accessible_name(name)
            .hexpand(true)
            .on_value_changed(move |to| wrap(TrayMsg::Popup(set(to))));
        let percent = label(&format!("{value} %")).width_request(46).xalign(1.0);
        self.add(row([start, slider, percent]), ROW);
    }

    fn mute(&self, name: &str, image: &str, setting: Setting) -> View<Msg> {
        let is_muted = self.tray.is_on(setting);
        let name = if is_muted {
            format!("{name}, muted")
        } else {
            format!("Mute {}", name.to_lowercase())
        };
        let content = if self.tray.has_images {
            self.image(image)
        } else {
            label(if is_muted { "Off" } else { "On" })
        };
        let button = button_from(content)
            .class("tray-row")
            .width_request(34)
            .height_request(34)
            .tooltip(&name)
            .accessible_name(&name)
            .on_click(self.msg(PopupMsg::Set(setting, (!is_muted).into())));
        if is_muted {
            button.class("active")
        } else {
            button
        }
    }

    /// The menu of another program's icon, below where it can be put.
    fn other(&mut self, name: &str) {
        let title = self.tray.icon(name).map_or("", |icon| icon.name.as_str());
        let title = label(&clamp_label(title)).ellipsize(Ellipsize::End);
        self.add(title.class("dim").xalign(0.0), 28);
        let (words, to) = match self.tray.side(name) {
            Some(Side::Behind) => ("Keep in the bar", Side::Bar),
            _ => (PUT_BEHIND, Side::Behind),
        };
        let words = label(words).xalign(0.0).hexpand(true);
        let put = button_from(words)
            .id(FIRST)
            .class("tray-row")
            .on_click((self.wrap)(TrayMsg::Move(name.to_string(), to)));
        self.add(put, ENTRY);
        let has_menu = self.tray.items.get(name).is_some_and(|item| item.has_menu);
        match &self.tray.open.menu {
            Some(entries) if !entries.is_empty() => {
                self.line();
                self.entries(entries, 0);
            }
            None if has_menu => self.sentence("One moment…"),
            _ => {}
        }
    }

    fn entries(&mut self, entries: &[Entry], level: i32) {
        for entry in entries {
            let is_unfolded = self.tray.open.menus.contains(&entry.id);
            let text = label(&entry.label).ellipsize(Ellipsize::End);
            let text = text.xalign(0.0).hexpand(true);
            let (mark, does) = match &entry.kind {
                EntryKind::Line => {
                    self.line();
                    continue;
                }
                EntryKind::Plain => (None, PopupMsg::Press(entry.id)),
                EntryKind::Check(is_on) => (
                    is_on.then_some("object-select-symbolic"),
                    PopupMsg::Press(entry.id),
                ),
                EntryKind::Menu(_) if is_unfolded => {
                    (Some("pan-up-symbolic"), PopupMsg::Menu(entry.id))
                }
                EntryKind::Menu(_) => (Some("pan-down-symbolic"), PopupMsg::Menu(entry.id)),
            };
            let mark = mark.map(|name| self.image(name));
            let content = row(std::iter::once(text).chain(mark)).margin(0, 0, 0, level * 16);
            let mut button = button_from(content)
                .key(format!("entry {level} {}", self.rows))
                .id(&format!("tray_entry_{}", entry.id))
                .class("tray-row");
            self.rows += 1;
            if matches!(entry.kind, EntryKind::Check(true)) {
                button = button.accessible_name(&format!("{}, on", entry.label));
            }
            let button = if entry.is_enabled {
                button.on_click(self.msg(does))
            } else {
                button.sensitive(false)
            };
            self.add(button, ENTRY);
            if let EntryKind::Menu(below) = &entry.kind
                && is_unfolded
            {
                self.entries(below, level + 1);
            }
        }
    }

    fn network(&mut self) {
        let state = &self.tray.system.network;
        if state.has_wifi {
            let switch = self.switch("Wi-Fi", Setting::Wifi);
            self.head("Wi-Fi", Some(switch.sensitive(!state.wifi_blocked)));
            self.wifi();
        } else {
            self.head("Network", None);
        }
        let is_shown = |it: &&Connection| {
            use ConnectionKind::{Mobile, Vpn, Wired};
            matches!(it.kind, Wired | Mobile | Vpn)
        };
        let others: Vec<_> = state.connections.iter().filter(is_shown).collect();
        if others.is_empty() {
            if !state.has_wifi {
                self.sentence("There is no network cable.");
            }
            return;
        }
        if state.has_wifi {
            self.line();
        }
        for other in others {
            let id = format!("connection {}", other.uuid);
            let image = match other.kind {
                ConnectionKind::Vpn => "network-vpn-symbolic",
                ConnectionKind::Mobile => "network-cellular-signal-good-symbolic",
                _ => "network-wired-symbolic",
            };
            let (about, task) = match other.link {
                _ if self.tray.busy.contains(&id) => ("One moment…", None),
                Link::On => ("Connected", Some(Task::Deactivate(other.uuid.clone()))),
                Link::Connecting => ("Connecting…", Some(Task::Deactivate(other.uuid.clone()))),
                Link::Off => ("Not connected", Some(Task::Activate(other.uuid.clone()))),
            };
            let content = row([self.image(image), two_lines(&other.name, about)]);
            let does = task.map(|task| PopupMsg::Do(id.clone(), task));
            self.choice(&id, content, does);
        }
    }

    fn wifi(&mut self) {
        let state = &self.tray.system.network;
        if state.wifi_blocked {
            self.sentence("A key or switch of this computer has it off.");
        } else if !self.tray.is_on(Setting::Wifi) {
            self.sentence("Wi-Fi is off.");
        } else if state.networks.is_empty() {
            self.sentence(if state.scanning {
                "Looking for networks…"
            } else {
                "No networks found."
            });
        } else {
            for network in &state.networks {
                self.network_row(network, state.reach);
            }
        }
    }

    fn network_row(&mut self, network: &WifiNetwork, reach: Reach) {
        let id = network_row(network);
        let is_saved = !network.uuid.is_empty();
        let is_open = network.security == WifiSecurity::Open;
        let cannot = matches!(
            network.security,
            WifiSecurity::Enterprise | WifiSecurity::Wep
        );
        let about = match network.link {
            Link::Connecting => "Connecting…",
            Link::On => match reach {
                Reach::Limited => "Connected, without internet",
                Reach::Portal => "Connected, a web page wants a login",
                _ => "Connected",
            },
            Link::Off if self.tray.busy.contains(&id) => "Connecting…",
            Link::Off if is_open => "Open, anyone can listen in",
            Link::Off if is_saved => "Saved",
            Link::Off if network.security == WifiSecurity::Enterprise => {
                "Needs a login, not supported yet"
            }
            Link::Off if network.security == WifiSecurity::Wep => {
                "Its protection is broken, so not used"
            }
            Link::Off => "Secured",
        };
        let does = match network.link {
            Link::On | Link::Connecting if is_saved => Some(PopupMsg::Unfold(id.clone())),
            Link::On | Link::Connecting => None,
            Link::Off if is_saved => {
                let task = Task::Activate(network.uuid.clone());
                Some(PopupMsg::Do(id.clone(), task))
            }
            Link::Off if cannot => None,
            Link::Off if needs_passphrase(network) => Some(PopupMsg::Unfold(id.clone())),
            Link::Off => Some(PopupMsg::Join(id.clone())),
        };
        let lock = (!is_open).then(|| self.image("system-lock-screen-symbolic"));
        let start = [
            self.image(signal_image(network.strength)),
            two_lines(&network.name, about),
        ];
        self.choice(&id, row(start.into_iter().chain(lock)), does);
        let is_unfolded = self.tray.open.unfolded.as_ref() == Some(&id);
        if !is_unfolded || self.tray.busy.contains(&id) {
            return;
        }
        if network.link != Link::Off {
            let leave = PopupMsg::Do(id, Task::Deactivate(network.uuid.clone()));
            let leave = button("Disconnect").on_click(self.msg(leave));
            self.add(row([leave.hexpand(true)]), ROW);
        } else if needs_passphrase(network) {
            let wrap = self.wrap;
            let join = PopupMsg::Join(id);
            let is_enough = self.tray.open.passphrase.expose().len() >= 8;
            // It is told nothing of the text, which would then be there once more.
            let field = password_entry("")
                .key(format!("passphrase {}", self.tray.open.entry))
                .id(PASSPHRASE)
                .placeholder("Password")
                .accessible_name("Password")
                .show_peek_icon(true)
                .hexpand(true)
                .on_change(move |text| {
                    let end = text.floor_char_boundary(MAX_PASSPHRASE);
                    wrap(TrayMsg::Popup(PopupMsg::Passphrase(Secret::new(
                        &text[..end],
                    ))))
                });
            let connect = button("Connect").class("suggested-action");
            let (field, connect) = if is_enough {
                let field = field.on(
                    icedtea_ui::view::EventKind::Activate,
                    icedtea_ui::view::Handler::Unit(self.msg(join.clone())),
                );
                (field, connect.on_click(self.msg(join)))
            } else {
                (field, connect.sensitive(false))
            };
            self.add(row([field, connect]), ROW);
        }
    }

    fn sound(&mut self) {
        let state = &self.tray.system.audio;
        self.head("Sound", None);
        self.devices(OUTPUTS, "Play on");
        let volume = if self.tray.is_on(Setting::OutputMuted) {
            0
        } else {
            self.tray.value(Setting::Output)
        };
        let mute = self.mute("Sound", sound_image(volume), Setting::OutputMuted);
        self.slider(mute, "Volume", Setting::Output);
        if !state.streams.is_empty() {
            self.line();
            self.add(small("Programs that play sound"), 20);
        }
        for stream in &state.streams {
            let app = if stream.app.is_empty() {
                "A program"
            } else {
                &stream.app
            };
            let app = clamp_label(app);
            let name = label(&app)
                .ellipsize(Ellipsize::End)
                .xalign(0.0)
                .width_request(74);
            let name = name.tooltip(&if stream.title.is_empty() {
                app.clone()
            } else {
                format!("{app}: {}", clamp_label(&stream.title))
            });
            self.slider(
                name,
                &format!("Volume of {app}"),
                Setting::Stream(stream.index),
            );
        }
        if !state.inputs.is_empty() {
            self.line();
            self.devices(INPUTS, "Record with");
            let image = if self.tray.is_on(Setting::InputMuted) {
                "microphone-sensitivity-muted-symbolic"
            } else {
                "microphone-sensitivity-high-symbolic"
            };
            let mute = self.mute("Microphone", image, Setting::InputMuted);
            self.slider(mute, "Volume of the microphone", Setting::Input);
        }
    }

    /// Which device is used, and the others below it once that is pressed.
    fn devices(&mut self, id: &str, words: &str) {
        let audio = &self.tray.system.audio;
        let devices = if id == OUTPUTS {
            &audio.outputs
        } else {
            &audio.inputs
        };
        let Some(in_use) = System::in_use(devices) else {
            return;
        };
        let name = |name: &str| clamp_label(if name.is_empty() { "Unnamed" } else { name });
        let content = two_lines(&name(&in_use.description), words);
        if devices.len() == 1 {
            self.add(content.valign(Align::Center), ROW);
            return;
        }
        let is_unfolded = self.tray.open.unfolded.as_deref() == Some(id);
        let arrow = self.image(if is_unfolded {
            "pan-up-symbolic"
        } else {
            "pan-down-symbolic"
        });
        let unfold = PopupMsg::Unfold(id.to_string());
        self.choice(id, row([content, arrow]), Some(unfold));
        if !is_unfolded {
            return;
        }
        for device in devices.iter().filter(|it| it.name != in_use.name) {
            let task = if id == OUTPUTS {
                Task::PlayOn(device.name.clone())
            } else {
                Task::RecordWith(device.name.clone())
            };
            let text = label(&name(&device.description)).ellipsize(Ellipsize::End);
            let other = button_from(text.xalign(0.0).hexpand(true))
                .key(format!("{id} {}", device.name))
                .class("tray-row")
                .on_click(self.msg(PopupMsg::Do(id.to_string(), task)));
            self.add(other, 36);
        }
    }

    fn battery(&mut self) {
        let state = &self.tray.system.power;
        let percent = state.percentage.min(100);
        let level = label(&format!("{percent} %")).class("title");
        self.head("Battery", Some(level));
        self.add(small(&time_left(state)), 20);
        let width = (INNER - 2) * percent as i32 / 100;
        let fill = box_(Orientation::Horizontal, Vec::new())
            .class("fill")
            .width_request(width)
            .height_request(6);
        let rest = box_(Orientation::Horizontal, Vec::new()).hexpand(true);
        let bar = box_(Orientation::Horizontal, [fill.valign(Align::Center), rest])
            .class("level")
            .height_request(8)
            .hexpand(true)
            .valign(Align::Center);
        self.add(box_(Orientation::Horizontal, [bar]), 34);
        self.profiles(state);
        if self.tray.system.brightness.available {
            self.line();
            let sun = self.image("display-brightness-symbolic");
            self.slider(sun, "Brightness", Setting::Brightness);
        }
        if !state.peripherals.is_empty() {
            self.line();
        }
        for it in &state.peripherals {
            let image = match it.kind {
                PeripheralKind::Mouse | PeripheralKind::Touchpad => "input-mouse-symbolic",
                PeripheralKind::Keyboard => "input-keyboard-symbolic",
                PeripheralKind::Phone => "phone-symbolic",
                PeripheralKind::Tablet => "input-tablet-symbolic",
                PeripheralKind::Gamepad => "input-gaming-symbolic",
                PeripheralKind::Headset => "audio-headset-symbolic",
                PeripheralKind::Speakers => "audio-speakers-symbolic",
                PeripheralKind::Other => "battery-symbolic",
            };
            let name = label(&clamp_label(&it.name)).ellipsize(Ellipsize::End);
            let more = if it.charging { ", charging" } else { "" };
            let level = label(&format!("{} %{more}", it.percentage.min(100)));
            let name = name.xalign(0.0).hexpand(true);
            self.add(row([self.image(image), name, level]), ROW);
        }
    }

    fn profiles(&mut self, state: &PowerState) {
        let known = [
            ("power-saver", "Save power"),
            ("balanced", "Balanced"),
            ("performance", "Fast"),
        ];
        let there = known
            .into_iter()
            .filter(|(name, _)| state.profiles.iter().any(|it| it == name));
        let choices: Vec<_> = there
            .map(|(name, words)| {
                let is_it = state.profile == name;
                let set = PopupMsg::Do("battery".to_string(), Task::Profile(name.to_string()));
                let choice = button(words)
                    .class("segment")
                    .hexpand(true)
                    .accessible_name(&if is_it {
                        format!("{words}, in use")
                    } else {
                        words.to_string()
                    })
                    .on_click(self.msg(set));
                if is_it {
                    choice.class("active")
                } else {
                    choice
                }
            })
            .collect();
        if choices.len() > 1 {
            let choices = box_(Orientation::Horizontal, choices).homogeneous(true);
            self.add(choices, 36);
        }
    }

    fn bluetooth(&mut self) {
        let state = &self.tray.system.bluetooth;
        let switch = self.switch("Bluetooth", Setting::Bluetooth);
        self.head("Bluetooth", Some(switch));
        if !self.tray.is_on(Setting::Bluetooth) {
            self.sentence("Bluetooth is off.");
            return;
        }
        for device in &state.devices {
            self.device(device);
        }
        // It may have gone from the list by now.
        let question = self.tray.open.question.as_ref();
        let is_there = |it: &PairingRequest| state.devices.iter().any(|d| d.address == it.address);
        if let Some(question) = question.filter(|it| !is_there(it)) {
            self.question(question);
        }
        if state.discovering {
            self.sentence("Looking for devices…");
        } else {
            let again =
                button("Look for devices").on_click(self.msg(PopupMsg::Set(Setting::Search, 1)));
            self.add(row([again.hexpand(true)]), ROW);
        }
    }

    fn device(&mut self, device: &BluetoothDevice) {
        let id = device_row(&device.address);
        let question = self.tray.open.question.as_ref();
        let question = question.filter(|it| it.address == device.address);
        let is_busy = self.tray.busy.contains(&id);
        let about = if question.is_some_and(|it| it.kind != PairingKind::Show) {
            "Waiting for your answer".to_string()
        } else if is_busy {
            "One moment…".to_string()
        } else if device.connected && device.has_battery {
            format!("Connected, battery {} %", device.battery.min(100))
        } else if device.connected {
            "Connected".to_string()
        } else if device.paired {
            "Not connected".to_string()
        } else {
            "New, click to connect".to_string()
        };
        let address = device.address.clone();
        let task = if device.connected {
            Task::Disconnect(address)
        } else if device.paired {
            Task::Connect(address)
        } else {
            Task::Pair(address)
        };
        let image = match device.icon.as_str() {
            "audio-headset" | "audio-headphones" => "audio-headphones-symbolic",
            "phone" => "phone-symbolic",
            "input-mouse" => "input-mouse-symbolic",
            "input-keyboard" => "input-keyboard-symbolic",
            "input-gaming" => "input-gaming-symbolic",
            "computer" => "computer-symbolic",
            "audio-card" => "audio-speakers-symbolic",
            _ => "bluetooth-active-symbolic",
        };
        let name = if device.name.is_empty() {
            &device.address
        } else {
            &device.name
        };
        let content = row([self.image(image), two_lines(name, &about)]);
        self.choice(&id, content, Some(PopupMsg::Do(id.clone(), task)));
        if let Some(question) = question {
            self.question(question);
        }
    }

    fn question(&mut self, question: &PairingRequest) {
        let (words, yes) = match question.kind {
            PairingKind::Compare => (
                "Does the device show this number too?",
                Some("Yes, connect"),
            ),
            PairingKind::Show => ("Type this on the device:", None),
            PairingKind::EnterPin => ("Which PIN does the device have?", Some("Connect")),
            PairingKind::EnterPasskey => ("Which number does the device show?", Some("Connect")),
            PairingKind::Authorize => ("Connect with this device?", Some("Yes, connect")),
        };
        let ask = label(words).id("tray_question").xalign(0.0);
        self.add(ask, 28);
        let wrap = self.wrap;
        match question.kind {
            PairingKind::Compare | PairingKind::Show => {
                let code = label(&in_groups(&question.code)).class("code");
                self.add(code.xalign(0.0), 48);
            }
            PairingKind::EnterPin | PairingKind::EnterPasskey => {
                let field = entry(&self.tray.open.code)
                    .key(format!("code {}", question.id))
                    .id(CODE)
                    .accessible_name(words)
                    .hexpand(true)
                    .on_change(move |text| {
                        let code = text.chars().take(MAX_CODE).collect();
                        wrap(TrayMsg::Popup(PopupMsg::Code(code)))
                    });
                self.add(row([field]), ROW);
            }
            PairingKind::Authorize => {}
        }
        let no = button("No").on_click(self.msg(PopupMsg::Answer(false)));
        let Some(yes) = yes else {
            // There is nothing to answer, but it can be ended.
            let task = PopupMsg::Do("bluetooth".to_string(), Task::CancelPairing);
            let end = button("Cancel").on_click(self.msg(task));
            self.add(row([end]), ROW);
            return;
        };
        let is_answer = match question.kind {
            PairingKind::EnterPin => !self.tray.open.code.is_empty(),
            PairingKind::EnterPasskey => {
                let code = &self.tray.open.code;
                (1..=6).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_digit())
            }
            _ => true,
        };
        let yes = button(yes).class("suggested-action");
        let yes = if is_answer {
            yes.on_click(self.msg(PopupMsg::Answer(true)))
        } else {
            yes.sensitive(false)
        };
        let rest = box_(Orientation::Horizontal, Vec::new()).hexpand(true);
        self.add(row([yes, no, rest]), ROW);
    }
}

/// `482913` as `482 913`.
fn in_groups(code: &str) -> String {
    if code.len() == 6 && code.is_ascii() {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_string()
    }
}

/// How long the battery lasts, or takes.
fn time_left(state: &PowerState) -> String {
    let (hours, minutes) = (state.minutes_left / 60, state.minutes_left % 60);
    let many = |count: u32, what: &str| match count {
        1 => format!("1 {what}"),
        _ => format!("{count} {what}s"),
    };
    let time = match (hours, minutes) {
        (0, 0) => None,
        (0, _) => Some(many(minutes, "minute")),
        (_, 0) => Some(many(hours, "hour")),
        _ => Some(format!(
            "{} {}",
            many(hours, "hour"),
            many(minutes, "minute")
        )),
    };
    let on_battery = |time: Option<String>| match time {
        Some(time) => format!("About {time} left"),
        None => "On battery".to_string(),
    };
    match (state.charge, time) {
        (Charge::Full, _) => "Full".to_string(),
        (Charge::Charging, Some(time)) => format!("Charging, full in about {time}"),
        (Charge::Charging, None) => "Charging".to_string(),
        (Charge::Holding, _) => "Plugged in, not charging".to_string(),
        (Charge::Empty, _) => "Empty".to_string(),
        (_, time) if state.on_battery => on_battery(time),
        _ => "Plugged in".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use icedtea_contract::system::{AudioDevice, AudioStream, BatteryWarning, BrightnessState};

    use super::*;
    use crate::tray::tests::laptop;

    #[derive(Default)]
    struct Told(Mutex<Vec<String>>);

    impl Told {
        fn all(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    impl SystemCommands for Told {
        fn set(&self, setting: Setting, value: u32) {
            self.0.lock().unwrap().push(format!("{setting:?} {value}"));
        }

        fn run(&self, row: &str, task: Task) {
            // A passphrase is not printed.
            let secret = match &task {
                Task::Join { passphrase, .. } => passphrase.expose().to_string(),
                _ => String::new(),
            };
            self.0
                .lock()
                .unwrap()
                .push(format!("[{row}] {task:?} {secret}").trim().to_string());
        }

        fn order(&self, name: &str, order: Order) {
            self.0.lock().unwrap().push(format!("{name} {order:?}"));
        }
    }

    fn tray() -> (Tray, Told) {
        let mut tray = Tray::default();
        let system = laptop();
        for news in [
            SystemUpdate::Audio(system.audio),
            SystemUpdate::Network(system.network),
            SystemUpdate::Bluetooth(system.bluetooth),
            SystemUpdate::Power(system.power),
        ] {
            tray.apply(news);
        }
        (tray, Told::default())
    }

    /// Mutation checks: have the daemon's states on the way count; keep a value that was not set;
    /// keep one that was, whatever comes later.
    #[test]
    fn a_slider_stays_where_it_was_put() {
        let (mut tray, told) = tray();
        let audio = |volume| {
            let mut audio = laptop().audio;
            audio.outputs[0].volume = volume;
            SystemUpdate::Audio(audio)
        };
        for value in [50, 60] {
            update(&mut tray, PopupMsg::Set(Setting::Output, value), &told);
        }
        assert_eq!(told.all(), ["Output 50", "Output 60"]);
        news(&mut tray, audio(50), &told);
        news(
            &mut tray,
            SystemUpdate::Set(Setting::Output, 50, Ok(())),
            &told,
        );
        news(&mut tray, audio(50), &told);
        assert_eq!(tray.value(Setting::Output), 60);
        assert_eq!(tray.icon("sound").unwrap().name, "Sound: 60 %");
        news(
            &mut tray,
            SystemUpdate::Set(Setting::Output, 60, Ok(())),
            &told,
        );
        assert_eq!(tray.value(Setting::Output), 60);
        news(&mut tray, audio(61), &told);
        assert_eq!(tray.value(Setting::Output), 61);

        update(&mut tray, PopupMsg::Set(Setting::Output, 5), &told);
        let failed = SystemUpdate::Set(Setting::Output, 5, Err(None));
        news(&mut tray, failed, &told);
        assert_eq!(tray.value(Setting::Output), 61);
    }

    /// Mutation checks: go past 100; take what is louder down to 100; go below nothing.
    #[test]
    fn the_wheel_stays_between_none_and_all() {
        let (mut tray, told) = tray();
        for (from, notches, to) in [(45, 1.0, 50), (45, -2.0, 35), (98, 1.0, 100), (3, -1.0, 0)] {
            tray.system.audio.outputs[0].volume = from;
            wheel(&mut tray, notches, &told);
            assert_eq!(told.all(), [format!("Output {to}")]);
            assert_eq!(tray.value(Setting::Output), to);
            news(
                &mut tray,
                SystemUpdate::Set(Setting::Output, to, Err(None)),
                &told,
            );
        }
        for (from, notches) in [(100, 1.0), (130, 1.0), (0, -1.0)] {
            tray.system.audio.outputs[0].volume = from;
            wheel(&mut tray, notches, &told);
            assert!(told.all().is_empty(), "{from}");
        }
    }

    fn secured() -> (Tray, Told, String) {
        let (mut tray, told) = tray();
        let network = WifiNetwork {
            ssid: b"Cafe".to_vec(),
            name: "Cafe".into(),
            security: WifiSecurity::Personal,
            strength: 40,
            ..WifiNetwork::default()
        };
        let row = network_row(&network);
        tray.system.network.networks.push(network);
        show(&mut tray, Some("network"), &told);
        assert_eq!(told.all(), ["[] Scan"]);
        (tray, told, row)
    }

    /// Mutation checks: keep the passphrase after a try, after another row was unfolded, or after
    /// the pop-up has closed; print it.
    #[test]
    fn a_passphrase_is_there_for_one_try() {
        let (mut tray, told, row) = secured();
        let typed = || PopupMsg::Passphrase(Secret::new("open sesame"));
        let unfold = || PopupMsg::Unfold(row.clone());
        assert_eq!(update(&mut tray, unfold(), &told), Some(PASSPHRASE));
        update(&mut tray, typed(), &told);
        assert!(!format!("{:?} {:?}", tray, typed()).contains("sesame"));
        let entry = tray.open.entry;
        update(&mut tray, PopupMsg::Join(row.clone()), &told);
        assert!(told.all()[0].ends_with(" open sesame"));
        assert!(tray.open.passphrase.is_empty() && tray.open.entry != entry);
        // Pressed once more while that is under way.
        update(&mut tray, PopupMsg::Join(row.clone()), &told);
        assert!(told.all().is_empty());
        let wrong = Err(Some(SystemError::BadPassphrase));
        let focus = news(&mut tray, SystemUpdate::Done(row.clone(), wrong), &told);
        assert_eq!(focus, Some(PASSPHRASE));
        let problem = tray.open.problem.clone();
        assert_eq!(problem, Some((row.clone(), "The password is wrong.")));

        update(&mut tray, typed(), &told);
        update(&mut tray, unfold(), &told);
        assert!(tray.open.passphrase.is_empty());
        update(&mut tray, unfold(), &told);
        update(&mut tray, typed(), &told);
        show(&mut tray, None, &told);
        assert!(tray.open.passphrase.is_empty());

        // The network goes while its row is unfolded.
        show(&mut tray, Some("network"), &told);
        update(&mut tray, unfold(), &told);
        update(&mut tray, typed(), &told);
        news(&mut tray, SystemUpdate::Network(laptop().network), &told);
        assert!(tray.open.passphrase.is_empty() && tray.open.unfolded.is_none());
    }

    /// Mutation checks: search on after it has closed; leave the question; say yes by itself.
    #[test]
    fn a_question_is_for_the_pop_up_and_ends_with_it() {
        let (mut tray, told) = tray();
        let question = |address: &str| {
            SystemUpdate::Question(PairingRequest {
                id: 7,
                address: address.into(),
                name: "Phone".into(),
                kind: PairingKind::Compare,
                code: "482913".into(),
            })
        };
        news(&mut tray, question("A"), &told);
        assert_eq!(told.all(), [r#"[] Answer(7, false, "")"#]);

        show(&mut tray, Some("bluetooth"), &told);
        assert_eq!(told.all(), ["Search 1"]);
        news(&mut tray, question("A"), &told);
        assert!(told.all().is_empty());
        update(&mut tray, PopupMsg::Answer(true), &told);
        assert_eq!(told.all(), [r#"[] Answer(7, true, "")"#]);
        news(&mut tray, question("A"), &told);
        news(
            &mut tray,
            SystemUpdate::Done(device_row("A"), Ok(())),
            &told,
        );
        assert!(tray.open.question.is_none(), "it is paired");
        news(&mut tray, question("A"), &told);
        show(&mut tray, None, &told);
        assert_eq!(told.all(), ["Search 0", "[] CancelPairing"]);

        // Off, and on again while it is open.
        let bluetooth = |powered| {
            let mut state = laptop().bluetooth;
            state.powered = powered;
            SystemUpdate::Bluetooth(state)
        };
        news(&mut tray, bluetooth(false), &told);
        show(&mut tray, Some("bluetooth"), &told);
        assert!(told.all().is_empty());
        news(&mut tray, bluetooth(true), &told);
        assert_eq!(told.all(), ["Search 1"]);
    }

    #[test]
    fn the_time_left_is_said_in_words() {
        let mut state = laptop().power;
        let mut said = |charge, minutes| {
            (state.charge, state.minutes_left) = (charge, minutes);
            time_left(&state)
        };
        let left = Charge::Discharging;
        assert_eq!(said(left, 220), "About 3 hours 40 minutes left");
        assert_eq!(said(left, 61), "About 1 hour 1 minute left");
        assert_eq!(said(left, 120), "About 2 hours left");
        assert_eq!(said(left, 0), "On battery");
        assert_eq!(
            said(Charge::Charging, 5),
            "Charging, full in about 5 minutes"
        );
        assert_eq!(said(Charge::Holding, 0), "Plugged in, not charging");
    }

    /// However much there is, it fits on a small screen, and what is there has room.
    #[test]
    fn a_pop_up_is_as_high_as_its_parts() {
        let (mut tray, _) = tray();
        let heights = |tray: &Tray| {
            ["network", "sound", "battery", "bluetooth"].map(|name| size(tray, name).1)
        };
        let before = heights(&tray);
        let audio = &mut tray.system.audio;
        audio.inputs.push(AudioDevice::default());
        audio.streams = vec![AudioStream::default(); 40];
        let network = tray.system.network.networks[0].clone();
        tray.system.network.networks.push(network);
        tray.system.brightness = BrightnessState {
            available: true,
            ..BrightnessState::default()
        };
        tray.system.power.warning = BatteryWarning::Low;
        tray.system
            .bluetooth
            .devices
            .push(BluetoothDevice::default());
        let after = heights(&tray);
        assert!(
            after
                .iter()
                .zip(before)
                .all(|(after, before)| *after > before)
        );
        assert_eq!(after[1], (MOST + 2 * AROUND).unsigned_abs());
    }
}
