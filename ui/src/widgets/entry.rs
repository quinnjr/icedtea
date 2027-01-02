//! `GtkEntry` — `Kind::Entry`, CSS node `entry`.
//!
//! ```text
//! entry[.flat][.warning][.error]
//! ├── text[.read-only]
//! ├── image.left
//! ├── image.right
//! ╰── [progress[.pulse]]
//! ```
//!
//! The `text` node's own subtree comes from [`TextEditState`], which every
//! entry-family widget shares; GTK's own block defers to `GtkText` for it.

use std::rc::Rc;

use crate::css::node::Node;
use crate::css::value::image::IconRef;
use crate::layout::Rect;
use crate::text_input::{ContentHint, ContentPurpose};
use crate::view::controller::{Controller, DndState, Event, EventCx};
use crate::view::{BuildCx, EventKind, Handler, Kind, Prop, PropName, Props, View};
use crate::widgets::edit::{EditOutcome, Privacy, TextEditState, UndoStack};
use crate::widgets::{
    PointerState, content_rect_local, focus_on_press, is_for_child, left_press, shift_event,
};
use crate::window::focus::FOCUSABLE_CLASS;
use crate::window::keyboard::Mods;
use crate::window::popup::PopupKey;

/// Plan reconciliation: `TextLayout::size` alone measures an empty buffer to
/// zero width, and a zero-area node is one `window/pointer.rs::descend`
/// skips outright — an empty `Entry` could never be clicked into focus. GTK
/// reserves the caret's own width even with nothing typed yet, matching
/// `TextView`'s own `CARET_WIDTH_PX` floor (the plan's `measure` omitted
/// this).
const CARET_WIDTH_PX: f32 = 8.0;

/// A `GtkEntry` holding `text`.
#[must_use]
pub fn entry<Msg: Clone + 'static>(text: &str) -> View<Msg> {
    View::new(Kind::Entry).prop(PropName::Text, Prop::Str(Rc::from(text)))
}

/// `GtkEntry`'s own setters and signals.
pub trait EntryExt<Msg>: Sized {
    /// `GtkEntry:placeholder-text`.
    fn placeholder(self, text: &str) -> Self;
    /// `GtkEditable:editable`.
    fn editable(self, on: bool) -> Self;
    /// `GtkEntry:max-length`, in characters.
    fn max_length(self, n: i32) -> Self;
    /// `GtkEntry:visibility`.
    fn visibility(self, on: bool) -> Self;
    /// `GtkEntry:primary-icon-name`, as an `IconRef`.
    fn icon_left(self, icon: IconRef) -> Self;
    /// `GtkEntry:secondary-icon-name`, as an `IconRef`.
    fn icon_right(self, icon: IconRef) -> Self;
    /// `GtkEntry:progress-fraction`.
    fn progress_fraction(self, v: f64) -> Self;
    /// `GtkEntry:progress-pulse-step`.
    fn progress_pulse_step(self, v: f64) -> Self;
    /// `GtkEntry:activates-default`.
    fn activates_default(self, on: bool) -> Self;
    /// `GtkEditable:enable-undo`.
    fn enable_undo(self, on: bool) -> Self;
    /// `GtkEditable:xalign`.
    fn xalign(self, a: f32) -> Self;
    /// `GtkEditable:width-chars`.
    fn width_chars(self, n: i32) -> Self;
    // `GtkEditable::changed` is the inherent `View::on_change`, which shadows
    // any same-named trait method at every call site anyway.
    /// `GtkEntry::activate`.
    fn on_activate(self, msg: Msg) -> Self;
    /// Have all of the text selected whenever this gets the focus, other than by a press in it:
    /// what is typed then takes its place.
    fn selects_all(self, on: bool) -> Self;
    /// `GtkEntry::icon-press`, carrying 0 for the left icon and 1 for the right.
    fn on_icon_press(self, f: impl Fn(usize) -> Msg + 'static) -> Self;
}

impl<Msg: Clone + 'static> EntryExt<Msg> for View<Msg> {
    fn placeholder(self, text: &str) -> Self {
        self.prop(PropName::Placeholder, Prop::Str(Rc::from(text)))
    }
    fn editable(self, on: bool) -> Self {
        self.prop(PropName::Editable, Prop::Bool(on))
    }
    fn max_length(self, n: i32) -> Self {
        self.prop(PropName::MaxLength, Prop::Int(i64::from(n)))
    }
    fn visibility(self, on: bool) -> Self {
        self.prop(PropName::Visibility, Prop::Bool(on))
    }
    fn icon_left(self, icon: IconRef) -> Self {
        self.prop(PropName::Icon, Prop::Icon(icon))
    }
    fn icon_right(self, icon: IconRef) -> Self {
        self.prop(PropName::Paintable, Prop::Icon(icon))
    }
    fn progress_fraction(self, v: f64) -> Self {
        self.prop(PropName::Fraction, Prop::Float(v))
    }
    fn progress_pulse_step(self, v: f64) -> Self {
        self.prop(PropName::Pulse, Prop::Float(v))
    }
    fn activates_default(self, on: bool) -> Self {
        self.prop(PropName::Modal, Prop::Bool(on))
    }
    fn enable_undo(self, on: bool) -> Self {
        self.prop(PropName::EnableUndo, Prop::Bool(on))
    }
    fn xalign(self, a: f32) -> Self {
        self.prop(PropName::Xalign, Prop::Float(f64::from(a)))
    }
    fn width_chars(self, n: i32) -> Self {
        self.prop(PropName::WidthRequest, Prop::Int(i64::from(n)))
    }
    fn on_activate(self, msg: Msg) -> Self {
        self.on(EventKind::Activate, Handler::Unit(msg))
    }
    fn selects_all(self, on: bool) -> Self {
        self.prop(PropName::SelectsAll, Prop::Bool(on))
    }
    fn on_icon_press(self, f: impl Fn(usize) -> Msg + 'static) -> Self {
        self.on(EventKind::Selected, Handler::Index(Rc::new(f)))
    }
}

