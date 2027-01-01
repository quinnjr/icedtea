//! `GtkPopoverMenu` — `Kind::PopoverMenu`, CSS node `popover.menu` — and its
//! items, `Kind::PopoverMenuItem` (`button.model`).
//!
//! ```text
//! popover.background.menu
//! ├── arrow
//! ╰── contents
//!     ╰── [box.horizontal.<hint>]
//!         ├── button.model
//!         │   ╰── label
//!         ┊
//!         ╰── button.model
//!             ╰── label
//! ```
//!
//! `PopoverMenu` shares `Popover`'s CSS node name (`Kind::css_name` maps
//! both to `"popover"`), and this controller embeds a real [`PopoverC`]
//! directly on its own root rather than a nested one -- `arrow`/`contents`
//! are this node's own children, exactly as a plain `Popover`'s are.
//!
//! Reconciliation (interfaces vs. the task's own Step 1 test): the task's
//! "Produces" section names the mnemonic lookup `mnemonic_target(&self, ch)`
//! and Step 3's sample impl defines exactly that, but the test module calls
//! `PopoverMenuC::mnemonic_of(&c, ch)` instead -- an associated function
//! taking `&dyn Controller<Msg>` (the shape every other test-hook in this
//! crate uses, e.g. `ListBoxC::selected_rows`), not a `&self` method. Both
//! names are kept: `mnemonic_target` is the documented instance method,
//! `mnemonic_of` is the thin `Any`-downcasting wrapper the tests call --
//! through `c.as_ref()`, not the task text's bare `&c` (`c` there is a
//! `Box<dyn Controller<Msg>>`, and `&Box<dyn Controller<Msg>>>` does not
//! infer against a `&dyn Controller<Msg>` parameter the way `.as_ref()`
//! does; `ListBoxC::selected_rows`'s own call site already uses `.as_ref()`
//! for the same reason).
//!
//! Reconciliation: the task's on-event prose says activation "pushes
//! `Cmd::ClosePopup(self.popover.key())`", but `PopoverC` has no `key()`
//! accessor -- `PopoverC::close` already does exactly this (takes
//! `self.popup` and pushes `Cmd::ClosePopup` when it was `Some`), so this
//! calls that instead of inventing a new accessor.
//!
//! Reconciliation: this build is driven entirely by `PropName::Menus` (a
//! flat list of item labels, with their icons as `Prop::Items`), `PropName::Section` and
//! `PropName::DisplayHint` -- there is no per-item `Kind::PopoverMenuItem`
//! child in the retained tree (`build_widget`/`node_tree_of`, which the
//! task's own fixture test uses, never attach real children -- see
//! `list_box.rs`'s module doc for the established precedent). `popover_menu`
//! below flattens its `Kind::PopoverMenuItem` argument views into exactly
//! these three props at construction time (the same trick
//! `builders::stack_switcher` already plays on `StackPageInfo`), so an
//! item's own per-item `Handler` (if any were set) is not carried through --
//! only the whole menu's `.on_item_activated`/`EventKind::Activate` (already
//! a universal `View` setter) fires, with the activated item's index.
//!
//! Reconciliation: no per-item submenu name is tracked in this flat shape,
//! so `Right` (open) is a documented no-op; `Left` still closes `self.
//! submenu` when one was recorded, keeping the field meaningful for a caller
//! that sets it directly.

use std::rc::Rc;

use crate::css::node::{Node, PseudoStates};
use crate::css::value::image::IconRef;
use crate::layout::{Align, BoxDirection, ChildLayout, Container, LayoutTree};
use crate::view::cmd::Cmd;
use crate::view::controller::{Controller, Event, EventCx, Phase};
use crate::view::{BuildCx, EventKind, Kind, ListItem, Prop, PropName, Props, View};
use crate::widgets::popover::PopoverC;
use crate::widgets::types::{DisplayHint, MenuFlags};
use crate::widgets::{focus_on_press, local_rect, set_child_layout, set_container};
use crate::window::keyboard::{KeyEvent, Mods};
use crate::window::popup::PopupKey;

