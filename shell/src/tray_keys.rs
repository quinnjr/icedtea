//! The notification area for the keyboard: a surface of its own above the end of the bar, that its
//! shortcut opens and closes.
//!
//! The bar has no keyboard, and a popup of it gets one only by a click. This gets it as the start
//! menu does: it is a layer surface that has the keyboard for as long as it is there, on a thread
//! of its own, and the compositor holds what is typed until then (`compositor/src/start_menu.rs`).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use icedtea_contract::system::PairingRequest;
use icedtea_registry_schema::tray::Places;
use icedtea_ui::layout::Rect;
use icedtea_ui::view::{App, Cmd, Inbox, InboxSender, PopupEvent, View};
use icedtea_ui::window::keyboard::KeyEvent;
use icedtea_ui::window::popup::{PopupAnchorPoint, PopupKey, Positioner};
use icedtea_ui::window::{LayerSpec, Role, SurfaceSpec};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use xkbcommon::xkb;

use crate::panel::{LauncherStage, Msg};
use crate::system_client::{Setting, SystemCommands};
use crate::tray::{Side, SystemUpdate, Target, Tray};
use crate::tray_items::{ItemUpdate, Order};
use crate::tray_popup::{self, Focus, PopupMsg};
use crate::tray_view::{self, TrayMsg};

/// What the surface is told: by the bar, and by the user.
#[derive(Clone, Debug)]
pub enum KeysMsg {
    System(Arc<SystemUpdate>),
    /// The icons are there now.
    Places(Places),
    Tray(TrayMsg),
    LookChanged,
    Popup(PopupEvent),
    /// Escape while there is a popup, or the button of an icon that was chosen: only that goes.
    ClosePopup,
    Close,
}

/// Opens a surface of this number for the icons there are, and says how to reach it. It tells the
/// bar [`Msg::TrayKeysShown`] and in the end [`Msg::TrayKeysClosed`], whatever becomes of it. It comes
/// on screen only if it may enter the stage.
pub type Start = Box<dyn Fn(u64, &Tray, &Arc<LauncherStage>) -> Option<InboxSender<KeysMsg>>>;

/// What the bar knows of the surface. There is one at a time: the next waits for the last to go.
#[derive(Default)]
pub struct Keys {
    /// Without it nothing opens.
    pub start: Option<Start>,
    /// As for the start menu, but these surfaces have numbers of their own.
    stage: Arc<LauncherStage>,
    /// That of the last one.
    number: u64,
    live: Option<InboxSender<KeysMsg>>,
    is_open: bool,
    is_shown: bool,
    /// Another is to open once the last has gone.
    waits: bool,
    /// The event of the shortcut that asked for it, until that is answered.
    asked: Option<u64>,
    /// The last question of a device that came while the surface was there.
    question: Option<u64>,
    unanswered: Option<u64>,
}

impl Keys {
    /// Whether it is open or about to be.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.is_open
    }

    #[must_use]
    pub fn is_shown(&self) -> bool {
        self.is_shown
    }

    /// Whether it can still go without having come on screen: it does not come then. It may be there
    /// without having said so yet.
    pub fn withdraw(&self) -> bool {
        !self.is_shown && (self.waits || self.stage.withdraw(self.number))
    }

    /// A device asks something. Whether that is for the surface, which may still be on its way,
    /// or going.
    pub fn takes(&mut self, question: &PairingRequest) -> bool {
        if self.live.is_some() {
            self.question = Some(question.id);
        }
        self.live.is_some()
    }

    /// The question that a surface which has gone may have left without an answer.
    pub fn left(&mut self) -> Option<u64> {
        self.unanswered.take()
    }

    /// Something that was begun has ended, and so has any question about it.
    pub fn done(&mut self) {
        self.question = None;
    }

    /// Open it, for the shortcut of this event. Whether it comes.
    pub fn open(&mut self, tray: &Tray, event: u64) -> bool {
        let has_icons = [Side::Bar, Side::Behind]
            .into_iter()
            .any(|side| !tray.shown(side).is_empty());
        if self.start.is_none() || !has_icons {
            return false;
        }
        (self.is_open, self.asked) = (true, Some(event));
        self.waits = self.live.is_some();
        if !self.waits {
            self.begin(tray);
        }
        true
    }

    fn begin(&mut self, tray: &Tray) {
        self.number += 1;
        self.live = self
            .start
            .as_ref()
            .and_then(|start| start(self.number, tray, &self.stage));
    }

    pub fn close(&mut self) {
        (self.is_open, self.is_shown, self.waits) = (false, false, false);
        self.asked = None;
        self.stage.withdraw(self.number);
        self.tell(KeysMsg::Close);
    }

    /// Tell the surface, if there is one.
    pub fn tell(&self, news: KeysMsg) {
        if let Some(live) = &self.live {
            // It is on its way out if it does not hear.
            let _ = live.send(news);
        }
    }

    /// It is on screen. The event to answer, if one asked for it.
    pub fn shown(&mut self, number: u64) -> Option<u64> {
        if number != self.number || !self.is_open || self.waits {
            return None;
        }
        self.is_shown = true;
        self.asked.take()
    }

    /// It has gone, and the next may come. The event to answer, if that asked for one that never
    /// was on screen.
    pub fn closed(&mut self, number: u64, tray: &Tray) -> Option<u64> {
        if number != self.number {
            return None;
        }
        self.live = None;
        self.unanswered = self.question.take();
        if std::mem::take(&mut self.waits) {
            self.begin(tray);
            return None;
        }
        (self.is_open, self.is_shown) = (false, false);
        self.asked.take()
    }
}

