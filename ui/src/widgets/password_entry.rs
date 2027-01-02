//! `GtkPasswordEntry` — `Kind::PasswordEntry`, node `entry`, class `.password`.
//!
//! ```text
//! entry.password
//! ╰── text
//!     ├── image.caps-lock-indicator
//!     ┊
//! ```
//!
//! The caps-lock indicator follows `Mods::CAPS` on every key event, which is
//! where the modifier mask reaches the toolkit. The peek icon flips
//! `TextEditState::visibility`, the `misc.toggle-visibility` action.

use std::rc::Rc;

use crate::css::node::{Node, PseudoStates};
use crate::layout::Rect;
use crate::text_input::{ContentHint, ContentPurpose};
use crate::view::controller::{Controller, Event, EventCx};
use crate::view::{BuildCx, EventKind, Handler, Kind, Prop, PropName, Props, View};
use crate::widgets::edit::{EditOutcome, Privacy, TextEditState};
use crate::widgets::{
    PointerState, content_rect_local, focus_on_press, is_for_child, left_press, shift_event,
};
use crate::window::focus::FOCUSABLE_CLASS;
use crate::window::keyboard::Mods;

/// A `GtkPasswordEntry` holding `text`.
#[must_use]
pub fn password_entry<Msg: Clone + 'static>(text: &str) -> View<Msg> {
    View::new(Kind::PasswordEntry).prop(PropName::Text, Prop::Str(Rc::from(text)))
}

/// `GtkPasswordEntry`'s own setters and signals.
pub trait PasswordEntryExt<Msg>: Sized {
    /// `GtkPasswordEntry:placeholder-text`.
    fn placeholder(self, text: &str) -> Self;
    /// `GtkPasswordEntry:show-peek-icon`.
    fn show_peek_icon(self, on: bool) -> Self;
    /// `GtkPasswordEntry:activates-default`.
    fn activates_default(self, on: bool) -> Self;
    // `GtkEditable::changed` is the inherent `View::on_change`, which shadows
    // any same-named trait method at every call site anyway.
    /// `GtkPasswordEntry::activate`.
    fn on_activate(self, msg: Msg) -> Self;
}

impl<Msg: Clone + 'static> PasswordEntryExt<Msg> for View<Msg> {
    fn placeholder(self, text: &str) -> Self {
        self.prop(PropName::Placeholder, Prop::Str(Rc::from(text)))
    }
    fn show_peek_icon(self, on: bool) -> Self {
        self.prop(PropName::ShowArrow, Prop::Bool(on))
    }
    fn activates_default(self, on: bool) -> Self {
        self.prop(PropName::Modal, Prop::Bool(on))
    }
    fn on_activate(self, msg: Msg) -> Self {
        self.on(EventKind::Activate, Handler::Unit(msg))
    }
}

/// Plan reconciliation: see [`PasswordEntryC::on_event`]'s own note — the
/// space this controller reserves, at the right of its content box, for the
/// peek icon's hit region.
///
/// Public for the same reason [`crate::widgets::spin_button::STEPPER_SIZE`]
/// is: `image.peek` carries no allocation of its own, so a test that has to
/// click the peek icon derives its point from the root's border box and this
/// width instead of from a magic number.
pub const PEEK_WIDTH_PX: f32 = 24.0;

/// Plan reconciliation: see [`crate::widgets::entry`]'s own `CARET_WIDTH_PX`
/// — an empty buffer measures to zero width, and a zero-area node is one
/// `window/pointer.rs::descend` skips outright, so an empty `PasswordEntry`
/// could never be clicked into focus without this floor.
const CARET_WIDTH_PX: f32 = 8.0;

/// `Kind::PasswordEntry`'s controller.
pub struct PasswordEntryC {
    /// The shared editing state; `visibility` starts `false`.
    pub edit: TextEditState,
    /// Whether the peek icon is currently revealing the text.
    pub peek: bool,
    /// Whether Caps Lock is on.
    pub caps_lock: bool,
    /// The `image.caps-lock-indicator` subnode.
    pub caps_node: Option<Node>,
    /// The peek `image` subnode, when `show-peek-icon`.
    pub peek_node: Option<Node>,
    pointer: PointerState,
}