/// A `GtkPopoverMenu` over `items` (each a [`popover_menu_item`]).
///
/// Only the first item's `.section(name, hint)` is honoured -- this crate's
/// flat, single-section shape (see the module doc's reconciliation note);
/// a later `.section` on a different item does not open a second section.
#[must_use]
pub fn popover_menu<Msg: Clone + 'static>(items: impl IntoIterator<Item = View<Msg>>) -> View<Msg> {
    let mut all: Vec<ListItem> = Vec::new();
    let mut section: Option<Rc<str>> = None;
    let mut hint = DisplayHint::Normal;
    for item in items {
        all.extend(entry_of(&item));
        if let Some(name) = item.props.str(PropName::Section) {
            section.get_or_insert_with(|| Rc::from(name));
            if let Some(Prop::Enum(raw)) = item.props.get(PropName::DisplayHint) {
                hint = DisplayHint::from_u16(*raw);
            }
        }
    }
    let mut view = View::new(Kind::PopoverMenu).prop(PropName::Menus, Prop::Items(Rc::from(all)));
    if let Some(name) = section {
        view = view.prop(PropName::Section, Prop::Str(name));
    }
    view.prop(PropName::DisplayHint, Prop::Enum(hint.to_u16()))
}

/// One [`popover_menu`] item, labelled `label` (may carry a `_` mnemonic).
#[must_use]
pub fn popover_menu_item<Msg: Clone + 'static>(label: &str) -> View<Msg> {
    View::new(Kind::PopoverMenuItem).prop(PropName::Label, Prop::Str(Rc::from(label)))
}

/// `name` as a label that shows all of it: that of a file or a program may have a `_`, which is
/// none of a mnemonic.
#[must_use]
pub fn menu_name(name: &str) -> String {
    name.replace('_', "__")
}

/// [`popover_menu`]'s own setters.
pub trait PopoverMenuExt<Msg>: Sized {
    /// `GtkPopoverMenu:flags`.
    fn flags(self, flags: MenuFlags) -> Self;
    /// `GtkPopoverMenu:visible-submenu`.
    fn visible_submenu(self, name: &str) -> Self;
}

impl<Msg: Clone + 'static> PopoverMenuExt<Msg> for View<Msg> {
    fn flags(self, flags: MenuFlags) -> Self {
        self.prop(PropName::Flags, Prop::Int(i64::from(flags.bits())))
    }
    fn visible_submenu(self, name: &str) -> Self {
        self.prop(PropName::VisibleSubmenu, Prop::Str(Rc::from(name)))
    }
}

/// [`popover_menu_item`]'s own setters.
pub trait PopoverMenuItemExt<Msg>: Sized {
    /// `GtkPopoverMenuItem`'s icon (`GMenuModel`'s `icon` attribute). It is at
    /// the item's end, so that what the items say begins at the same place.
    fn icon(self, icon: IconRef) -> Self;
    /// The item's accelerator label (`GMenuModel`'s `accel` attribute).
    fn accel(self, accel: &str) -> Self;
    /// Opens a new section named `name`, with `hint` as its `display-hint`.
    fn section(self, name: &str, hint: DisplayHint) -> Self;
    /// Names the submenu this item opens.
    fn submenu(self, name: &str) -> Self;
}

impl<Msg: Clone + 'static> PopoverMenuItemExt<Msg> for View<Msg> {
    fn icon(self, icon: IconRef) -> Self {
        self.prop(PropName::Icon, Prop::Icon(icon))
    }
    fn accel(self, accel: &str) -> Self {
        self.prop(PropName::Accel, Prop::Str(Rc::from(accel)))
    }
    fn section(self, name: &str, hint: DisplayHint) -> Self {
        self.prop(PropName::Section, Prop::Str(Rc::from(name)))
            .prop(PropName::DisplayHint, Prop::Enum(hint.to_u16()))
    }
    fn submenu(self, name: &str) -> Self {
        self.prop(PropName::Submenu, Prop::Str(Rc::from(name)))
    }
}