/// Says that the surface has gone when it is dropped, so also after a panic.
struct Ends(u64, InboxSender<Msg>);

impl Drop for Ends {
    fn drop(&mut self) {
        let _ = self.1.send(Msg::TrayKeysClosed(self.0));
    }
}

/// Opens it for the bar behind `bar`, which is at that edge.
pub fn starter(bar: InboxSender<Msg>, is_at_top: bool, commands: Arc<dyn SystemCommands>) -> Start {
    Box::new(move |number, tray, stage| {
        let ends = Ends(number, bar.clone());
        let (bar, commands) = (bar.clone(), Arc::clone(&commands));
        let (inbox, reach) = match Inbox::new() {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(%err, "no inbox for the notification area");
                return None;
            }
        };
        let tray = tray.for_another_surface();
        let stage = Arc::clone(stage);
        let started = std::thread::Builder::new()
            .name("tray-surface".into())
            .spawn(move || run(ends, bar, tray, is_at_top, inbox, commands, stage));
        if let Err(err) = started {
            tracing::warn!(%err, "no thread for the notification area");
            return None;
        }
        Some(reach)
    })
}

fn spec(is_at_top: bool, size: (u32, u32)) -> SurfaceSpec {
    let edge = if is_at_top {
        zwlr_layer_surface_v1::Anchor::Top
    } else {
        zwlr_layer_surface_v1::Anchor::Bottom
    };
    SurfaceSpec {
        role: Role::Layer(LayerSpec {
            layer: zwlr_layer_shell_v1::Layer::Top,
            anchor: zwlr_layer_surface_v1::Anchor::Right | edge,
            margin: [0, 0, 0, 0],
            exclusive_zone: 0,
            keyboard: zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
        }),
        size,
        // A layer surface has no `namespace` field: `title` is the namespace.
        title: icedtea_contract::TRAY_NAMESPACE.to_string(),
        app_id: "org.icedtea.Tray".to_string(),
    }
}