impl PasswordEntryC {
    /// Where the text is in `content`: beside the peek icon, if there is one.
    fn text_rect(&self, content: Rect) -> Rect {
        let reserve = if self.peek_node.is_some() {
            PEEK_WIDTH_PX
        } else {
            0.0
        };
        let width = (content.width - reserve).max(0.0);
        self.edit.line_rect(Rect { width, ..content })
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for PasswordEntryC {
    fn kind(&self) -> Kind {
        Kind::PasswordEntry
    }

    fn input_shown(
        &self,
        tree: &crate::layout::LayoutTree,
        node: &Node,
    ) -> Option<crate::text_input::Snapshot> {
        self.edit.input_shown(
            ContentHint::SENSITIVE_DATA,
            ContentPurpose::Password,
            tree,
            node,
        )
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        node.add_class("password");
        // The focus ring only walks nodes carrying `FOCUSABLE_CLASS`
        // (mirrors `SearchEntryC::build`); without this no password entry
        // is ever a Tab stop.
        node.add_class(FOCUSABLE_CLASS);
        let mut edit = TextEditState::build(
            node,
            props.str(PropName::Text).unwrap_or(""),
            Privacy::Password,
            cx,
        );
        edit.placeholder = props.str(PropName::Placeholder).unwrap_or("").to_owned();
        edit.set_max_bytes(props.int(PropName::MaxBytes, 0));
        let caps_node = Node::with_classes("image", &["caps-lock-indicator"]);
        edit.text_node.append_child(&caps_node);
        let peek_node = props.bool(PropName::ShowArrow, false).then(|| {
            let peek = Node::with_classes("image", &["peek"]);
            node.append_child(&peek);
            peek
        });
        PasswordEntryC {
            edit,
            peek: false,
            caps_lock: false,
            caps_node: Some(caps_node),
            peek_node,
            pointer: PointerState::default(),
        }
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, cx: &mut BuildCx<'_>) {
        match (name, value) {
            (PropName::Text, Prop::Str(text)) => self.edit.set_text(text, cx),
            (PropName::Placeholder, Prop::Str(text)) => {
                self.edit.placeholder = text.to_string();
            }
            (PropName::MaxBytes, Prop::Int(most)) => self.edit.set_max_bytes(*most),
            (PropName::ShowArrow, _) => {
                let wanted = matches!(value, Prop::Bool(true));
                let end = node.child_count();
                crate::widgets::keep_node(&mut self.peek_node, wanted, node, end, || {
                    Node::with_classes("image", &["peek"])
                });
                // Without the icon nothing could hide the password again.
                if !wanted && self.peek {
                    self.peek = false;
                    self.edit.set_visibility(false);
                    self.edit.reshape(cx);
                }
            }
            _ => {}
        }
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if is_for_child(ev, cx) {
            return Vec::new();
        }
        // Plan reconciliation: the plan hit-tested the peek icon with
        // `local_rect(cx.tree, cx.node, &peek)`, the same helper `Entry`'s
        // icon-press uses — but `peek`/`caps_node` are subnodes this
        // controller appends directly rather than `View` children (the same
        // shape `ProgressBarC::measure`'s own note documents for its
        // `trough`/`progress`), so they never get a taffy node or an
        // allocation of their own; `local_rect` is `None` for both,
        // always, and the icon could never be clicked. `on_event`'s own
        // `local` is already relative to this controller's root box (P4's
        // `window/pointer.rs::descend` stops there for the same reason), so
        // the peek band — and, below, the text's own region — is computed
        // straight from that through `content_rect_local`, the reserved-width
        // counterpart to `measure`'s own reservation below. The same is true
        // of `edit.text_node`, which `TextEditState::build` appends itself:
        // `local_rect` is `None` for it too, so the caret placement below
        // cannot use it either.
        let content = content_rect_local(cx.tree, cx.node);
        if let Some(peek) = self.peek_node.clone()
            && let Some(content) = content
        {
            let band = Rect::new(
                content.x + content.width - PEEK_WIDTH_PX,
                content.y,
                PEEK_WIDTH_PX,
                content.height,
            );
            let shifted = shift_event(ev, band);
            if self.pointer.observe(
                &peek,
                &shifted,
                Some(Rect::new(0.0, 0.0, band.width, band.height)),
            ) {
                self.peek = !self.peek;
                self.edit.set_visibility(self.peek);
                peek.set_state(PseudoStates::CHECKED, self.peek);
                cx.handled = true;
                return Vec::new();
            }
        }
        // Plan reconciliation: the plan's `on_event` never granted focus
        // on click, the same gap `Entry`, `TextView` and `SearchEntry`
        // (this task, see its own note) had — without this a
        // `PasswordEntry` could never receive keyboard focus by any
        // means.
        focus_on_press(ev, cx);
        if let Some(content) = content {
            let rect = self.text_rect(content);
            let shifted = shift_event(ev, rect);
            self.pointer.observe(
                &self.edit.text_node,
                &shifted,
                Some(Rect::new(0.0, 0.0, rect.width, rect.height)),
            );
            if let Some(local) = left_press(&shifted) {
                // Plan reconciliation: neither controller in the plan places
                // the caret on click; `Entry` and `SearchEntry` both do (their
                // own notes), and a `PasswordEntry` behaving differently from
                // its siblings for the same gesture is the asymmetry review
                // caught. `buffer_offset_at`, not `layout.byte_at`, because
                // the layout here is over the masked bullets, whose byte
                // offsets are not the buffer's.
                self.edit.cursor = self.edit.buffer_offset_at(local);
                self.edit.anchor = None;
                cx.handled = true;
            }
        }
        // An IME session follows the focus; composition applies to the
        // shared engine. See `TextEditState::ime_event`. A password field
        // reports the password purpose with the sensitive-data hint, so the
        // IME offers a non-storing layout; the staged preedit still paints
        // masked (see `paint` below).
        if let Some(msgs) = self.edit.ime_event(
            ev,
            cx,
            ContentHint::SENSITIVE_DATA,
            ContentPurpose::Password,
        ) {
            return msgs;
        }
        let Event::Key(key) = ev else {
            return Vec::new();
        };
        // The caps-lock indicator tracks Mods::CAPS on every key event.
        let caps = key.mods.contains(Mods::CAPS);
        if caps != self.caps_lock {
            self.caps_lock = caps;
            if let Some(node) = self.caps_node.as_ref() {
                node.set_state(PseudoStates::CHECKED, caps);
            }
        }
        match self.edit.key(key, cx) {
            EditOutcome::Ignored => Vec::new(),
            EditOutcome::Moved => {
                cx.handled = true;
                Vec::new()
            }
            EditOutcome::Changed => {
                cx.handled = true;
                self.edit
                    .ime_resync(cx, ContentHint::SENSITIVE_DATA, ContentPurpose::Password);
                let msg = cx.handlers.fire_text(EventKind::Change, &self.edit.buffer);
                msg.into_iter().collect()
            }
            EditOutcome::Activated => {
                // With no use for it here it is for the default button.
                let msg = cx.handlers.fire_unit(EventKind::Activate);
                cx.handled = msg.is_some();
                msg.into_iter().collect()
            }
        }
    }

    fn tick(&mut self, _now: std::time::Duration, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        self.edit
            .ime_catch_up(cx, ContentHint::SENSITIVE_DATA, ContentPurpose::Password);
        Vec::new()
    }

    fn next_deadline(&self, _now: std::time::Duration) -> Option<std::time::Duration> {
        self.edit
            .is_ime_behind()
            .then_some(std::time::Duration::ZERO)
    }

    fn measure(
        &mut self,
        _available: (Option<f32>, Option<f32>),
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        self.edit.reshape(cx);
        let (w, h) = self.edit.layout.size();
        let reserve = if self.peek_node.is_some() {
            PEEK_WIDTH_PX
        } else {
            0.0
        };
        Some((w.max(CARET_WIDTH_PX) + reserve, h))
    }

    fn measure_styled(
        &mut self,
        available: (Option<f32>, Option<f32>),
        style: &crate::css::computed::ComputedStyle,
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        self.edit.layouts.restyle(style);
        Controller::<Msg>::measure(self, available, cx)
    }

    fn paint(
        &mut self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        alloc: &crate::layout::Allocation,
        style: &crate::css::computed::ComputedStyle,
        cx: &mut crate::view::controller::PaintCx<'_>,
    ) -> bool {
        let whole = alloc.content_box;
        // A password entry hides *which* characters were typed, not where the caret is: GTK draws
        // that and the selection over the bullets. What is being composed is masked as well.
        let content = self.text_rect(whole);
        self.edit.paint(canvas, content, style, cx);
        if self.peek_node.is_some() {
            let size = 16.0_f32.min(whole.height).min(PEEK_WIDTH_PX);
            let icon = Rect::new(
                whole.right() - PEEK_WIDTH_PX + (PEEK_WIDTH_PX - size) / 2.0,
                whole.y + (whole.height - size) / 2.0,
                size,
                size,
            );
            let name = if self.peek {
                "view-conceal-symbolic"
            } else {
                "view-reveal-symbolic"
            };
            let name = std::rc::Rc::from(name);
            let shown = crate::css::value::image::IconRef::Theme { name };
            crate::paint::icon::paint_icon(canvas, &shown, icon, style, cx);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use crate::view::cmd::Cmd;
    use crate::view::controller::Event;
    use crate::view::{EventKind, Handler, Handlers, Kind, Prop, PropName, Props};
    use crate::widgets::{Headless, build_widget};
    use crate::window::focus::FocusCause;

    #[test]
    fn focus_in_reports_a_password_purpose_and_a_commit_fires_change() {
        // mutation: enable with purpose normal and an IME offers an
        // autocorrecting layout for a password field.
        let mut props = Props::default();
        props.set(PropName::Text, Prop::Str("hi".into()));
        let (mut hx, built) = (
            Headless::new(),
            build_widget::<String>(Kind::PasswordEntry, &props),
        );
        let mut c = built.controller;
        let mut cx = hx.event_cx::<String>(&built.node);
        c.on_event(
            &Event::FocusIn {
                cause: FocusCause::Pointer,
            },
            &mut cx,
        );
        let enables: Vec<_> = cx
            .cmds
            .iter()
            .filter_map(|cmd| match cmd {
                Cmd::ImeEnable { hint, purpose } => Some((*hint, *purpose)),
                _ => None,
            })
            .collect();
        assert_eq!(
            enables,
            vec![(0xc0, 8)],
            "a password entry enables hidden-text, sensitive-data/password, saw {:?}",
            cx.cmds
        );

        let mut cx = hx.event_cx_with_handlers(&built.node, |handlers: &mut Handlers<String>| {
            handlers.set(
                EventKind::Change,
                Handler::Text(Rc::new(|text: &str| text.to_owned())),
            );
        });
        let msgs = c.on_event(&Event::ImeCommit("x".into()), &mut cx);
        assert_eq!(msgs, vec!["hix".to_owned()]);
    }

    /// A password goes nowhere, whether it is shown or not, and stays as it is.
    // Mutation checks: copy or cut what is shown; keep an undo stack.
    #[test]
    fn a_password_is_not_copied() {
        use crate::widgets::edit::TextEditState;
        use crate::widgets::password_entry::PasswordEntryC;
        use crate::window::keyboard::{KeyEvent, Mods};
        use xkbcommon::xkb::{Keysym, keysyms};

        fn edit(c: &mut dyn crate::view::controller::Controller<String>) -> &mut TextEditState {
            let any: &mut dyn std::any::Any = c;
            let c: &mut PasswordEntryC = any.downcast_mut().expect("its controller");
            &mut c.edit
        }
        let press = |sym: u32, mods: Mods| {
            Event::Key(KeyEvent {
                keysym: Keysym::new(sym),
                base: Keysym::new(sym),
                keycode: 0,
                mods,
                consumed: Mods::empty(),
                pressed: true,
                repeat: false,
                utf8: None,
                serial: 0,
                time_ms: 0,
            })
        };
        let mut props = Props::default();
        props.set(PropName::Text, Prop::Str("secret".into()));
        let mut hx = Headless::new();
        let mut built = build_widget::<String>(Kind::PasswordEntry, &props);
        for (is_shown, key, copied, left) in [
            (false, keysyms::KEY_c, None, "secret"),
            (false, keysyms::KEY_x, None, "secret"),
            // Nor when it is shown.
            (true, keysyms::KEY_c, None, "secret"),
            (true, keysyms::KEY_Insert, None, "secret"),
            (true, keysyms::KEY_x, None, "secret"),
            (true, keysyms::KEY_Delete, None, ""),
            (true, keysyms::KEY_z, None, ""),
        ] {
            edit(&mut *built.controller).visibility = is_shown;
            let mut cx = hx.event_cx::<String>(&built.node);
            for key in [keysyms::KEY_a, key] {
                built.controller.on_event(&press(key, Mods::CTRL), &mut cx);
            }
            let has = cx.cmds.iter().find_map(|cmd| match cmd {
                Cmd::Copy(text) => Some(text.clone()),
                _ => None,
            });
            assert_eq!(has.as_deref(), copied, "{is_shown} {key}");
            let buffer = &edit(&mut *built.controller).buffer;
            assert_eq!(buffer, left, "{is_shown} {key}");
        }
    }
}