/// `Kind::Entry`'s controller.
pub struct EntryC {
    /// The shared editing state.
    pub edit: TextEditState,
    /// `[left, right]` `image` subnodes.
    pub icons: [Option<Node>; 2],
    /// What they show. It is drawn here, in the entry's own content box, as
    /// the text is.
    shown: [Option<IconRef>; 2],
    /// The `progress` subnode, when a fraction is set.
    pub progress: Option<Node>,
    /// The context menu's popup, while open.
    pub menu: Option<PopupKey>,
    editable: bool,
    selects_all: bool,
    pointer: PointerState,
    /// M6 drag-and-drop: an `Entry` can offer its text as a source and accept
    /// a drop when the view opts in (the shared helper, deviation M6-D2).
    dnd: DndState,
}

/// The side of an icon, and the theme's margin between it and the text.
const ICON_PX: f32 = 16.0;
const ICON_GAP: f32 = 6.0;

impl EntryC {
    /// The space the icon on `side` takes from the text.
    fn icon_space(&self, side: usize) -> f32 {
        if self.shown[side].is_some() {
            ICON_PX + ICON_GAP
        } else {
            0.0
        }
    }

    /// Where the line of text is in the content box.
    fn text_rect(&self, content: Rect) -> Rect {
        let [left, right] = [0, 1].map(|side| self.icon_space(side));
        let width = (content.width - left - right).max(0.0);
        let beside = Rect::new(content.x + left, content.y, width, content.height);
        self.edit.line_rect(beside)
    }

    /// Where the icon on `side` is in the content box, if there is one.
    fn icon_rect(&self, side: usize, content: Rect) -> Option<Rect> {
        self.shown[side].as_ref()?;
        let x = if side == 0 {
            content.x
        } else {
            content.right() - ICON_PX
        };
        let y = content.y + (content.height - ICON_PX) / 2.0;
        Some(Rect::new(x, y, ICON_PX, ICON_PX))
    }