fn run(
    ends: Ends,
    bar: InboxSender<Msg>,
    tray: Tray,
    is_at_top: bool,
    inbox: Inbox<KeysMsg>,
    commands: Arc<dyn SystemCommands>,
    stage: Arc<LauncherStage>,
) {
    let window = icedtea_ui::window::Window::open(
        spec(is_at_top, tray_view::keys_size(&tray)),
        crate::style::sheet_in(&crate::style::look(), crate::style::For::Panel),
        icedtea_ui::text::FontDatabase::new(),
    );
    let number = ends.0;
    let window = match window {
        Ok(mut window) => {
            window.show_if(move || stage.enter(number));
            window
        }
        Err(err) => {
            crate::note_end("opening the notification area", &err.into());
            return;
        }
    };
    let look_tx = inbox.sender();
    let _listening = crate::style::on_change(move || drop(look_tx.send(KeysMsg::LookChanged)));
    let first = tray_view::beside_in_keys(&tray, 0, 0).unwrap_or_default();
    let moved_tx = bar.clone();
    let model = KeysModel::new(tray, commands, move |places| {
        let _ = moved_tx.send(Msg::TrayKeysMoved(places));
    });
    let boxes = Rc::clone(&model.boxes);
    let shared = Rc::clone(&model.tray);
    let mut is_shown = false;
    let mut app = App::new(model, update, view)
        .with_sheet_from(crate::style::following(crate::style::For::Panel))
        .with_inbox(inbox)
        .with_autofocus_id(&format!("{}{first}", tray_view::ICON_ID))
        .with_popups_dismissed_by_press(true)
        .on_popup(|event| Some(KeysMsg::Popup(event)))
        .on_frame(move |window| {
            if !std::mem::replace(&mut is_shown, true) {
                let _ = bar.send(Msg::TrayKeysShown(number));
            }
            let tray = shared.borrow();
            let shown = [Side::Bar, Side::Behind].map(|side| tray.shown(side));
            let place = |name: &str| {
                let allocation = window.allocation(&format!("{}{name}", tray_view::ICON_ID))?;
                Some((name.to_string(), allocation.border_box))
            };
            let places = shown.iter().flatten().filter_map(|(name, _)| place(name));
            *boxes.borrow_mut() = places.collect();
        });
    // Only a harness sets it.
    if let Some(report) = std::env::var_os("ICEDTEA_PROBE_REPORT") {
        app = app.with_probe_report(std::path::PathBuf::from(report).with_extension("tray"));
    }
    if let Err(err) = app.run(window) {
        crate::note_end("the notification area", &err);
    }
    // After the surface has gone.
    drop(ends);
}

/// The surface's own copy of what the bar has, which is told of all news.
struct KeysModel {
    tray: Rc<RefCell<Tray>>,
    popup: Option<PopupKey>,
    /// Whose popup is open, or about to be.
    popup_of: Option<String>,
    /// The icon that is pressed is that one's: the press closes it, and the click does no more.
    closes: bool,
    /// The icon that was clicked, until its program has said something to that.
    activates: Option<String>,
    commands: Arc<dyn SystemCommands>,
    /// Where the icons are, as of the last frame.
    boxes: Rc<RefCell<BTreeMap<String, Rect>>>,
    moved: Box<dyn Fn(Places)>,
}

impl KeysModel {
    fn new(
        mut tray: Tray,
        commands: Arc<dyn SystemCommands>,
        moved: impl Fn(Places) + 'static,
    ) -> Self {
        tray.focused = tray_view::beside_in_keys(&tray, 0, 0);
        KeysModel {
            tray: Rc::new(RefCell::new(tray)),
            popup: None,
            popup_of: None,
            closes: false,
            activates: None,
            commands,
            boxes: Rc::default(),
            moved: Box::new(moved),
        }
    }

    /// The keyboard to what had it, or to the first icon.
    fn focus(&self) -> Cmd<KeysMsg> {
        let mut tray = self.tray.borrow_mut();
        let has = tray.focused.take().filter(|name| tray.icon(name).is_some());
        tray.focused = has.or_else(|| tray_view::beside_in_keys(&tray, 0, 0));
        tray.focused.as_deref().map_or(Cmd::None, tray_view::focus)
    }

    /// The icons are others now, or elsewhere. Of them `chosen` had its button below them, which
    /// may have the keyboard.
    fn changed(&mut self, chosen: Option<&str>) -> Cmd<KeysMsg> {
        if let Some(name) = &self.popup_of {
            let tray = self.tray.borrow();
            let size = tray_popup::size(&tray, name);
            // It has the keyboard, and goes by the same news.
            return match self.popup {
                Some(key) if tray.icon(name).is_some() => Cmd::ResizePopup(key, size),
                Some(key) => Cmd::ClosePopup(key),
                None => Cmd::None,
            };
        }
        {
            let tray = self.tray.borrow();
            let focused = tray.focused.as_deref();
            let is_there = focused.is_some_and(|name| tray.icon(name).is_some());
            if is_there && tray.chosen.as_deref() == chosen {
                return Cmd::None;
            }
        }
        match self.focus() {
            Cmd::None => Cmd::Quit,
            focus => focus,
        }
    }

