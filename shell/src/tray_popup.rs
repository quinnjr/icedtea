//! The pop-ups of the own icons: the network, the sound, the battery and Bluetooth.
//!
//! What one shows is what the [`Tray`] knows of the devices, and [`Open`], which is there only
//! while it is open. Each part of it has a height, so that the pop-up can be as high as they are
//! together ([`size`]).

use std::collections::BTreeSet;

use icedtea_contract::system::{
    BluetoothDevice, Charge, Connection, ConnectionKind, Link, NetworkState, PairingKind,
    PairingRequest, PeripheralKind, PowerState, Reach, SystemError, WifiNetwork, WifiSecurity,
};
use icedtea_ui::layout::Align;
use icedtea_ui::text::Ellipsize;
use icedtea_ui::view::builders::{
    BoxExt, ImageExt, LabelExt, PasswordEntryExt, ScaleExt, ScrolledWindowExt, box_, button,
    button_from, entry, image_named, label, password_entry, scale, scrolled_window, switch,
};
use icedtea_ui::view::{EventKind, Handler, View};
use icedtea_ui::widgets::{Orientation, Policy};
use icedtea_ui::window::keyboard::{KeyEvent, Mods};
use icedtea_ui::window::pointer::BTN_RIGHT;
use xkbcommon::xkb::keysyms;

use crate::panel::clamp_label;
use crate::system_client::{Secret, Setting, SystemCommands, Task};
use crate::tray::{Side, System, SystemUpdate, Tray, signal_image, sound_image};
use crate::tray_items::{Entry, EntryKind, ItemUpdate, Order};
use crate::tray_view::{PUT_BEHIND, TrayMsg, Wrap};

/// How wide each is, and what is around its parts: the padding and the border.
const WIDTH: i32 = 348;
const AROUND: i32 = 17;
const INNER: i32 = WIDTH - 2 * AROUND;
/// How wide each of two buttons is that share a row, within its padding.
const HALF: i32 = (INNER - 12) / 2 - 34;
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
/// The least that one has.
const MIN_PASSPHRASE: usize = 8;
/// The most bytes of a network's name.
const MAX_SSID: usize = 32;

/// The ids of what takes text.
const PASSPHRASE: &str = "tray_passphrase";
const CODE: &str = "tray_code";
const SSID: &str = "tray_ssid";
/// What has the keyboard first.
pub const FIRST: &str = "tray_first";
/// The first of what else can be done with a row.
const MORE: &str = "tray_more_of_row";
/// Leaves what is in use as it is.
const KEEP: &str = "tray_keep";