    fn apply(&self, _node: &Node) {
        if self.editable {
            self.edit.text_node.remove_class("read-only");
        } else {
            self.edit.text_node.add_class("read-only");
        }
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for EntryC {
    fn kind(&self) -> Kind {
        Kind::Entry
    }

    fn drag_offer(&self) -> Option<crate::dnd::DragPayload> {
        self.dnd.offer().filter(|_| self.edit.may_be_told())
    }

    fn drop_accepts(&self, offered: &[&str]) -> bool {
        self.dnd.accepts(offered)
    }

    fn input_shown(
        &self,
        tree: &crate::layout::LayoutTree,
        node: &Node,
    ) -> Option<crate::text_input::Snapshot> {
        self.edit
            .input_shown(ContentHint::NONE, ContentPurpose::Normal, tree, node)
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        // The focus ring only walks nodes carrying `FOCUSABLE_CLASS`
        // (mirrors `SearchEntryC::build`); without this no entry is ever a
        // Tab stop.
        node.add_class(FOCUSABLE_CLASS);
        let privacy = match props.bool(PropName::Visibility, true) {
            true => Privacy::Shown,
            false => Privacy::Hidden,
        };
        let text = props.str(PropName::Text).unwrap_or("");
        let mut edit = TextEditState::build(node, text, privacy, cx);
        edit.placeholder = props.str(PropName::Placeholder).unwrap_or("").to_owned();
        edit.max_length = match props.int(PropName::MaxLength, 0) {
            0 => None,
            n => usize::try_from(n).ok(),
        };
        edit.set_max_bytes(props.int(PropName::MaxBytes, 0));
        edit.undo = UndoStack::new(props.bool(PropName::EnableUndo, true));
        // Plan reconciliation: the plan created `image.left`/`image.right`
        // only when an icon prop was set. GTK's own entry always creates
        // both icon-area widgets — empty ones just paint nothing — and the
        // vendored fixture (Step 1) lists them unconditionally, unlike the
        // bracketed, genuinely-optional `progress` node below. Gating their
        // creation on the icon props made a bare `Entry` fail its own node-
        // tree fixture.
        let left = {
            let image = Node::with_classes("image", &["left"]);
            node.append_child(&image);
            Some(image)
        };
        let right = {
            let image = Node::with_classes("image", &["right"]);
            node.append_child(&image);
            Some(image)
        };
        let progress = props.get(PropName::Fraction).is_some().then(|| {
            let progress = Node::new("progress");
            node.append_child(&progress);
            progress
        });
        let this = EntryC {
            edit,
            icons: [left, right],
            shown: [None, None],
            progress,
            menu: None,
            editable: props.bool(PropName::Editable, true),
            selects_all: props.bool(PropName::SelectsAll, false),
            pointer: PointerState::default(),
            dnd: DndState::default(),
        };
        this.apply(node);
        this
    }

    fn set_prop(&mut self, node: &Node, name: PropName, value: &Prop, cx: &mut BuildCx<'_>) {
        if self.dnd.set_prop(node, name, value) {
            return;
        }
        match (name, value) {
            (PropName::Text, Prop::Str(text)) => self.edit.set_text(text, cx),
            (PropName::Placeholder, Prop::Str(text)) => {
                self.edit.placeholder = text.to_string();
            }
            (PropName::Editable, Prop::Bool(on)) => self.editable = *on,
            (PropName::SelectsAll, _) => {
                self.selects_all = matches!(value, Prop::Bool(true));
            }
            (PropName::EnableUndo, _) => {
                self.edit
                    .undo
                    .set_enabled(!matches!(value, Prop::Bool(false)));
            }
            (PropName::Fraction, _) => {
                let wanted = !matches!(value, Prop::None);
                let end = node.child_count();
                crate::widgets::keep_node(&mut self.progress, wanted, node, end, || {
                    Node::new("progress")
                });
            }
            (PropName::Icon | PropName::Paintable, _) => {
                self.shown[usize::from(name == PropName::Paintable)] = match value {
                    Prop::Icon(icon) => Some(icon.clone()),
                    _ => None,
                };
                self.edit.inset = self.icon_space(0);
            }
            (PropName::Visibility, Prop::Bool(on)) => {
                self.edit.set_visibility(*on);
                self.edit.reshape(cx);
            }
            (PropName::MaxBytes, Prop::Int(n)) => self.edit.set_max_bytes(*n),
            (PropName::MaxLength, Prop::Int(n)) => {
                self.edit.max_length = if *n <= 0 {
                    None
                } else {
                    usize::try_from(*n).ok()
                };
            }
            _ => return,
        }
        self.apply(node);
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if is_for_child(ev, cx) {
            return Vec::new();
        }
        if let Some(out) = self.dnd.on_event(ev, cx) {
            return out;
        }
        // An icon press reports its index and consumes the event. One that
        // nobody listens to is a press on the entry.
        if let Some(local) = left_press(ev)
            && let Some(content) = content_rect_local(cx.tree, cx.node)
            && let Some(index) = (0..2).find(|&side| {
                self.icon_rect(side, content).is_some_and(|r| {
                    (r.x..r.right()).contains(&local.0) && (r.y..r.bottom()).contains(&local.1)
                })
            })
            && let Some(msg) = cx.handlers.fire_index(EventKind::Selected, index)
        {
            cx.handled = true;
            return vec![msg];
        }
        // Plan reconciliation: the plan's `on_event` never granted focus
        // on click, matching the same gap `TextView` had (see that
        // controller's own note) — without this an `Entry` could never
        // receive keyboard focus by any means.
        focus_on_press(ev, cx);
        // The caret follows the click.
        //
        // This hit-tested `local_rect(cx.tree, cx.node, &self.edit.text_node)`,
        // which is `None` for `text` in every frame: `TextEditState::build`
        // appends that subnode itself rather than returning it as a `View`
        // child, so `reconcile`'s trim step detaches it (this controller
        // reserves nothing) and `tree.allocation` never answers for it. The
        // whole block was therefore dead and an `Entry`'s caret could not be
        // placed by clicking at all -- it stayed where `TextEditState::build`
        // put it (`cursor: text.len()`), so a click anywhere in the entry,
        // followed by typing, appended at the end of the buffer.
        // `SearchEntryC` and `PasswordEntryC` both already carry the fix and
        // say so in their own notes; `content_rect_local` derives the same
        // region from this controller's own allocation, which
        // `window/pointer.rs::descend` does stop at.
        //
        // `buffer_offset_at`, not `layout.byte_at`, for the same reason
        // `PasswordEntryC` gives: with `GtkEntry:visibility` off the layout is
        // over the invisible character, whose byte offsets are not the
        // buffer's -- a bare `byte_at` can land the cursor past the end of a
        // shorter buffer, or inside one of its codepoints, which
        // `TextEditState::insert`'s own `String::replace_range` then panics
        // on.
        if let Some(content) = content_rect_local(cx.tree, cx.node) {
            let rect = self.text_rect(content);
            let shifted = shift_event(ev, rect);
            self.pointer.observe(
                &self.edit.text_node,
                &shifted,
                Some(Rect::new(0.0, 0.0, rect.width, rect.height)),
            );
            if let Some(local) = left_press(&shifted) {
                self.edit.cursor = self.edit.buffer_offset_at(local);
                self.edit.anchor = None;
                cx.handled = true;
            }
        }
        if let Event::FocusIn { cause } = ev
            && self.selects_all
            && *cause != crate::window::focus::FocusCause::Pointer
        {
            self.edit.select_all();
        }
        // An IME session follows the focus; composition applies to the
        // shared engine. See `TextEditState::ime_event`.
        if let Some(msgs) = self
            .edit
            .ime_event(ev, cx, ContentHint::NONE, ContentPurpose::Normal)
        {
            return msgs;
        }
        let Event::Key(key) = ev else {
            return Vec::new();
        };
        if !self.editable {
            use xkbcommon::xkb::keysyms;
            let sym = key.plain_keysym();
            // Neither changes the text.
            let moves = matches!(sym, keysyms::KEY_Left | keysyms::KEY_Right);
            let ends = matches!(
                sym,
                keysyms::KEY_Return | keysyms::KEY_KP_Enter | keysyms::KEY_ISO_Enter
            );
            let mods = key.effective_mods();
            let copies = mods.contains(Mods::CTRL)
                && !mods.intersects(Mods::SHIFT | Mods::ALT | Mods::LOGO)
                && matches!(
                    key.shortcut_letter().0,
                    keysyms::KEY_c | keysyms::KEY_Insert
                );
            if !moves && !ends && !copies {
                return Vec::new();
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
                    .ime_resync(cx, ContentHint::NONE, ContentPurpose::Normal);
                cx.handlers
                    .fire_text(EventKind::Change, &self.edit.buffer)
                    .map_or_else(Vec::new, |m| vec![m])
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
            .ime_catch_up(cx, ContentHint::NONE, ContentPurpose::Normal);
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
        let icons = self.icon_space(0) + self.icon_space(1);
        let h = if icons > 0.0 { h.max(ICON_PX) } else { h };
        Some((w.max(CARET_WIDTH_PX) + icons, h))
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
        for (side, icon) in self.shown.iter().enumerate() {
            if let (Some(icon), Some(rect)) = (icon, self.icon_rect(side, alloc.content_box)) {
                crate::paint::icon::paint_icon(canvas, icon, rect, style, cx);
            }
        }
        let content = self.text_rect(alloc.content_box);
        self.edit.paint(canvas, content, style, cx);
        let _ = &self.menu;
        true
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use crate::view::cmd::Cmd;
    use crate::view::controller::{Controller, Event};
    use crate::view::{EventKind, Handler, Handlers, Kind, Prop, PropName, Props};
    use crate::widgets::{BuiltWidget, Headless, build_widget};
    use crate::window::focus::FocusCause;

    fn entry_hi() -> (Headless, BuiltWidget<String>) {
        let mut props = Props::default();
        props.set(PropName::Text, Prop::Str("hi".into()));
        (Headless::new(), build_widget::<String>(Kind::Entry, &props))
    }

    fn ime_cmds(cmds: &[Cmd<String>]) -> (bool, bool, bool) {
        let mut enable = false;
        let mut sync = false;
        let mut disable = false;
        for cmd in cmds {
            match cmd {
                Cmd::ImeEnable { .. } => enable = true,
                Cmd::ImeSync(sync_snapshot)
                    if sync_snapshot.surrounding.as_deref() == Some("hi") =>
                {
                    sync = true
                }
                Cmd::ImeSync(_) => {}
                Cmd::ImeDisable => disable = true,
                _ => {}
            }
        }
        (enable, sync, disable)
    }

    #[test]
    fn focus_in_enables_ime_and_syncs_the_buffer() {
        // mutation: push only `ImeEnable` and the IME activates with no
        // surrounding text; mutation: push neither and this sees no cmds.
        let (mut hx, built) = entry_hi();
        let mut c = built.controller;
        let mut cx = hx.event_cx::<String>(&built.node);
        c.on_event(
            &Event::FocusIn {
                cause: FocusCause::Pointer,
            },
            &mut cx,
        );
        let (enable, sync, _) = ime_cmds(cx.cmds);
        assert!(enable, "FocusIn must enable IME, saw {:?}", cx.cmds);
        assert!(sync, "FocusIn must sync surrounding, saw {:?}", cx.cmds);
    }

    /// What is typed in a field that is gone to takes the place of what was there, if the field is
    /// to have it so. A press in it places the caret.
    // Mutation checks: select it with a press too; select it in every field.
    #[test]
    fn a_field_that_is_gone_to_has_its_text_selected() {
        for (selects, cause, is_selected) in [
            (true, FocusCause::Programmatic, true),
            (true, FocusCause::Keyboard, true),
            (true, FocusCause::Pointer, false),
            (false, FocusCause::Keyboard, false),
        ] {
            let mut props = Props::default();
            props.set(PropName::Text, Prop::Str("hi".into()));
            props.set(PropName::SelectsAll, Prop::Bool(selects));
            let mut hx = Headless::new();
            let built = build_widget::<String>(Kind::Entry, &props);
            let mut c = built.controller;
            let mut cx = hx.event_cx::<String>(&built.node);
            c.on_event(&Event::FocusIn { cause }, &mut cx);
            let has = built
                .node
                .descendants()
                .any(|node| &*node.name() == "selection");
            assert_eq!(has, is_selected, "{selects} {cause:?}");
        }
    }

    /// A popup that closes gives the keyboard back to its window, whose entry
    /// had the focus all along; its session has to be started again.
    #[test]
    fn a_surface_that_gets_the_ime_back_enables_it_again() {
        let (mut hx, built) = entry_hi();
        let mut c = built.controller;
        let mut cx = hx.event_cx::<String>(&built.node);
        c.on_event(&Event::TextInputEnter, &mut cx);
        let (enable, sync, _) = ime_cmds(cx.cmds);
        assert!(enable && sync, "saw {:?}", cx.cmds);
    }

    /// What was being composed goes with the session: the input method will
    /// not say so.
    #[test]
    fn the_end_of_an_ime_session_drops_the_preedit() {
        for end in [Event::TextInputLeave, Event::FocusOut] {
            let (mut hx, built) = entry_hi();
            let mut c = built.controller;
            let mut cx = hx.event_cx::<String>(&built.node);
            c.on_event(
                &Event::ImePreedit {
                    text: "に".into(),
                    cursor_begin: 3,
                    cursor_end: 3,
                },
                &mut cx,
            );
            let preedit = |c: &dyn crate::view::Controller<String>| {
                let entry = (c as &dyn std::any::Any).downcast_ref::<super::EntryC>();
                entry.expect("an entry").edit.preedit.clone()
            };
            assert!(preedit(c.as_ref()).is_some());
            c.on_event(&end, &mut cx);
            assert_eq!(preedit(c.as_ref()), None, "after {end:?}");
        }
    }

    /// What cannot be changed can be copied all the same.
    // Mutation checks: paste as well; copy nothing.
    #[test]
    fn a_text_that_cannot_be_changed_can_be_copied() {
        for (key, copied) in [("c", Some("hi")), ("Insert", Some("hi")), ("v", None)] {
            let mut props = Props::default();
            props.set(PropName::Text, Prop::Str("hi".into()));
            props.set(PropName::Editable, Prop::Bool(false));
            let mut built = build_widget::<String>(Kind::Entry, &props);
            let any: &mut dyn std::any::Any = built.controller.as_mut();
            let entry = any.downcast_mut::<super::EntryC>().expect("an entry");
            (entry.edit.anchor, entry.edit.cursor) = (Some(0), 2);
            let mut hx = Headless::new();
            let mut cx = hx.event_cx::<String>(&built.node);
            cx.clipboard.copy("other", 0);
            let key = Headless::key_with_mods(key, &["Control"]);
            built.controller.on_event(&Event::Key(key), &mut cx);
            let has = cx.cmds.iter().find_map(|cmd| match cmd {
                Cmd::Copy(text) => Some(text.as_str()),
                _ => None,
            });
            assert_eq!(has, copied);
            let any: &dyn std::any::Any = built.controller.as_ref();
            let entry = any.downcast_ref::<super::EntryC>().expect("an entry");
            assert_eq!(entry.edit.buffer, "hi");
        }
    }

    /// Mutation check: do not look at `Shift`.
    #[test]
    fn ctrl_shift_v_is_left_to_the_application() {
        use crate::window::keyboard::Mods;
        for (mods, handled) in [(Mods::CTRL, true), (Mods::CTRL | Mods::SHIFT, false)] {
            let (mut hx, built) = entry_hi();
            let mut c = built.controller;
            let mut cx = hx.event_cx::<String>(&built.node);
            let mut key = Headless::key(if handled { "v" } else { "V" });
            key.mods = mods;
            key.consumed = Mods::SHIFT;
            assert!(c.on_event(&Event::Key(key), &mut cx).is_empty());
            assert_eq!(cx.handled, handled, "{mods:?}");
        }
    }

    /// Mutation check: leave the inset out of `ime_sync_cmd`.
    #[test]
    fn the_input_method_is_told_where_the_text_is_beside_an_icon() {
        let caret = |icon: bool| {
            let mut props = Props::default();
            props.set(PropName::Text, Prop::Str("hi".into()));
            if icon {
                let name = Rc::from("edit-find-symbolic");
                props.set(PropName::Icon, Prop::Icon(super::IconRef::Theme { name }));
            }
            let built = build_widget::<String>(Kind::Entry, &props);
            let mut controller = built.controller;
            let mut hx = Headless::new();
            hx.place_row(&built.node, 40.0);
            let mut cx = hx.event_cx::<String>(&built.node);
            controller.on_event(&Event::TextInputEnter, &mut cx);
            let sent = cx.cmds.iter().find_map(|cmd| match cmd {
                Cmd::ImeSync(snapshot) => Some(snapshot.cursor_rect.0),
                _ => None,
            });
            sent.expect("a snapshot")
        };
        assert_eq!(caret(true) - caret(false), 22);
    }

    #[test]
    fn focus_out_disables_ime() {
        // mutation: drop the `FocusOut` arm and the IME session leaks across
        // focus moves.
        let (mut hx, built) = entry_hi();
        let mut c = built.controller;
        let mut cx = hx.event_cx::<String>(&built.node);
        c.on_event(&Event::FocusOut, &mut cx);
        let (_, _, disable) = ime_cmds(cx.cmds);
        assert!(disable, "FocusOut must disable IME, saw {:?}", cx.cmds);
    }

    #[test]
    fn an_ime_commit_applies_and_fires_change() {
        // mutation: apply the commit without firing `Change` and the model
        // never learns the composed text.
        let (mut hx, built) = entry_hi();
        let mut c = built.controller;
        let mut cx = hx.event_cx_with_handlers(&built.node, |handlers: &mut Handlers<String>| {
            handlers.set(
                EventKind::Change,
                Handler::Text(Rc::new(|text: &str| text.to_owned())),
            );
        });
        let msgs = c.on_event(&Event::ImeCommit("に".into()), &mut cx);
        assert_eq!(msgs, vec!["hiに".to_owned()]);
    }

    #[test]
    fn an_ime_preedit_is_display_only() {
        // mutation: fire `Change` for a preedit and the model learns text
        // the user has not committed.
        let (mut hx, built) = entry_hi();
        let mut c = built.controller;
        let mut cx = hx.event_cx_with_handlers(&built.node, |handlers: &mut Handlers<String>| {
            handlers.set(
                EventKind::Change,
                Handler::Text(Rc::new(|text: &str| text.to_owned())),
            );
        });
        let msgs = c.on_event(
            &Event::ImePreedit {
                text: "に".into(),
                cursor_begin: 3,
                cursor_end: 3,
            },
            &mut cx,
        );
        assert!(
            msgs.is_empty(),
            "a preedit must not fire Change, saw {msgs:?}"
        );
        assert!(
            cx.cmds.is_empty(),
            "a preedit sends nothing, saw {:?}",
            cx.cmds
        );
    }

    #[test]
    fn a_key_edit_resyncs_the_ime() {
        // mutation: skip the sync on `Changed` and the IME keeps composing
        // against stale surrounding text.
        let (mut hx, built) = entry_hi();
        let mut c = built.controller;
        let mut cx = hx.event_cx::<String>(&built.node);
        let mut key = Headless::key("a");
        key.utf8 = Some("!".to_owned());
        c.on_event(&Event::Key(key), &mut cx);
        let syncs: Vec<_> = cx
            .cmds
            .iter()
            .filter_map(|cmd| match cmd {
                Cmd::ImeSync(snapshot) => snapshot.surrounding.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(syncs, vec!["hi!".to_owned()], "saw {:?}", cx.cmds);
    }

    /// Every way to change the text of a field, and to have it told, with what the field is: the
    /// commands and what they print as.
    fn told_of(
        kind: Kind,
        is_shown: bool,
        steps: &[(&str, Event)],
    ) -> Vec<(String, crate::text_input::Snapshot)> {
        use crate::widgets::password_entry::PasswordEntryC;
        let mut props = Props::default();
        props.set(PropName::Text, Prop::Str("geheim".into()));
        props.set(PropName::Visibility, Prop::Bool(is_shown));
        let mut hx = Headless::new();
        let built = build_widget::<String>(kind, &props);
        hx.place_row(&built.node, 200.0);
        let mut c = built.controller;
        let any: &mut dyn std::any::Any = c.as_mut();
        if let Some(c) = any.downcast_mut::<PasswordEntryC>() {
            c.edit.set_visibility(is_shown);
        }
        let mut told = Vec::new();
        for (name, event) in steps {
            Controller::<String>::measure(c.as_mut(), (None, None), &mut hx.cx());
            let mut cx = hx.event_cx::<String>(&built.node);
            c.on_event(event, &mut cx);
            c.tick(std::time::Duration::ZERO, &mut cx);
            for cmd in cx.cmds.iter() {
                let printed = format!("{cmd:?}");
                assert!(!printed.contains("geh"), "{name}: {printed}");
                match cmd {
                    Cmd::ImeSync(it) => {
                        told.push((format!("{kind:?} {is_shown} {name}"), it.clone()))
                    }
                    Cmd::ImeEnable { hint, purpose } => {
                        assert_eq!((*hint & 0x80, *purpose), (0x80, 8), "{name}");
                    }
                    _ => {}
                }
            }
        }
        told
    }

    /// Nothing of a password goes to an input method, hidden or shown, nor of what an entry hides:
    /// not the text, nor by the caret how long it is.
    // Mutation checks: tell of the text that is hidden, or of a password that is shown; of where
    // the caret is; leave the hint or the purpose as the widget has it.
    #[test]
    fn nothing_of_a_hidden_text_is_told() {
        let focus = || Event::FocusIn {
            cause: FocusCause::Pointer,
        };
        let key = |name: &str, utf8: Option<&str>| {
            let mut key = Headless::key(name);
            key.utf8 = utf8.map(str::to_owned);
            Event::Key(key)
        };
        let steps = [
            ("focus", focus()),
            ("key", key("a", Some("a"))),
            ("commit", Event::ImeCommit("gehe".into())),
            ("home", key("Home", None)),
            ("delete", key("Delete", None)),
            (
                "taken away",
                Event::ImeDelete {
                    before: 0,
                    after: 2,
                },
            ),
            ("back", Event::TextInputEnter),
        ];
        for (kind, is_shown, hint) in [
            (Kind::PasswordEntry, false, 0xc0),
            (Kind::PasswordEntry, true, 0x80),
            (Kind::Entry, false, 0xc0),
        ] {
            let told = told_of(kind, is_shown, &steps);
            assert!(told.len() >= 6, "{kind:?} {is_shown}: {told:?}");
            let caret = told[0].1.cursor_rect;
            for (when, it) in &told {
                assert_eq!(it.surrounding, None, "{when}");
                assert_eq!((it.cursor, it.anchor), (0, 0), "{when}");
                assert_eq!((it.hint, it.purpose), (hint, 8), "{when}");
                assert_eq!(it.cursor_rect, caret, "{when}");
            }
        }
    }

    /// Who has the focus as its text is hidden, or shown, says so without a key.
    // Mutation checks: do not catch up; do it again with each tick.
    #[test]
    fn a_field_that_hides_its_text_says_so() {
        let (mut hx, built) = entry_hi();
        let mut c = built.controller;
        let focus = Event::FocusIn {
            cause: FocusCause::Pointer,
        };
        c.on_event(&focus, &mut hx.event_cx::<String>(&built.node));
        let now = std::time::Duration::ZERO;
        for (is_shown, text, content) in [
            (false, None, (0xc0, 8)),
            (true, Some("hi"), (0, 0)),
            (false, None, (0xc0, 8)),
        ] {
            c.set_prop(
                &built.node,
                PropName::Visibility,
                &Prop::Bool(is_shown),
                &mut hx.cx(),
            );
            assert_eq!(c.next_deadline(now), Some(now), "{is_shown}");
            let mut cx = hx.event_cx::<String>(&built.node);
            c.tick(now, &mut cx);
            c.tick(now, &mut cx);
            let [Cmd::ImeSync(it)] = cx.cmds.as_slice() else {
                panic!("{is_shown}: {:?}", cx.cmds);
            };
            assert_eq!(it.surrounding.as_deref(), text);
            assert_eq!((it.hint, it.purpose), content);
            assert_eq!(c.next_deadline(now), None);
        }
        // Without the focus there is nobody to tell.
        c.on_event(&Event::FocusOut, &mut hx.event_cx::<String>(&built.node));
        let shown = Prop::Bool(true);
        c.set_prop(&built.node, PropName::Visibility, &shown, &mut hx.cx());
        let mut cx = hx.event_cx::<String>(&built.node);
        c.tick(now, &mut cx);
        assert!(cx.cmds.is_empty(), "{:?}", cx.cmds);

        // A password is as secret when it is shown.
        let mut props = Props::default();
        props.set(PropName::Text, Prop::Str("geheim".into()));
        let built = build_widget::<String>(Kind::PasswordEntry, &props);
        let mut c = built.controller;
        c.on_event(&focus, &mut hx.event_cx::<String>(&built.node));
        for (is_shown, hint) in [(true, 0x80), (false, 0xc0)] {
            let any: &mut dyn std::any::Any = c.as_mut();
            let field = any.downcast_mut::<crate::widgets::password_entry::PasswordEntryC>();
            field.expect("its controller").edit.set_visibility(is_shown);
            let mut cx = hx.event_cx::<String>(&built.node);
            c.tick(now, &mut cx);
            let [Cmd::ImeSync(it)] = cx.cmds.as_slice() else {
                panic!("{is_shown}: {:?}", cx.cmds);
            };
            assert_eq!((it.surrounding.as_deref(), it.hint), (None, hint));
        }
    }

    /// No step of the undo stack goes from a text that is hidden to one that is shown, or back, and
    /// what is hidden is not dragged away.
    // Mutation checks: record what is hidden; keep the steps as it is hidden or shown; offer it.
    #[test]
    fn what_was_hidden_is_not_undone_into_sight() {
        let (mut hx, built) = entry_hi();
        let mut c = built.controller;
        let drag = Prop::Str("geheim".into());
        c.set_prop(&built.node, PropName::DragSource, &drag, &mut hx.cx());
        let text_after = |c: &mut dyn Controller<String>, hx: &mut Headless, key| {
            c.on_event(&Event::Key(key), &mut hx.event_cx::<String>(&built.node));
            let any: &dyn std::any::Any = c;
            let entry = any.downcast_ref::<super::EntryC>().expect("an entry");
            entry.edit.buffer.clone()
        };
        let typed = |text: &str| {
            let mut key = Headless::key(text);
            key.utf8 = Some(text.to_owned());
            key
        };
        assert_eq!(text_after(c.as_mut(), &mut hx, typed("a")), "hia");
        for (is_shown, now) in [(false, "hiab"), (true, "hiabb")] {
            let shown = Prop::Bool(is_shown);
            c.set_prop(&built.node, PropName::Visibility, &shown, &mut hx.cx());
            assert_eq!(c.drag_offer().is_some(), is_shown);
            let undone = |c: &mut dyn Controller<String>, hx: &mut Headless| {
                ["z", "z", "y", "y"]
                    .map(|key| text_after(c, hx, Headless::key_with_mods(key, &["Control"])))
            };
            let before = &now[..now.len() - 1];
            assert_eq!(undone(c.as_mut(), &mut hx), [before; 4], "{is_shown}");
            assert_eq!(text_after(c.as_mut(), &mut hx, typed("b")), now);
            let step = if is_shown { before } else { now };
            assert_eq!(undone(c.as_mut(), &mut hx), [step, step, now, now]);
        }
    }

    /// A text that is hidden from the start is not even shaped then.
    // Mutation checks: build a password, or an entry that hides its text, as any other, and hide it
    // after that.
    #[test]
    fn a_hidden_text_is_not_kept_as_its_field_is_built() {
        use crate::widgets::password_entry::PasswordEntryC;
        for (kind, is_shown, is_kept) in [
            (Kind::Entry, true, true),
            (Kind::Entry, false, false),
            (Kind::PasswordEntry, true, false),
        ] {
            let mut props = Props::default();
            props.set(PropName::Text, Prop::Str("geheim".into()));
            props.set(PropName::Visibility, Prop::Bool(is_shown));
            let mut hx = Headless::new();
            let node = crate::css::node::Node::new("entry");
            let text = if kind == Kind::Entry {
                let mut c =
                    <super::EntryC as Controller<String>>::build(&node, &props, &mut hx.cx());
                Controller::<String>::measure(&mut c, (None, None), &mut hx.cx());
                c.edit.buffer.clone()
            } else {
                let mut c =
                    <PasswordEntryC as Controller<String>>::build(&node, &props, &mut hx.cx());
                Controller::<String>::measure(&mut c, (None, None), &mut hx.cx());
                c.edit.buffer.clone()
            };
            assert_eq!(text, "geheim");
            let has_it = hx.cx().fonts.has_shaped("geheim");
            assert_eq!(has_it, is_kept, "{kind:?} {is_shown}");
        }
    }

    /// What was being composed is gone with the session, as a text is hidden, and that of a
    /// password stays, whose session goes on.
    // Mutation checks: keep it; drop that of a password too; drop it as a text is shown.
    #[test]
    fn what_is_composed_ends_as_the_text_is_hidden() {
        use crate::widgets::password_entry::PasswordEntryC;
        fn edit(c: &mut dyn Controller<String>) -> &mut crate::widgets::edit::TextEditState {
            let is_entry = c.kind() == Kind::Entry;
            let any: &mut dyn std::any::Any = c;
            if is_entry {
                &mut any.downcast_mut::<super::EntryC>().expect("it").edit
            } else {
                &mut any.downcast_mut::<PasswordEntryC>().expect("it").edit
            }
        }
        for (kind, is_shown, is_left) in [
            (Kind::Entry, false, false),
            (Kind::Entry, true, true),
            (Kind::PasswordEntry, false, true),
            (Kind::PasswordEntry, true, true),
        ] {
            let mut hx = Headless::new();
            let built = build_widget::<String>(kind, &Props::default());
            let mut c = built.controller;
            edit(c.as_mut()).set_visibility(!is_shown);
            for event in [
                Event::TextInputEnter,
                Event::ImePreedit {
                    text: "geh".into(),
                    cursor_begin: 3,
                    cursor_end: 3,
                },
            ] {
                c.on_event(&event, &mut hx.event_cx::<String>(&built.node));
            }
            edit(c.as_mut()).set_visibility(is_shown);
            assert!(edit(c.as_mut()).preedit.is_some());
            c.tick(
                std::time::Duration::ZERO,
                &mut hx.event_cx::<String>(&built.node),
            );
            let left = edit(c.as_mut()).preedit.is_some();
            assert_eq!(left, is_left, "{kind:?} {is_shown}");
        }
    }

    /// The cache of what was shaped has nothing of a password that is shown, however long it is,
    /// and that of a plain text.
    // Mutation check: shape it as any other text.
    #[test]
    fn a_password_that_is_shown_is_not_kept_as_it_is_shaped() {
        use crate::widgets::password_entry::PasswordEntryC;
        for text in ["geheim".to_owned(), "geheim ".repeat(700)] {
            for (kind, is_kept) in [(Kind::Entry, true), (Kind::PasswordEntry, false)] {
                let mut hx = Headless::new();
                let built = build_widget::<String>(kind, &Props::default());
                let mut c = built.controller;
                let any: &mut dyn std::any::Any = c.as_mut();
                if let Some(c) = any.downcast_mut::<PasswordEntryC>() {
                    c.edit.set_visibility(true);
                }
                let shown = Prop::Str(text.as_str().into());
                c.set_prop(&built.node, PropName::Text, &shown, &mut hx.cx());
                let size = c.measure((None, None), &mut hx.cx()).expect("a size");
                assert!(size.0 > 20.0);
                assert_eq!(hx.cx().fonts.has_shaped("geheim"), is_kept, "{kind:?}");
            }
        }
    }

    /// Mutation check: print the view as any other.
    #[test]
    fn a_view_does_not_print_what_it_hides() {
        use crate::view::View;
        use crate::widgets::entry::{EntryExt as _, entry};
        use crate::widgets::password_entry::password_entry;
        let printed = |view: View<String>| format!("{view:?}");
        assert!(printed(entry("geheim")).contains("geheim"));
        assert!(!printed(entry("geheim").visibility(false)).contains("geheim"));
        assert!(!printed(password_entry("geheim")).contains("geheim"));
        let said = crate::window::InputEvent::ImeCommit("geheim".into());
        assert!(!format!("{said:?}").contains("geheim"));
    }
}