/// `Kind::PopoverMenu`'s controller.
pub struct PopoverMenuC {
    /// The embedded `Popover` chrome -- see the module doc.
    pub popover: PopoverC,
    /// One `button.model` node per item, in order.
    pub items: Vec<Node>,
    /// Keyboard cursor into `items`.
    pub cursor: Option<usize>,
    /// A submenu popup this menu opened; `Left` closes it.
    pub submenu: Option<PopupKey>,
    /// `(section name, its box)`, in the order sections were built. This
    /// controller's flat prop shape only ever builds at most one.
    pub sections: Vec<(Rc<str>, Node)>,
    /// The items' raw labels, mnemonic markup intact, and their icons.
    labels: Vec<(Rc<str>, Option<IconRef>)>,
    section_name: Rc<str>,
    hint: DisplayHint,
}

/// What a menu shows of `item`, a [`popover_menu_item`].
pub(crate) fn entry_of<Msg>(item: &View<Msg>) -> Option<ListItem> {
    Some(ListItem {
        id: 0,
        text: Rc::from(item.props.str(PropName::Label)?),
        subtitle: None,
        icon: match item.props.get(PropName::Icon) {
            Some(Prop::Icon(icon)) => Some(icon.clone()),
            _ => None,
        },
    })
}

/// The labels and the icons that a [`PropName::Menus`] has.
fn labels_of(menus: &Prop) -> Vec<(Rc<str>, Option<IconRef>)> {
    match menus {
        Prop::Classes(list) => list.iter().map(|text| (Rc::clone(text), None)).collect(),
        Prop::Items(list) => list
            .iter()
            .map(|item| (Rc::clone(&item.text), item.icon.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

/// `label` as it is shown: the `_` before a mnemonic is not, and `__` is one.
fn without_mnemonic(label: &str) -> String {
    let mut shown = String::with_capacity(label.len());
    let mut chars = label.chars();
    while let Some(c) = chars.next() {
        shown.extend(if c == '_' { chars.next() } else { Some(c) });
    }
    shown
}

impl PopoverMenuC {
    /// The item a mnemonic character selects: the first item whose label
    /// carries `_<ch>`, ASCII-case-insensitively.
    ///
    /// Inside a `PopoverMenu` this fires *without* `Alt`
    /// (`gtk/gtkpopovermenu.c`), which is why it is a method here and not a
    /// window-level shortcut.
    #[must_use]
    pub fn mnemonic_target(&self, ch: char) -> Option<usize> {
        let want = ch.to_ascii_lowercase();
        self.labels.iter().position(|(label, _)| {
            let mut chars = label.chars();
            while let Some(c) = chars.next() {
                // `__` is a `_` that is shown.
                if c == '_'
                    && let Some(next) = chars.next()
                    && next != '_'
                    && next.to_ascii_lowercase() == want
                {
                    return true;
                }
            }
            false
        })
    }

    /// The item that `key` is the mnemonic of. With Ctrl, Alt or Super held it
    /// is a shortcut, and none of the menu's.
    pub(crate) fn mnemonic_item(&self, key: &KeyEvent) -> Option<usize> {
        let held = key.effective_mods();
        if held.intersects(Mods::CTRL | Mods::ALT | Mods::LOGO) {
            return None;
        }
        let typed = char::from_u32(xkbcommon::xkb::keysym_to_utf32(key.keysym));
        self.mnemonic_target(typed.filter(|c| !c.is_control())?)
    }

    /// Test hook: [`PopoverMenuC::mnemonic_target`] through a `&dyn
    /// Controller<Msg>`, the shape this crate's other test hooks
    /// (`ListBoxC::selected_rows`) already use.
    #[must_use]
    pub fn mnemonic_of<Msg: Clone + 'static>(c: &dyn Controller<Msg>, ch: char) -> Option<usize> {
        let any: &dyn std::any::Any = c;
        any.downcast_ref::<Self>()
            .and_then(|me| me.mnemonic_target(ch))
    }

    /// The extra CSS class `hint` contributes to its section's `box`, or
    /// `None` for `Normal`.
    fn hint_class(hint: DisplayHint) -> Option<&'static str> {
        match hint {
            DisplayHint::Normal => None,
            DisplayHint::InlineButtons => Some("inline-buttons"),
            DisplayHint::Circular => Some("circular"),
            DisplayHint::HorizontalButtons => Some("horizontal-buttons"),
        }
    }

    /// Rebuild `items`/`sections` from `labels`/`section_name`/`hint`,
    /// detaching whatever was there before. Called once from `build` and
    /// again from `set_prop` on every `Menus`/`Section`/`DisplayHint`
    /// change (including the harmless re-application `build_controller`'s
    /// post-`build` prop sweep makes with the same values `build` already
    /// consumed).
    fn rebuild_items(&mut self) {
        for (_, section_box) in self.sections.drain(..) {
            section_box.detach();
        }
        self.items.clear();
        if self.labels.is_empty() {
            self.cursor = None;
            return;
        }
        let orientation = if self.hint == DisplayHint::Normal {
            "vertical"
        } else {
            "horizontal"
        };
        let mut classes = vec![orientation];
        if let Some(extra) = Self::hint_class(self.hint) {
            classes.push(extra);
        }
        let section_box = Node::with_classes("box", &classes);
        let direction = if self.hint == DisplayHint::Normal {
            BoxDirection::Column
        } else {
            BoxDirection::Row
        };
        set_container(&section_box, Container::Box { direction });
        // As in GTK: each is as wide as the menu, with what it says at its start.
        let fills = ChildLayout {
            hexpand: true,
            halign: Align::Fill,
            ..ChildLayout::default()
        };
        set_child_layout(&section_box, fills);
        self.popover.contents.append_child(&section_box);
        for (text, icon) in &self.labels {
            let item = Node::with_classes("button", &["model"]);
            let label = Node::new("label");
            crate::widgets::set_name(&label, &without_mnemonic(text));
            item.append_child(&label);
            set_container(
                &item,
                Container::Box {
                    direction: BoxDirection::Row,
                },
            );
            set_child_layout(&item, fills);
            set_child_layout(
                &label,
                ChildLayout {
                    halign: Align::Start,
                    ..fills
                },
            );
            if let Some(icon) = icon {
                let image = Node::new("image");
                crate::widgets::set_icon(&image, icon.clone());
                item.append_child(&image);
            }
            section_box.append_child(&item);
            self.items.push(item);
        }
        self.sections
            .push((Rc::clone(&self.section_name), section_box));
        let last = self.items.len() - 1;
        self.go_to(self.cursor.map(|at| at.min(last)));
    }

    /// Take the keyboard to `item`.
    pub(crate) fn go_to(&mut self, item: Option<usize>) {
        self.cursor = item;
        for (at, node) in self.items.iter().enumerate() {
            node.set_state(PseudoStates::FOCUS, item == Some(at));
        }
    }

    /// The item a point (in the space of `root`, the controller's own node or
    /// one it is in) lands in.
    pub(crate) fn item_at(
        &self,
        tree: &LayoutTree,
        root: &Node,
        point: (f32, f32),
    ) -> Option<usize> {
        self.items.iter().position(|item| {
            local_rect(tree, root, item).is_some_and(|r| {
                point.0 >= r.x && point.0 < r.right() && point.1 >= r.y && point.1 < r.bottom()
            })
        })
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for PopoverMenuC {
    fn kind(&self) -> Kind {
        Kind::PopoverMenu
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        let popover = <PopoverC as Controller<Msg>>::build(node, props, cx);
        let labels = props.get(PropName::Menus).map_or_else(Vec::new, labels_of);
        let hint = match props.get(PropName::DisplayHint) {
            Some(Prop::Enum(raw)) => DisplayHint::from_u16(*raw),
            _ => DisplayHint::default(),
        };
        let section_name: Rc<str> = props
            .str(PropName::Section)
            .map_or_else(|| Rc::from(""), Rc::from);
        let mut this = Self {
            popover,
            items: Vec::new(),
            cursor: None,
            submenu: None,
            sections: Vec::new(),
            labels,
            section_name,
            hint,
        };
        this.rebuild_items();
        this
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, cx: &mut BuildCx<'_>) {
        match (name, value) {
            (PropName::Menus, Prop::Classes(_) | Prop::Items(_)) => {
                self.labels = labels_of(value);
                self.rebuild_items();
            }
            (PropName::Section, Prop::Str(s)) => {
                self.section_name = Rc::clone(s);
                self.rebuild_items();
            }
            (PropName::DisplayHint, Prop::Enum(raw)) => {
                self.hint = DisplayHint::from_u16(*raw);
                self.rebuild_items();
            }
            _ => <PopoverC as Controller<Msg>>::set_prop(&mut self.popover, node, name, value, cx),
        }
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        use xkbcommon::xkb::keysyms;

        focus_on_press(ev, cx);
        // Not while something in the menu has the focus.
        let own = cx.phase == Phase::Target;
        match ev {
            Event::FocusIn { .. } if own => {
                self.go_to(self.cursor.or((!self.items.is_empty()).then_some(0)));
                Vec::new()
            }
            Event::FocusOut if own => {
                self.go_to(None);
                Vec::new()
            }
            Event::PopupDone => {
                self.popover.open = false;
                self.popover.popup = None;
                self.submenu = None;
                Vec::new()
            }
            Event::Key(key) if key.pressed => {
                if let Some(index) = self.mnemonic_item(key) {
                    cx.handled = true;
                    let msg = cx.handlers.fire_index(EventKind::Activate, index);
                    self.popover.close(cx);
                    return msg.into_iter().collect();
                }
                if !own {
                    return Vec::new();
                }
                let count = self.items.len();
                match key.plain_keysym() {
                    keysyms::KEY_Down | keysyms::KEY_Up if count == 0 => {}
                    keysyms::KEY_Down => {
                        self.go_to(Some(self.cursor.map_or(0, |c| (c + 1).min(count - 1))));
                        cx.handled = true;
                        cx.focus.note_moved_within();
                    }
                    keysyms::KEY_Up => {
                        self.go_to(Some(self.cursor.map_or(0, |c| c.saturating_sub(1))));
                        cx.handled = true;
                        cx.focus.note_moved_within();
                    }
                    keysyms::KEY_Return | keysyms::KEY_KP_Enter | keysyms::KEY_space => {
                        if let Some(cursor) = self.cursor {
                            cx.handled = true;
                            let msg = cx.handlers.fire_index(EventKind::Activate, cursor);
                            self.popover.close(cx);
                            return msg.into_iter().collect();
                        }
                    }
                    // No per-item submenu is tracked in this flat prop shape
                    // (module doc); `Left` still closes one if `submenu` was
                    // set directly.
                    keysyms::KEY_Left => {
                        if let Some(key) = self.submenu.take() {
                            cx.cmds.push(Cmd::ClosePopup(key));
                            cx.handled = true;
                        }
                    }
                    _ => {}
                }
                Vec::new()
            }
            Event::PointerUp { button, local, .. } if *button == crate::window::layer::BTN_LEFT => {
                if let Some(index) = self.item_at(cx.tree, cx.node, *local) {
                    cx.handled = true;
                    let msg = cx.handlers.fire_index(EventKind::Activate, index);
                    self.popover.close(cx);
                    return msg.into_iter().collect();
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// The arrow and the contents are this controller's own, ahead of any view
    /// child; without this the reconciler takes the items away.
    fn child_index(&self, view_index: usize) -> usize {
        view_index + 1 + usize::from(self.popover.arrow.parent().is_some())
    }

    fn reserved_total(&self, view_count: usize) -> usize {
        view_count + 1 + usize::from(self.popover.arrow.parent().is_some())
    }
}

#[cfg(test)]
mod tests {
    use crate::view::{Event, EventKind, Handler, Kind, Prop, PropName, Props};
    use crate::widgets::popover_menu::PopoverMenuC;
    use crate::widgets::types::DisplayHint;
    use crate::widgets::{Headless, build_widget, matches_fixture};

    fn props() -> Props {
        let mut p = Props::default();
        p.set(
            PropName::Menus,
            Prop::Classes(
                ["_Open", "_Save", "Quit"]
                    .iter()
                    .map(|s| (*s).into())
                    .collect(),
            ),
        );
        p.set(PropName::Section, Prop::Str("main".into()));
        p.set(
            PropName::DisplayHint,
            Prop::Enum(DisplayHint::InlineButtons.to_u16()),
        );
        p
    }

    #[test]
    fn menu_items_are_button_model_under_contents() {
        // Mutation check: naming the items `menuitem` (GTK3's node) fails
        // the fixture and every Adwaita `.menu button.model` rule.
        // `props()` builds exactly three items ("_Open", "_Save", "Quit"),
        // so the fixture lists three `button.model` entries outright rather
        // than leaning on the `┊` repeat marker -- which (per
        // `node_tree::matches_fixture`'s own doc) marks whatever pattern is
        // deepest on the parse stack, i.e. `label` here, not the repeating
        // `button.model` it sits under; three literal entries side-step that
        // instead of fighting it.
        let built = build_widget::<()>(Kind::PopoverMenu, &props());
        let fixture = "popover.background.menu\n\
                        ├── arrow\n\
                        ╰── contents\n\
                        \x20   ╰── [box.horizontal.inline-buttons]\n\
                        \x20       ├── button.model\n\
                        \x20       │   ╰── label\n\
                        \x20       ├── button.model\n\
                        \x20       │   ╰── label\n\
                        \x20       ╰── button.model\n\
                        \x20           ╰── label\n";
        matches_fixture(&built.node, fixture).expect("popover_menu fixture");
    }

    #[test]
    fn a_mnemonic_fires_without_alt_inside_a_menu() {
        // GTK's documented divergence. Mutation check: requiring Alt makes
        // every menu mnemonic dead once the menu is open.
        let built = build_widget::<usize>(Kind::PopoverMenu, &props());
        let mut c = built.controller;
        let mut hx = Headless::new();
        let mut cx = hx.event_cx_with_handlers(&built.node, |h| {
            h.set(EventKind::Activate, Handler::Index(std::rc::Rc::new(|i| i)));
        });
        assert_eq!(
            c.on_event(&Event::Key(Headless::key("s")), &mut cx),
            vec![1]
        );
        assert_eq!(PopoverMenuC::mnemonic_of(c.as_ref(), 'o'), Some(0));
        assert_eq!(PopoverMenuC::mnemonic_of(c.as_ref(), 'z'), None);
    }

    /// Left goes back from a submenu, on the keypad too.
    // Mutation checks: go by the other Left only; do so when none is open.
    #[test]
    fn left_closes_a_submenu() {
        use crate::view::Cmd;
        use crate::window::popup::PopupKey;
        for name in ["Left", "KP_Left"] {
            let mut built = build_widget::<()>(Kind::PopoverMenu, &props());
            let any: &mut dyn std::any::Any = built.controller.as_mut();
            let menu = any.downcast_mut::<PopoverMenuC>().expect("a menu");
            menu.submenu = Some(PopupKey(7));
            let mut hx = Headless::new();
            for closes in [true, false] {
                let mut cx = hx.event_cx::<()>(&built.node);
                built
                    .controller
                    .on_event(&Event::Key(Headless::key(name)), &mut cx);
                let closed = matches!(cx.cmds.as_slice(), [Cmd::ClosePopup(PopupKey(7))]);
                assert_eq!((closed, cx.handled), (closes, closes), "{name}");
            }
        }
    }

    #[test]
    fn a_hostile_item_label_never_panics_the_mnemonic_scan() {
        // Labels come from the application model.
        for label in ["", "_", "__", "_\u{0}", "\u{feff}_x", &"_".repeat(10_000)] {
            let mut p = Props::default();
            p.set(
                PropName::Menus,
                Prop::Classes([label].iter().map(|s| (*s).into()).collect()),
            );
            let built = build_widget::<()>(Kind::PopoverMenu, &p);
            let _ = PopoverMenuC::mnemonic_of(built.controller.as_ref(), '_');
        }
    }

    /// Mutation check: look at the second `_` of a `__` as well, or do not ask
    /// what is held.
    #[test]
    fn a_shown_underscore_and_a_shortcut_are_no_mnemonics() {
        use crate::window::keyboard::{KeyEvent, Mods};
        let mut props = Props::default();
        let labels = ["snake__case", "a___b", "_Copy"];
        let labels = labels.map(std::rc::Rc::from).to_vec();
        props.set(PropName::Menus, Prop::Classes(labels.into()));
        let built = build_widget::<u32>(Kind::PopoverMenu, &props);
        let of = |c| PopoverMenuC::mnemonic_of(built.controller.as_ref(), c);
        assert_eq!([of('c'), of('b'), of('_')], [Some(2), Some(1), None]);

        let any: &dyn std::any::Any = built.controller.as_ref();
        let menu = any.downcast_ref::<PopoverMenuC>().expect("a menu");
        let item = |mods, consumed| {
            menu.mnemonic_item(&KeyEvent {
                mods,
                consumed,
                ..Headless::key("c")
            })
        };
        for held in [Mods::CTRL, Mods::ALT, Mods::LOGO, Mods::CTRL | Mods::SHIFT] {
            assert_eq!(item(held, Mods::empty()), None, "{held:?}");
        }
        for held in [Mods::empty(), Mods::SHIFT, Mods::CAPS] {
            assert_eq!(item(held, Mods::empty()), Some(2), "{held:?}");
        }
        assert_eq!(item(Mods::ALT, Mods::ALT), Some(2), "it made the letter");
    }

    /// Mutation check: leave the cursor as it was, or do not show where it is.
    #[test]
    fn the_keyboard_stays_in_a_menu_that_gets_shorter() {
        use crate::css::node::PseudoStates;
        let menus = |labels: &[&str]| Prop::Classes(labels.iter().map(|s| (*s).into()).collect());
        let built = build_widget::<usize>(Kind::PopoverMenu, &Props::default());
        let (mut c, mut hx) = (built.controller, Headless::new());
        for (labels, then) in [
            (&["a", "b", "c", "d", "e"][..], None),
            (&["a", "b"], Some(1)),
            (&[], None),
            (&["a", "b", "c"], None),
        ] {
            c.set_prop(&built.node, PropName::Menus, &menus(labels), &mut hx.cx());
            let mut cx = hx.event_cx_with_handlers(&built.node, |h| {
                h.set(EventKind::Activate, Handler::Index(std::rc::Rc::new(|i| i)));
            });
            let any: &dyn std::any::Any = c.as_ref();
            let menu = any.downcast_ref::<PopoverMenuC>().expect("the menu");
            let focused =
                |item: &crate::css::node::Node| item.states().contains(PseudoStates::FOCUS);
            assert_eq!(menu.items.iter().position(focused), then, "{labels:?}");
            let said = c.on_event(&Event::Key(Headless::key("Return")), &mut cx);
            assert_eq!(said, Vec::from_iter(then), "{labels:?}");
            // In an empty one there is nothing to go to.
            for _ in 0..labels.len().max(1) {
                c.on_event(&Event::Key(Headless::key("Down")), &mut cx);
            }
            let said = c.on_event(&Event::Key(Headless::key("Return")), &mut cx);
            assert_eq!(said.is_empty(), labels.is_empty(), "{labels:?}, and down");
        }
    }

    /// An icon is after what the item says, and gone with it.
    // Mutation check: leave the icons out of `popover_menu`.
    #[test]
    fn an_item_can_have_an_icon() {
        use super::{PopoverMenuItemExt as _, popover_menu, popover_menu_item};
        let icon = crate::css::value::image::IconRef::Theme {
            name: "object-select-symbolic".into(),
        };
        let menu = popover_menu::<()>([popover_menu_item("a").icon(icon), popover_menu_item("b")]);
        let built = build_widget::<()>(Kind::PopoverMenu, &menu.props);
        let parts = |c: &dyn crate::view::Controller<()>| -> Vec<Vec<String>> {
            let any: &dyn std::any::Any = c;
            let menu = any.downcast_ref::<PopoverMenuC>().expect("the menu");
            let of = |item: &crate::css::node::Node| {
                let parts = item.children().into_iter();
                parts.map(|part| part.name().to_string()).collect()
            };
            menu.items.iter().map(of).collect()
        };
        let mut c = built.controller;
        assert_eq!(parts(c.as_ref()), [vec!["label", "image"], vec!["label"]]);
        let without = popover_menu::<()>([popover_menu_item("a")]);
        let menus = without.props.get(PropName::Menus).expect("the items");
        let mut hx = Headless::new();
        c.set_prop(&built.node, PropName::Menus, menus, &mut hx.cx());
        assert_eq!(parts(c.as_ref()), [vec!["label"]]);
    }
}