    /// The program of this icon has a click, or refused it.
    fn activated(&mut self, name: &str, is_done: bool) -> Cmd<KeysMsg> {
        // What was done since is newer.
        if self.activates.take_if(|it| it == name).is_none() || self.popup_of.is_some() {
            return Cmd::None;
        }
        let has_menu = self.tray.borrow().items.get(name).map(|item| item.has_menu);
        if is_done || has_menu != Some(true) {
            return Cmd::Quit;
        }
        self.open(name.to_string())
    }

    fn open(&mut self, name: String) -> Cmd<KeysMsg> {
        let Some(anchor) = self.boxes.borrow().get(&name).copied() else {
            return Cmd::None;
        };
        if self.popup_of.is_some() {
            return Cmd::None;
        }
        self.popup_of = Some(name.clone());
        let size = tray_popup::size(&self.tray.borrow(), &name);
        let tray = Rc::clone(&self.tray);
        Cmd::OpenPopup {
            anchor: PopupAnchorPoint::Rect(anchor),
            positioner: Positioner::menu(anchor, size),
            // Escape closes it, which is the toolkit's.
            view: Rc::new(move || tray_popup::view(&tray.borrow(), &name, KeysMsg::Tray)),
        }
    }
}

fn is_escape(key: &KeyEvent) -> bool {
    key.pressed && key.keysym.raw() == xkb::keysyms::KEY_Escape
}

/// What a key does that an icon has no use for, without a popup, and with one. The toolkit has
/// closed that by the time this hears of the key, so it goes by what was there before.
fn closes(key: &KeyEvent) -> Option<KeysMsg> {
    is_escape(key).then_some(KeysMsg::Close)
}

fn closes_popup(key: &KeyEvent) -> Option<KeysMsg> {
    is_escape(key).then_some(KeysMsg::ClosePopup)
}

fn update(m: &mut KeysModel, msg: KeysMsg) -> Cmd<KeysMsg> {
    let cmd = take(m, msg);
    // Its search and questions end with a popup, and so with the surface.
    let shown = match &cmd {
        Cmd::Quit => None,
        _ => m.popup_of.as_deref(),
    };
    tray_popup::show(&mut m.tray.borrow_mut(), shown, &*m.commands);
    cmd
}

fn take(m: &mut KeysModel, msg: KeysMsg) -> Cmd<KeysMsg> {
    let chosen = m.tray.borrow().chosen.clone();
    match msg {
        KeysMsg::System(news) => {
            let news = Arc::unwrap_or_clone(news);
            if let SystemUpdate::Item(ItemUpdate::Activated(name, is_done)) = &news {
                return m.activated(name, *is_done);
            }
            let focus = tray_popup::news(&mut m.tray.borrow_mut(), news, &*m.commands);
            Cmd::Batch(vec![m.changed(chosen.as_deref()), Focus::cmd(focus)])
        }
        KeysMsg::Places(places) => {
            let mut tray = m.tray.borrow_mut();
            let side = tray.focused.as_deref().and_then(|name| tray.side(name));
            tray.place(places);
            let is_elsewhere = tray.focused.as_deref().and_then(|name| tray.side(name)) != side;
            drop(tray);
            // It has another button there.
            if is_elsewhere && m.popup_of.is_none() {
                m.tray.borrow_mut().chosen = None;
                return m.focus();
            }
            m.changed(chosen.as_deref())
        }
        KeysMsg::Tray(msg) => update_tray(m, msg),
        KeysMsg::LookChanged => Cmd::None,
        KeysMsg::Popup(PopupEvent::Opened(key)) => {
            m.popup = Some(key);
            // It may be another size by now.
            let resize = m.changed(None);
            let name = m.popup_of.as_deref();
            let focus = name.and_then(|name| tray_popup::first(&m.tray.borrow(), name));
            Cmd::Batch(vec![resize, Focus::cmd(focus)])
        }
        KeysMsg::Popup(_) => {
            (m.popup, m.popup_of) = (None, None);
            m.focus()
        }
        KeysMsg::ClosePopup => match m.popup.take() {
            Some(key) => {
                m.popup_of = None;
                Cmd::Batch(vec![Cmd::ClosePopup(key), m.focus()])
            }
            None => {
                let chosen = m.tray.borrow_mut().chosen.take();
                chosen.map_or(Cmd::None, |_| m.focus())
            }
        },
        KeysMsg::Close => Cmd::Quit,
    }
}