/// What there is while the pop-up of an icon is open, and goes with it.
#[derive(Clone, Debug, Default)]
pub struct Open {
    /// Whose it is.
    name: Option<String>,
    /// The row that shows more than its first line.
    unfolded: Option<String>,
    /// It was unfolded for what else can be done with it: to forget it.
    is_menu: bool,
    /// It is in use, so the user is asked whether to forget it.
    is_asked: bool,
    /// The saved network whose password was wrong: it asks for another one.
    refused: Option<String>,
    /// The name of a network that does not tell it.
    ssid: String,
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
    /// Show what else can be done with this row, or no more.
    More(String),
    /// Ask whether to forget what this row is for.
    Ask(String),
    Passphrase(Secret),
    Ssid(String),
    /// Join the network of this row, with what was typed.
    Join(String),
    /// Join the one whose name was typed.
    JoinHidden,
    /// Do that, for this row.
    Do(String, Task),
    Code(String),
    /// The answer to the question of this number.
    Answer(u64, bool),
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
    if let SystemUpdate::Done(row, _) = &update
        && let Some(task) = tray.next.remove(row)
    {
        // The user wants something else by now, and the row is busy until that is done. If the
        // last choice failed that is not said: it is no longer wanted.
        commands.run(row, task);
        return None;
    }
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
        SystemUpdate::Item(ItemUpdate::NoMenu(name)) => {
            if tray.open.name.as_ref() == Some(name) && tray.open.menu.is_none() {
                tray.open.menu = Some(Vec::new());
                tray.open.problem = Some((name.clone(), "Its menu does not come."));
            }
        }
        SystemUpdate::Done(row, outcome) => {
            // The end of pairing is that of its questions.
            let asked = tray.open.question.as_ref();
            if asked.is_some_and(|question| device_row(&question.address) == *row) {
                tray.open.question = None;
            }
            if let Err(err) = outcome
                && tray.open.name.is_some()
                && !row.is_empty()
            {
                tray.open.problem = Some((row.clone(), sentence(row, *err)));
                let network = network_of(tray, row);
                let is_saved = network.is_some_and(|it| !it.uuid.is_empty());
                let is_secured = network.is_some_and(|it| it.security == WifiSecurity::Personal);
                if is_saved && is_secured && *err == Some(SystemError::BadPassphrase) {
                    tray.open.refused = Some(row.clone());
                    // Not while the user is at another one.
                    if tray.open.unfolded.is_none() {
                        tray.open.unfolded = Some(row.clone());
                    }
                }
                let is_unfolded = tray.open.unfolded.as_ref() == Some(row) && !tray.open.is_menu;
                if is_unfolded && (row == HIDDEN || asks_passphrase(tray, row)) {
                    focus = Some(PASSPHRASE);
                }
            }
            if outcome.is_ok() {
                if tray.open.unfolded.as_ref() == Some(row) {
                    fold(&mut tray.open);
                }
                if tray.open.refused.as_ref() == Some(row) {
                    tray.open.refused = None;
                }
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
    let is_radio = row.starts_with(NETWORK_ROW) || row.starts_with(DEVICE_ROW) || row == HIDDEN;
    match err {
        Some(SystemError::NotFound) if row == HIDDEN => "No network answers to that name.",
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
    open.is_menu = false;
    open.is_asked = false;
    open.ssid = String::new();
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
            let is_shown = tray.open.unfolded.as_ref() == Some(&row);
            let is_used = network_of(tray, &row).is_some_and(|it| it.link != Link::Off);
            let has_own = is_used || asks_passphrase(tray, &row);
            let is_other = !is_shown || (tray.open.is_menu && has_own);
            fold(&mut tray.open);
            tray.open.problem = None;
            if is_other {
                let focus = if row == HIDDEN {
                    Some(SSID)
                } else {
                    asks_passphrase(tray, &row).then_some(PASSPHRASE)
                };
                tray.open.unfolded = Some(row);
                return focus;
            }
        }
        PopupMsg::More(row) => {
            let is_other = tray.open.unfolded.as_ref() != Some(&row) || !tray.open.is_menu;
            fold(&mut tray.open);
            tray.open.problem = None;
            if is_other {
                (tray.open.unfolded, tray.open.is_menu) = (Some(row), true);
                return Some(MORE);
            }
        }
        PopupMsg::Ask(row) => {
            if tray.open.is_menu && tray.open.unfolded.as_ref() == Some(&row) {
                tray.open.is_asked = true;
                return Some(KEEP);
            }
        }
        PopupMsg::Passphrase(passphrase) => tray.open.passphrase = passphrase,
        PopupMsg::Ssid(ssid) => tray.open.ssid = ssid,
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
        PopupMsg::JoinHidden => {
            let task = Task::JoinHidden {
                ssid: tray.open.ssid.clone().into_bytes(),
                passphrase: std::mem::take(&mut tray.open.passphrase),
            };
            tray.open.entry = tray.open.entry.wrapping_add(1);
            begin(tray, HIDDEN.to_string(), task, commands);
        }
        PopupMsg::Do(row, task) => begin(tray, row, task, commands),
        PopupMsg::Code(code) => tray.open.code = code,
        PopupMsg::Answer(id, yes) => {
            // Another one may have come just before the press.
            let question = tray.open.question.take_if(|question| question.id == id)?;
            let code = std::mem::take(&mut tray.open.code);
            commands.run("", Task::Answer(question.id, yes, code));
        }
        PopupMsg::Menu(id) => {
            if !tray.open.menus.remove(&id) {
                tray.open.menus.insert(id);
                // Some fill it only now.
                if let Some(name) = &tray.open.name {
                    commands.order(name, Order::Unfold(id));
                }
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
    } else if matches!(
        task,
        Task::PlayOn(_) | Task::RecordWith(_) | Task::Profile(_)
    ) {
        // Of these the last one chosen counts. All else can't be pressed until then.
        tray.next.insert(row, task);
    }
}

// The rows.

const NETWORK_ROW: &str = "wifi ";
const DEVICE_ROW: &str = "device ";
/// The one for a network that does not tell its name.
const HIDDEN: &str = "hidden network";
const OUTPUTS: &str = "outputs";
const INPUTS: &str = "inputs";

fn network_row(network: &WifiNetwork) -> String {
    format!("{NETWORK_ROW}{:?} {:?}", network.security, network.ssid)
}

fn device_row(address: &str) -> String {
    format!("{DEVICE_ROW}{address}")
}

/// Whether this row is for a Bluetooth device.
#[must_use]
pub fn is_device(row: &str) -> bool {
    row.starts_with(DEVICE_ROW)
}

fn network_of<'a>(tray: &'a Tray, row: &str) -> Option<&'a WifiNetwork> {
    let mut networks = tray.system.network.networks.iter();
    networks.find(|network| network_row(network) == row)
}

fn has_row(tray: &Tray, row: &str) -> bool {
    if let Some(address) = row.strip_prefix(DEVICE_ROW) {
        let mut devices = tray.system.bluetooth.devices.iter();
        return devices.any(|device| device.address == address);
    }
    !row.starts_with(NETWORK_ROW) || network_of(tray, row).is_some()
}

/// Whether the network of this row asks for a password: not if one is saved, unless that is wrong.
fn asks_passphrase(tray: &Tray, row: &str) -> bool {
    network_of(tray, row).is_some_and(|network| {
        let is_refused = tray.open.refused.as_deref() == Some(row);
        network.security == WifiSecurity::Personal && (network.uuid.is_empty() || is_refused)
    })
}

/// Why there can be no networks, with the switch for Wi-Fi on or not.
fn why_no_networks(state: &NetworkState, is_on: bool) -> Option<&'static str> {
    if state.wifi_blocked {
        Some("A key or switch of this computer has it off.")
    } else if !is_on {
        Some("Wi-Fi is off.")
    } else if !state.enabled {
        Some("Networking is off.")
    } else {
        None
    }
}