fn update_tray(m: &mut KeysModel, msg: TrayMsg) -> Cmd<KeysMsg> {
    let mut tray = m.tray.borrow_mut();
    let has_moved = match msg {
        TrayMsg::Pressed(name) => {
            m.closes = m.popup_of.as_ref() == Some(&name);
            return Cmd::None;
        }
        TrayMsg::Clicked(_) if std::mem::take(&mut m.closes) => return Cmd::None,
        TrayMsg::Clicked(name) => {
            tray.focused = Some(name.clone());
            let is_for_program = tray_view::is_for_program(&tray, &name);
            drop(tray);
            if is_for_program {
                // It goes once the program has the click, or has nothing but a menu.
                m.commands.order(&name, Order::Activate(0, 0));
                m.activates = Some(name);
                return Cmd::None;
            }
            return m.open(name);
        }
        TrayMsg::Middle(name) => {
            m.commands.order(&name, Order::Secondary(0, 0));
            return Cmd::None;
        }
        TrayMsg::Scroll(name, down) => {
            m.commands.order(&name, Order::Scroll(down));
            return Cmd::None;
        }
        TrayMsg::Menu(name) => {
            // Where it can be put is in the menu that its program has for it.
            if tray.items.contains_key(&name) {
                drop(tray);
                return m.open(name);
            }
            tray.chosen = Some(name);
            false
        }
        TrayMsg::MenuHere => {
            let focused = tray.focused.clone().unwrap_or_default();
            if tray.items.contains_key(&focused) {
                drop(tray);
                return m.open(focused);
            }
            tray.chosen = tray.focused.clone();
            let side = tray.chosen.as_deref().and_then(|name| tray.side(name));
            return Cmd::FocusId(tray_view::move_id(side.unwrap_or(Side::Bar)).to_string());
        }
        TrayMsg::Move(name, side) => {
            tray.chosen = None;
            tray.focused = Some(name.clone());
            tray.put(&name, &Target::End(side))
        }
        TrayMsg::Focused(name) => {
            tray.focused = Some(name);
            return Cmd::None;
        }
        TrayMsg::Go(columns, rows) => {
            let to = tray_view::beside_in_keys(&tray, columns, rows);
            return to.map_or(Cmd::None, |name| tray_view::focus(&name));
        }
        TrayMsg::Step(step) => {
            let name = tray.focused.clone().unwrap_or_default();
            tray.step(&name, step)
        }
        TrayMsg::Wheel(notches) => {
            tray_popup::wheel(&mut tray, Setting::Output, notches, &*m.commands);
            return Cmd::None;
        }
        TrayMsg::Mute => {
            tray_popup::toggle_mute(&mut tray, &*m.commands);
            return Cmd::None;
        }
        TrayMsg::Popup(msg) => {
            let is_pressed = matches!(msg, PopupMsg::Press(_));
            let focus = tray_popup::update(&mut tray, msg, &*m.commands);
            drop(tray);
            if is_pressed {
                return Cmd::Quit;
            }
            return Cmd::Batch(vec![m.changed(None), Focus::cmd(focus)]);
        }
        // With a pointer the icons can be dragged here too.
        msg => tray_view::drag(&mut tray, msg),
    };
    if has_moved {
        (m.moved)(tray.places.clone());
    }
    drop(tray);
    // It was moved from its own popup.
    let close = m.popup.take().map(Cmd::ClosePopup);
    if close.is_some() {
        m.popup_of = None;
    }
    if has_moved || close.is_some() {
        Cmd::Batch(close.into_iter().chain([m.focus()]).collect())
    } else {
        Cmd::None
    }
}

fn view(m: &KeysModel) -> View<KeysMsg> {
    let has_more = m.popup_of.is_some() || m.tray.borrow().chosen.is_some();
    let other_key = if has_more { closes_popup } else { closes };
    tray_view::keys(&m.tray.borrow(), KeysMsg::Tray, other_key)
}

#[cfg(test)]
mod tests {
    use icedtea_contract::system::PairingKind;

    use super::*;
    use crate::tray::tests::tray;
    use crate::tray_items::Item;
    use crate::tray_popup::tests::Told;

    fn model() -> (KeysModel, Arc<Told>) {
        let told = Arc::new(Told::default());
        let commands = Arc::clone(&told) as Arc<dyn SystemCommands>;
        let mut tray = tray();
        for (name, has_menu) in [("app:mail", true), ("app:chat", false)] {
            let item = Item {
                name: name.into(),
                icon: String::new(),
                pixels: None,
                is_passive: false,
                is_menu: false,
                has_menu,
            };
            tray.apply(SystemUpdate::Item(ItemUpdate::Is(name.into(), item)));
        }
        let m = KeysModel::new(tray, commands, |_| ());
        let all = ["network", "app:mail", "app:chat"];
        let boxes = all.map(|name| (name.to_string(), Rect::new(0.0, 0.0, 40.0, 40.0)));
        m.boxes.borrow_mut().extend(boxes);
        (m, told)
    }

    /// An icon of pixels costs this surface no more than it does the bar.
    // Mutation check: make its picture for each view.
    #[test]
    fn an_icon_of_pixels_costs_nothing_while_it_stays() {
        use crate::tray::tests::{hover, laptop, mail, middle_of, updates, work_of};
        use icedtea_ui::view::{ScriptStep, Work};
        let _alone = crate::style::tests::alone();
        let red = [200, 0, 0, 255];
        let made = || {
            let (m, _) = model();
            m.tray.borrow_mut().apply(mail(red));
            m
        };
        let size = tray_view::keys_size(&made().tray.borrow());
        let app = || {
            App::new(made(), update, view)
                .with_sheet_from(crate::style::following(crate::style::For::Panel))
        };
        let same = || {
            let news = updates(laptop()).into_iter().chain([mail(red)]);
            news.map(|it| ScriptStep::Message(system(it))).collect()
        };
        assert_eq!(work_of(app, size, &[], same), Work::default());
        let at = middle_of(app(), size, "tray_icon_app:mail");
        let work = work_of(app, size, &[], || hover(at));
        assert_eq!(work.layouts, 0);
        assert!(work.paints > 0, "it lights up");
        let initial = middle_of(app(), size, "tray_icon_app:chat");
        assert_eq!(work_of(app, size, &[], || hover(initial)), work);
    }

    fn system(news: SystemUpdate) -> KeysMsg {
        KeysMsg::System(Arc::new(news))
    }

    fn focused(cmd: &Cmd<KeysMsg>) -> Option<String> {
        match cmd {
            Cmd::FocusId(id) => Some(id.clone()),
            Cmd::Batch(all) => all.iter().filter_map(focused).next_back(),
            _ => None,
        }
    }

    /// Escape takes the button below the icons away, and the icon has the keyboard again.
    // Mutation checks: do nothing; leave the button; close all.
    #[test]
    fn escape_goes_from_the_button_to_its_icon() {
        let (mut m, _) = model();
        for name in ["network", "bluetooth"] {
            update(&mut m, KeysMsg::Tray(TrayMsg::Focused(name.into())));
            update(&mut m, KeysMsg::Tray(TrayMsg::MenuHere));
            let cmd = update(&mut m, KeysMsg::ClosePopup);
            let icon = format!("tray_icon_{name}");
            assert_eq!(focused(&cmd), Some(icon));
            assert_eq!(m.tray.borrow().chosen, None);
        }
        assert!(matches!(update(&mut m, KeysMsg::ClosePopup), Cmd::None));
    }

    /// The button below the icons keeps the keyboard, whatever is new of the devices, until its
    /// icon goes.
    // Mutation checks: move the focus with all news; never; leave it on the button of an icon that
    // has gone.
    #[test]
    fn news_leaves_the_keyboard_where_it_is() {
        let (mut m, _) = model();
        for (name, side) in [("network", Side::Bar), ("bluetooth", Side::Behind)] {
            update(&mut m, KeysMsg::Tray(TrayMsg::Focused(name.into())));
            let cmd = update(&mut m, KeysMsg::Tray(TrayMsg::MenuHere));
            assert_eq!(focused(&cmd).as_deref(), Some(tray_view::move_id(side)));
            let mut audio = m.tray.borrow().system.audio.clone();
            audio.outputs[0].volume += 1;
            let cmd = update(&mut m, system(SystemUpdate::Audio(audio)));
            assert_eq!(focused(&cmd), None, "{name}");
            assert_eq!(m.tray.borrow().chosen.as_deref(), Some(name));
        }
        let gone = update(&mut m, system(SystemUpdate::Bluetooth(Default::default())));
        assert_eq!(focused(&gone).as_deref(), Some("tray_icon_network"));
        // An icon that is put elsewhere has a new button there.
        let mut places = m.tray.borrow().places.clone();
        places.bar.retain(|name| name != "network");
        places.behind.push("network".into());
        let cmd = update(&mut m, KeysMsg::Places(places));
        assert_eq!(focused(&cmd).as_deref(), Some("tray_icon_network"));
    }