/// Whether a key asks for what else there is.
fn is_menu_key(key: &KeyEvent) -> bool {
    let is_f10 = key.keysym.raw() == keysyms::KEY_F10 && key.mods.contains(Mods::SHIFT);
    key.pressed && (is_f10 || key.keysym.raw() == keysyms::KEY_Menu)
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
        self.choice_with(id, content, does, false);
    }

    /// One that may have more to it, for the right button and the Menu key.
    fn choice_with(
        &mut self,
        id: &str,
        content: View<Msg>,
        does: Option<PopupMsg>,
        has_more: bool,
    ) {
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
        let button = if has_more && !is_busy {
            let more = self.msg(PopupMsg::More(id.to_string()));
            let (pressed, wrap) = (more.clone(), self.wrap);
            button
                .on_pointer_up_with_button(move |_, _, button| match button {
                    BTN_RIGHT => pressed.clone(),
                    _ => wrap(TrayMsg::Left),
                })
                .on_key(move |key| is_menu_key(key).then(|| more.clone()))
        } else {
            button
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
        self.problem(name);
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

    /// The button below a row: what it does, by which words.
    fn below(&mut self, words: &str, does: PopupMsg) {
        let button = button(words).id(MORE).hexpand(true);
        self.add(row([button.on_click(self.msg(does))]), ROW);
    }

    /// To forget what this row is for. One in use is asked about first, as a slip would cost it. The
    /// question stays if it is used no longer: what forgets it would come where "Keep" was.
    fn forget(&mut self, id: &str, words: &str, does: Task, is_used: bool, question: &str) {
        let does = PopupMsg::Do(id.to_string(), does);
        if !is_used && !self.tray.open.is_asked {
            self.below(words, does);
            return;
        }
        // What keeps it comes where this one was, so a double click forgets nothing.
        if !self.tray.open.is_asked {
            let ask = self.msg(PopupMsg::Ask(id.to_string()));
            let ask = button(words).id(MORE).on_click(ask);
            let rest = box_(Orientation::Horizontal, Vec::new()).hexpand(true);
            self.add(row([ask.width_request(HALF), rest]), ROW);
            return;
        }
        let question = label(question).id("tray_sure").wrap(true).xalign(0.0);
        self.add(row([question.hexpand(true)]), 44);
        let yes = button(words).id(MORE).on_click(self.msg(does));
        let keep = self.msg(PopupMsg::More(id.to_string()));
        let keep = button("Keep").id(KEEP).on_click(keep);
        let both = [keep, yes].map(|button| button.width_request(HALF));
        self.add(row(both), ROW);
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
        if !state.enabled {
            if !state.has_wifi {
                self.sentence("Networking is off.");
            }
            return;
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
        if let Some(why) = why_no_networks(state, self.tray.is_on(Setting::Wifi)) {
            self.sentence(why);
        } else {
            if state.networks.is_empty() {
                self.sentence(if state.scanning {
                    "Looking for networks…"
                } else {
                    "No networks found."
                });
            }
            for network in &state.networks {
                self.network_row(network, state.reach);
            }
            self.hidden_row();
        }
    }

    /// For a network that does not tell its name.
    fn hidden_row(&mut self) {
        let is_busy = self.tray.busy.contains(HIDDEN);
        let content = if is_busy {
            two_lines("Other network…", "Connecting…")
        } else {
            label("Other network…").xalign(0.0).hexpand(true)
        };
        let content = row([self.image("network-wireless-signal-none-symbolic"), content]);
        self.choice(HIDDEN, content, Some(PopupMsg::Unfold(HIDDEN.to_string())));
        if is_busy || self.tray.open.unfolded.as_deref() != Some(HIDDEN) {
            return;
        }
        let wrap = self.wrap;
        let name = entry(&self.tray.open.ssid)
            .id(SSID)
            .placeholder("Name of the network")
            .accessible_name("Name of the network")
            .hexpand(true)
            .on_change(move |text| {
                let end = text.floor_char_boundary(MAX_SSID);
                wrap(TrayMsg::Popup(PopupMsg::Ssid(text[..end].to_string())))
            });
        self.add(row([name]), ROW);
        // One without a password has none here.
        let length = self.tray.open.passphrase.expose().len();
        let is_enough = length == 0 || length >= MIN_PASSPHRASE;
        let is_named = !self.tray.open.ssid.is_empty();
        self.passphrase_field(PopupMsg::JoinHidden, is_named && is_enough);
    }

    /// A field for a password, and the button that joins with it.
    fn passphrase_field(&mut self, join: PopupMsg, can_join: bool) {
        let wrap = self.wrap;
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
        let (field, connect) = if can_join {
            let join = self.msg(join);
            let field = field.on(EventKind::Activate, Handler::Unit(join.clone()));
            (field, connect.on_click(join))
        } else {
            (field, connect.sensitive(false))
        };
        self.add(row([field, connect]), ROW);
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
            Link::Off if asks_passphrase(self.tray, &id) => Some(PopupMsg::Unfold(id.clone())),
            Link::Off if is_saved => {
                let task = Task::Activate(network.uuid.clone());
                Some(PopupMsg::Do(id.clone(), task))
            }
            Link::Off if cannot => None,
            Link::Off => Some(PopupMsg::Join(id.clone())),
        };
        let lock = (!is_open).then(|| self.image("system-lock-screen-symbolic"));
        let start = [
            self.image(signal_image(network.strength)),
            two_lines(&network.name, about),
        ];
        self.choice_with(&id, row(start.into_iter().chain(lock)), does, is_saved);
        let is_unfolded = self.tray.open.unfolded.as_ref() == Some(&id);
        if !is_unfolded || self.tray.busy.contains(&id) {
            return;
        }
        if self.tray.open.is_menu && is_saved {
            let name = clamp_label(&network.name);
            let question = if is_open {
                format!("Forget {name}? It is in use now.")
            } else {
                format!("Forget {name}? It needs its password again.")
            };
            let forget = Task::Forget(network.uuid.clone());
            self.forget(&id, "Forget", forget, network.link != Link::Off, &question);
        } else if network.link != Link::Off {
            let leave = Task::Deactivate(network.uuid.clone());
            self.below("Disconnect", PopupMsg::Do(id, leave));
        } else if asks_passphrase(self.tray, &id) {
            let length = self.tray.open.passphrase.expose().len();
            self.passphrase_field(PopupMsg::Join(id), length >= MIN_PASSPHRASE);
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
        // Which one it is can be seen on some devices.
        let about = if self.is_one_of_a_name(&device.address, &device.name) {
            format!("{about}, {}", device.address)
        } else {
            about
        };
        let content = row([self.image(image), two_lines(name, &about)]);
        let does = PopupMsg::Do(id.clone(), task);
        self.choice_with(&id, content, Some(does), device.paired);
        if self.tray.open.unfolded.as_ref() == Some(&id) && !is_busy {
            let name = clamp_label(name);
            let question = format!("Remove {name}? It has to be paired again.");
            let remove = Task::Remove(device.address.clone());
            self.forget(&id, "Remove", remove, device.connected, &question);
        }
        if let Some(question) = question {
            self.question(question);
        }
    }

    /// Whether another device than the one at `address` has this name.
    fn is_one_of_a_name(&self, address: &str, name: &str) -> bool {
        let mut devices = self.tray.system.bluetooth.devices.iter();
        !name.is_empty() && devices.any(|it| it.address != address && it.name == name)
    }

    fn question(&mut self, question: &PairingRequest) {
        let mut devices = self.tray.system.bluetooth.devices.iter();
        let in_list = devices.find(|it| it.address == question.address);
        // Below its row it is clear who asks, unless two have that name.
        if in_list.is_none_or(|it| self.is_one_of_a_name(&it.address, &it.name)) {
            let address = clamp_label(&question.address);
            let who = if question.name.is_empty() {
                address
            } else {
                format!("{} ({address})", question.name)
            };
            let who = label(&who).id("tray_who_asks").wrap(true).xalign(0.0);
            self.add(row([who.hexpand(true)]), 40);
        }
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
        let is_answer = match question.kind {
            PairingKind::EnterPin => !self.tray.open.code.is_empty(),
            PairingKind::EnterPasskey => {
                let code = &self.tray.open.code;
                (1..=6).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_digit())
            }
            _ => true,
        };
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
                let field = if is_answer {
                    let answer = self.msg(PopupMsg::Answer(question.id, true));
                    field.on(EventKind::Activate, Handler::Unit(answer))
                } else {
                    field
                };
                self.add(row([field]), ROW);
            }
            PairingKind::Authorize => {}
        }
        let no = button("No").on_click(self.msg(PopupMsg::Answer(question.id, false)));
        let Some(yes) = yes else {
            // There is nothing to answer, but it can be ended.
            let task = PopupMsg::Do("bluetooth".to_string(), Task::CancelPairing);
            let end = button("Cancel").on_click(self.msg(task));
            self.add(row([end]), ROW);
            return;
        };
        let yes = button(yes).class("suggested-action");
        let yes = if is_answer {
            yes.on_click(self.msg(PopupMsg::Answer(question.id, true)))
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
pub(crate) mod tests {
    use std::sync::Mutex;

    use icedtea_contract::system::{AudioDevice, AudioStream, BatteryWarning, BrightnessState};

    use super::*;
    use crate::tray::tests::laptop;

    #[derive(Default)]
    pub(crate) struct Told(Mutex<Vec<String>>);

    impl Told {
        pub(crate) fn all(&self) -> Vec<String> {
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
                Task::Join { passphrase, .. } | Task::JoinHidden { passphrase, .. } => {
                    passphrase.expose().to_string()
                }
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

    /// A network that is saved goes by what is saved, until that is wrong. Then it asks for
    /// another password, until one was right.
    // Mutation checks: try what is saved again; open the field over the one of another network;
    // go on asking after it was right.
    #[test]
    fn a_saved_password_that_is_wrong_is_asked_for() {
        let (mut tray, told, row) = secured();
        tray.system.network.networks.last_mut().unwrap().uuid = "9".into();
        let mut other = tray.system.network.networks.last().unwrap().clone();
        (other.ssid, other.uuid) = (b"Other".to_vec(), String::new());
        let other_row = network_row(&other);
        tray.system.network.networks.push(other);
        assert!(!asks_passphrase(&tray, &row));
        let begin = || PopupMsg::Do(row.clone(), Task::Activate("9".into()));
        let wrong = || SystemUpdate::Done(row.clone(), Err(Some(SystemError::BadPassphrase)));

        update(&mut tray, begin(), &told);
        update(&mut tray, PopupMsg::Unfold(other_row.clone()), &told);
        assert_eq!(news(&mut tray, wrong(), &told), None);
        assert_eq!(tray.open.unfolded.as_ref(), Some(&other_row));
        update(&mut tray, PopupMsg::Unfold(other_row), &told);
        update(&mut tray, begin(), &told);
        assert_eq!(news(&mut tray, wrong(), &told), Some(PASSPHRASE));
        assert_eq!(tray.open.unfolded.as_ref(), Some(&row));

        told.all();
        let typed = PopupMsg::Passphrase(Secret::new("open sesame"));
        update(&mut tray, typed, &told);
        update(&mut tray, PopupMsg::Join(row.clone()), &told);
        assert!(told.all()[0].ends_with(" open sesame"));
        news(&mut tray, SystemUpdate::Done(row.clone(), Ok(())), &told);
        assert!(tray.open.unfolded.is_none() && !asks_passphrase(&tray, &row));
        // Another way for it to fail is not about the password.
        update(&mut tray, begin(), &told);
        let far = SystemUpdate::Done(row.clone(), Err(Some(SystemError::NotFound)));
        assert_eq!(news(&mut tray, far, &told), None);
        assert!(tray.open.unfolded.is_none() && !asks_passphrase(&tray, &row));
    }

    /// Mutation checks: drop what is chosen meanwhile; do both; do it for what is not a choice.
    #[test]
    fn the_last_choice_counts_while_another_is_on_its_way() {
        let (mut tray, told) = tray();
        show(&mut tray, Some("sound"), &told);
        let choose = |name: &str| PopupMsg::Do(OUTPUTS.into(), Task::PlayOn(name.into()));
        for name in ["a", "b", "c"] {
            update(&mut tray, choose(name), &told);
        }
        assert_eq!(told.all(), [r#"[outputs] PlayOn("a")"#]);
        // It is done although the pop-up has closed.
        show(&mut tray, None, &told);
        let done = || SystemUpdate::Done(OUTPUTS.into(), Err(None));
        news(&mut tray, done(), &told);
        assert_eq!(told.all(), [r#"[outputs] PlayOn("c")"#]);
        assert!(tray.busy.contains(OUTPUTS) && tray.open.problem.is_none());
        news(&mut tray, done(), &told);
        assert!(told.all().is_empty() && tray.busy.is_empty());

        let pair = || PopupMsg::Do(device_row("A"), Task::Pair("A".into()));
        update(&mut tray, pair(), &told);
        update(&mut tray, pair(), &told);
        news(
            &mut tray,
            SystemUpdate::Done(device_row("A"), Ok(())),
            &told,
        );
        assert_eq!(told.all(), [r#"[device A] Pair("A")"#]);
    }

    /// Mutation checks: keep its name for the next one; keep the password; let the pop-up of a
    /// network that has gone be.
    #[test]
    fn a_network_is_joined_by_its_name() {
        let (mut tray, told, _) = secured();
        let unfold = || PopupMsg::Unfold(HIDDEN.into());
        assert_eq!(update(&mut tray, unfold(), &told), Some(SSID));
        update(&mut tray, PopupMsg::Ssid("Attic".into()), &told);
        let typed = PopupMsg::Passphrase(Secret::new("open sesame"));
        update(&mut tray, typed, &told);
        update(&mut tray, PopupMsg::JoinHidden, &told);
        let ssid = format!("{:?}", b"Attic".to_vec());
        let task = format!("[{HIDDEN}] JoinHidden {{ ssid: {ssid}, passphrase: Secret }}");
        assert_eq!(told.all(), [format!("{task} open sesame")]);
        let far = SystemUpdate::Done(HIDDEN.into(), Err(Some(SystemError::NotFound)));
        assert_eq!(news(&mut tray, far, &told), Some(PASSPHRASE));
        let sentence = tray.open.problem.as_ref().map(|it| it.1);
        assert_eq!(sentence, Some("No network answers to that name."));
        assert_eq!(tray.open.ssid, "Attic", "it can be mended");
        assert!(tray.open.passphrase.is_empty());
        update(&mut tray, unfold(), &told);
        assert!(tray.open.ssid.is_empty() && tray.open.unfolded.is_none());

        assert_eq!(
            update(&mut tray, PopupMsg::More(device_row("A")), &told),
            Some(MORE)
        );
        news(&mut tray, SystemUpdate::Audio(laptop().audio), &told);
        assert!(tray.open.unfolded.is_none(), "there is no such device");
    }

    /// A click on the network in use is for leaving it, and the right button for forgetting it.
    /// Mutation checks: close what the other has opened; ask at once; go on asking.
    #[test]
    fn what_is_in_use_is_left_or_forgotten() {
        let (mut tray, told, row) = secured();
        let network = tray.system.network.networks.last_mut().unwrap();
        (network.uuid, network.link) = ("9".into(), Link::On);
        let is = |tray: &Tray| {
            let open = &tray.open;
            (open.unfolded.is_some(), open.is_menu, open.is_asked)
        };
        let more = || PopupMsg::More(row.clone());
        let ask = || PopupMsg::Ask(row.clone());
        update(&mut tray, PopupMsg::Unfold(row.clone()), &told);
        assert_eq!(update(&mut tray, ask(), &told), None);
        assert_eq!(is(&tray), (true, false, false));
        assert_eq!(update(&mut tray, more(), &told), Some(MORE));
        assert_eq!(is(&tray), (true, true, false));
        assert_eq!(update(&mut tray, ask(), &told), Some(KEEP));
        assert_eq!(is(&tray), (true, true, true));
        update(&mut tray, PopupMsg::Unfold(row.clone()), &told);
        assert_eq!(is(&tray), (true, false, false));
        for msg in [more(), ask(), more()] {
            update(&mut tray, msg, &told);
        }
        assert_eq!(is(&tray), (false, false, false), "it is kept");
        assert!(told.all().is_empty());
    }

    /// What was asked stays asked, with all in its place, when the connection drops meanwhile.
    /// Mutation checks: go by the connection alone; for networks, or for devices.
    #[test]
    fn a_question_outlives_the_connection() {
        let (mut tray, told, row) = secured();
        let link = |tray: &mut Tray, link| {
            let network = tray.system.network.networks.last_mut().unwrap();
            (network.uuid, network.link) = ("9".into(), link);
        };
        link(&mut tray, Link::On);
        update(&mut tray, PopupMsg::More(row.clone()), &told);
        update(&mut tray, PopupMsg::Ask(row), &told);
        let asked = size(&tray, "network");
        link(&mut tray, Link::Off);
        assert_eq!(size(&tray, "network"), asked, "a network");

        let (mut tray, told) = self::tray();
        tray.system.bluetooth.powered = true;
        tray.system.bluetooth.devices = vec![BluetoothDevice {
            address: "A".into(),
            name: "Mouse".into(),
            paired: true,
            connected: true,
            ..BluetoothDevice::default()
        }];
        update(&mut tray, PopupMsg::More(device_row("A")), &told);
        let before = size(&tray, "bluetooth");
        update(&mut tray, PopupMsg::Ask(device_row("A")), &told);
        let asked = size(&tray, "bluetooth");
        assert_ne!(asked, before, "control");
        tray.system.bluetooth.devices[0].connected = false;
        assert_eq!(size(&tray, "bluetooth"), asked, "a device");
    }

    /// Mutation checks: wait for ever; drop the menu that is there.
    #[test]
    fn a_menu_that_does_not_come_is_told_of() {
        let (mut tray, told) = tray();
        let none = || SystemUpdate::Item(ItemUpdate::NoMenu("app:mail".into()));
        news(&mut tray, none(), &told);
        assert!(tray.open.problem.is_none(), "it is not open");
        tray.open.name = Some("app:mail".into());
        news(&mut tray, none(), &told);
        assert!(tray.open.problem.is_some());
        assert_eq!(tray.open.menu, Some(Vec::new()));
    }

    /// Mutation checks: name nobody; name each.
    #[test]
    fn two_devices_of_one_name_are_told_apart() {
        let (mut tray, _) = tray();
        let device = |address: &str, name: &str| BluetoothDevice {
            address: address.into(),
            name: name.into(),
            ..BluetoothDevice::default()
        };
        tray.system.bluetooth.devices = vec![
            device("A", "Phone"),
            device("B", "Phone"),
            device("C", "Mouse"),
            device("D", ""),
            device("E", ""),
        ];
        let parts = Parts::<TrayMsg> {
            tray: &tray,
            wrap: |msg| msg,
            parts: Vec::new(),
            rows: 0,
        };
        let devices = &tray.system.bluetooth.devices;
        let alike = devices
            .iter()
            .map(|it| parts.is_one_of_a_name(&it.address, &it.name));
        let alike: Vec<bool> = alike.collect();
        assert_eq!(alike, [true, true, false, false, false]);
    }

    #[test]
    fn what_is_off_is_said() {
        let mut state = laptop().network;
        assert_eq!(why_no_networks(&state, true), None);
        assert_eq!(why_no_networks(&state, false), Some("Wi-Fi is off."));
        state.enabled = false;
        assert_eq!(why_no_networks(&state, true), Some("Networking is off."));
        state.wifi_blocked = true;
        let blocked = Some("A key or switch of this computer has it off.");
        assert_eq!(why_no_networks(&state, true), blocked);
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
        update(&mut tray, PopupMsg::Answer(6, true), &told);
        assert!(told.all().is_empty(), "that was for another question");
        update(&mut tray, PopupMsg::Answer(7, true), &told);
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