    /// Mutation checks: go at once; open the menu of one that took the click, or that has none.
    #[test]
    fn a_program_that_refuses_a_click_shows_its_menu() {
        for (name, is_done, opens) in [
            ("app:mail", true, false),
            ("app:mail", false, true),
            ("app:chat", false, false),
        ] {
            let (mut m, told) = model();
            let cmd = update(&mut m, KeysMsg::Tray(TrayMsg::Clicked(name.into())));
            assert!(matches!(cmd, Cmd::None));
            assert_eq!(told.all(), [format!("{name} Activate(0, 0)")]);
            let of = |name: &str| {
                system(SystemUpdate::Item(ItemUpdate::Activated(
                    name.into(),
                    is_done,
                )))
            };
            assert!(matches!(update(&mut m, of("app:other")), Cmd::None));
            let cmd = update(&mut m, of(name));
            if opens {
                assert!(matches!(cmd, Cmd::OpenPopup { .. }));
                assert_eq!(told.all(), [format!("{name} OpenMenu")]);
            } else {
                assert!(matches!(cmd, Cmd::Quit));
            }
        }
    }

    /// A question is for the surface from the moment it is asked for until it has gone. What it
    /// left then is told once.
    // Mutation checks: take one only once it is shown; or not while it closes; forget what it left.
    #[test]
    fn a_question_is_for_the_surface_while_there_is_one() {
        let question = PairingRequest {
            id: 7,
            address: "A".into(),
            name: "Phone".into(),
            kind: PairingKind::Compare,
            code: "1".into(),
        };
        let (_inbox, reach) = Inbox::new().expect("an inbox");
        let mut keys = Keys {
            start: Some(Box::new(move |_, _, _| Some(reach.clone()))),
            ..Keys::default()
        };
        let tray = tray();
        assert!(!keys.takes(&question));
        assert!(keys.open(&tray, 1));
        assert!(keys.takes(&question), "it opens");
        keys.done();
        keys.close();
        assert!(keys.takes(&question), "it closes");
        assert_eq!(keys.left(), None);
        keys.closed(1, &tray);
        assert_eq!(keys.left(), Some(7));
        assert_eq!(keys.left(), None);
        assert!(!keys.takes(&question));
    }

    /// It had its first frame, which is heard of later than a press that opens a popup of the bar;
    /// or it is told to go before that, and does not come.
    // Mutation checks: go by what was heard; let it come after it was told to go; go by the last
    // one while the next waits.
    #[test]
    fn it_comes_on_screen_or_goes_before_but_not_both() {
        let (_inbox, reach) = Inbox::new().expect("an inbox");
        let seen = Rc::new(RefCell::new(None));
        let given = Rc::clone(&seen);
        let mut keys = Keys {
            start: Some(Box::new(move |_, _, stage| {
                *given.borrow_mut() = Some(Arc::clone(stage));
                Some(reach.clone())
            })),
            ..Keys::default()
        };
        let tray = tray();
        assert!(keys.open(&tray, 1));
        let stage: Arc<LauncherStage> = seen.borrow().clone().expect("it was started");
        assert!(stage.enter(1));
        assert!(!keys.withdraw(), "it is there, though it has not said so");
        keys.close();
        assert!(keys.open(&tray, 2));
        assert!(keys.withdraw(), "the next still waits for it to go");
        keys.closed(1, &tray);
        assert!(keys.withdraw());
        assert!(!stage.enter(2), "it was told to go");
        keys.closed(2, &tray);
        assert!(keys.open(&tray, 3));
        keys.close();
        assert!(!stage.enter(3), "closed by the shortcut");
    }
}
