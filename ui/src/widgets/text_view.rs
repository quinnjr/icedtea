//! `GtkTextView` — `Kind::TextView`, CSS node `textview`, always `.view`.
//!
//! ```text
//! textview.view
//! ├── border.top
//! ├── border.left
//! ├── text
//! │   ╰── [selection]
//! ├── border.right
//! ├── border.bottom
//! ╰── [window.popup]
//! ```
//!
//! Plain text only (spec §Out of scope). Editing keys follow `GtkText`'s own
//! table, which contract §5.3 makes the single source for the whole family.

use std::rc::Rc;
use std::time::Duration;

use crate::css::computed::ComputedStyle;
use crate::css::node::Node;
use crate::layout::{LayoutTree, Rect};
use crate::text::{Ellipsize, FontDatabase, TextLayout, WrapMode, step};
use crate::text_input::{
    ContentHint, ContentPurpose, Preedit, Snapshot, apply_commit_string, apply_delete_surrounding,
    caret_surface_rect,
};
use crate::view::cmd::Cmd;
use crate::view::controller::{Controller, Event, EventCx};
use crate::view::{BuildCx, EventKind, Kind, Prop, PropName, Props, View};
use crate::widgets::composing::{Composing, Room, Word};
use crate::widgets::edit::{ClipKey, UndoStack, clamp_to_boundary};
use crate::widgets::layouts::Layouts;
use crate::widgets::{
    PointerState, content_rect_local, focus_on_press, is_for_child, left_press, shift_event,
};
use crate::window::focus::FOCUSABLE_CLASS;
use crate::window::keyboard::Mods;
use crate::window::pointer::Kinetic;

/// The least width that a view asks for, or all there is if the layout says that it is less, which
/// it does not always. An empty one can be hit with the pointer then, and there is room to see
/// something of what is composed in it, which is no part of its text yet.
const LEAST_WIDTH: f32 = 48.0;

/// A `GtkTextView` over `text`.
#[must_use]
pub fn text_view<Msg: Clone + 'static>(text: &str) -> View<Msg> {
    View::new(Kind::TextView).prop(PropName::Text, Prop::Str(Rc::from(text)))
}

/// `GtkTextView`'s own setters.
pub trait TextViewExt<Msg>: Sized {
    /// `GtkTextView:editable`.
    fn editable(self, on: bool) -> Self;
    /// `GtkTextView:wrap-mode`.
    fn wrap_mode(self, mode: WrapMode) -> Self;
    /// `GtkTextView:monospace`.
    fn monospace(self, on: bool) -> Self;
    /// `GtkTextView:cursor-visible`.
    fn cursor_visible(self, on: bool) -> Self;
    /// `GtkTextView:left-margin`.
    fn left_margin(self, px: i32) -> Self;
    /// `GtkTextView:right-margin`.
    fn right_margin(self, px: i32) -> Self;
    /// `GtkTextView:top-margin`.
    fn top_margin(self, px: i32) -> Self;
    /// `GtkTextView:bottom-margin`.
    fn bottom_margin(self, px: i32) -> Self;
    /// `GtkTextView:enable-undo`.
    fn enable_undo(self, on: bool) -> Self;
    // `GtkTextBuffer::changed` is the inherent `View::on_change`, which
    // shadows any same-named trait method at every call site anyway.
}

impl<Msg: Clone + 'static> TextViewExt<Msg> for View<Msg> {
    fn editable(self, on: bool) -> Self {
        self.prop(PropName::Editable, Prop::Bool(on))
    }
    fn wrap_mode(self, mode: WrapMode) -> Self {
        self.prop(
            PropName::Wrap,
            Prop::Enum(match mode {
                WrapMode::None => 0,
                WrapMode::Word => 1,
                WrapMode::Char => 2,
                WrapMode::WordChar => 3,
            }),
        )
    }
    fn monospace(self, on: bool) -> Self {
        self.prop(PropName::Homogeneous, Prop::Bool(on))
    }
    fn cursor_visible(self, on: bool) -> Self {
        self.prop(PropName::Visibility, Prop::Bool(on))
    }
    fn left_margin(self, px: i32) -> Self {
        self.prop(PropName::Column, Prop::Int(i64::from(px)))
    }
    fn right_margin(self, px: i32) -> Self {
        self.prop(PropName::ColumnSpan, Prop::Int(i64::from(px)))
    }
    fn top_margin(self, px: i32) -> Self {
        self.prop(PropName::Row, Prop::Int(i64::from(px)))
    }
    fn bottom_margin(self, px: i32) -> Self {
        self.prop(PropName::RowSpan, Prop::Int(i64::from(px)))
    }
    fn enable_undo(self, on: bool) -> Self {
        self.prop(PropName::EnableUndo, Prop::Bool(on))
    }
}

/// `GtkTextView:wrap-mode`, as [`TextViewExt::wrap_mode`] sets it.
fn wrap_from(prop: Option<&Prop>) -> WrapMode {
    match prop {
        Some(Prop::Enum(1)) => WrapMode::Word,
        Some(Prop::Enum(2)) => WrapMode::Char,
        Some(Prop::Enum(3)) => WrapMode::WordChar,
        _ => WrapMode::None,
    }
}

/// `Kind::TextView`'s controller.
pub struct TextViewC {
    /// The plain-text buffer.
    pub buffer: String,
    /// The wrapped paragraph over `buffer`.
    pub layout: TextLayout,
    /// Its font, and the paragraph at other widths.
    pub layouts: Layouts,
    /// Whether it has the focus, and so shows the cursor.
    focused: bool,
    /// Cursor byte offset.
    pub cursor: usize,
    /// Selection anchor; `None` means no selection.
    pub anchor: Option<usize>,
    /// Scroll offset in px: to the right while what is being composed would not fit otherwise.
    pub scroll: (f32, f32),
    /// Kinetic scrolling state, fed from touch and finger axis events.
    pub kinetic: Kinetic,
    /// The `text` subnode.
    pub text_node: Node,
    /// The `selection` subnode, present only while a selection exists.
    pub selection_node: Option<Node>,
    /// The in-flight IME preedit: display-only text that never touches
    /// [`TextViewC::buffer`] until a `commit_string` arrives.
    pub preedit: Option<Preedit>,
    /// The text with that in it, as it was laid out last.
    composing: Option<Composing>,
    /// The undo stack, honouring `GtkTextView:enable-undo`.
    pub undo: UndoStack,
    editable: bool,
    wrap: WrapMode,
    pointer: PointerState,
}

impl TextViewC {
    fn reshape(&mut self, cx: &mut BuildCx<'_>, width: Option<f32>) {
        self.reshape_in(cx.fonts, width);
    }

    fn reshape_in(&mut self, fonts: &mut FontDatabase, width: Option<f32>) {
        self.layouts
            .fit(&mut self.layout, &self.buffer, width, |style| {
                TextLayout::build(
                    &self.buffer,
                    style,
                    fonts,
                    width,
                    self.wrap,
                    Ellipsize::None,
                )
            });
    }

    /// The text with what is being composed in it, as it was laid out last.
    fn composing(&self) -> Option<&Composing> {
        self.composing.as_ref().filter(|_| self.preedit.is_some())
    }

    /// Lay out the text with what is being composed in it, unless it is: for the width that the
    /// text is laid out for, and only the paragraph that it is in.
    fn compose(&mut self, fonts: &mut FontDatabase) {
        let last = self.composing.take();
        let Some(preedit) = &self.preedit else {
            return;
        };
        let selected = self.selection_range();
        let (before, after) = (&self.buffer[..selected.start], &self.buffer[selected.end..]);
        let text = [before, &preedit.text, after].concat();
        let style = self.layouts.style();
        let (width, wrap) = (self.layouts.width(), self.wrap);
        let room = Room {
            style: style.clone(),
            width,
            wrap,
        };
        let word = Word::new(preedit, &selected, |at| at);
        let composing = Composing::new(last, &text, word, (room, false), || {
            self.layout
                .replaced(selected, &preedit.text, style, fonts, (width, wrap))
        });
        self.composing = Some(composing);
    }

    /// Keep the `selection` subnode in sync with `anchor`.
    fn sync_selection(&mut self) {
        let has = self.anchor.is_some_and(|a| a != self.cursor);
        match (has, self.selection_node.take()) {
            (true, Some(node)) => self.selection_node = Some(node),
            (true, None) => {
                let node = Node::new("selection");
                self.text_node.append_child(&node);
                self.selection_node = Some(node);
            }
            (false, Some(node)) => node.detach(),
            (false, None) => {}
        }
    }

    /// The `ImeEnable` + `ImeSync` pair for `FocusIn`: a wrapped view is
    /// multiline, so the IME offers a matching layout.
    fn ime_enable_cmds<Msg>(&self, tree: &LayoutTree, node: &Node) -> [Cmd<Msg>; 2] {
        [
            Cmd::ImeEnable {
                hint: ContentHint::MULTILINE.wire(),
                purpose: ContentPurpose::Normal.wire(),
            },
            self.ime_sync_cmd(tree, node),
        ]
    }

    /// The `ImeSync` for a buffer or caret move while focused.
    fn ime_sync_cmd<Msg>(&self, tree: &LayoutTree, node: &Node) -> Cmd<Msg> {
        Cmd::ImeSync(self.snapshot(tree, node))
    }

    fn snapshot(&self, tree: &LayoutTree, node: &Node) -> Snapshot {
        Snapshot::new(
            &self.buffer,
            self.cursor,
            self.anchor,
            ContentHint::MULTILINE,
            ContentPurpose::Normal,
            self.place(tree, node),
        )
    }

    /// Where the caret is on the surface, or with a selection where that begins, as what is written
    /// goes there. That the text is moved while something is composed is not in it: it is with each
    /// letter, and what an input method writes before it has heard of it is lost.
    fn place(&self, tree: &LayoutTree, node: &Node) -> crate::text_input::CaretPlace {
        let mut caret = self.layout.caret_rect(self.selection_range().start);
        if let Some(at) = tree.allocation(node) {
            caret.x = caret.x.min(at.content_box.width);
        }
        caret_surface_rect(tree, node, &caret, (0.0, self.scroll.1))
    }

    /// Push the `ImeSync` for a buffer or caret move while focused.
    fn ime_resync<Msg>(&mut self, cx: &mut EventCx<'_, Msg>) {
        // It is told before the next layout.
        self.reshape_in(cx.fonts, self.layouts.width());
        let tree = cx.tree;
        let node = cx.node;
        cx.cmds.push(self.ime_sync_cmd(tree, node));
    }

    /// Apply an IME `commit_string`: splice over the selection, record one
    /// undo step, and consume any pending preedit. Returns whether the
    /// buffer changed.
    fn apply_ime_commit(&mut self, text: &str, now: Duration) -> bool {
        let (before, caret) = (self.buffer.clone(), self.selection_range().start);
        let (buffer, cursor) = apply_commit_string(&self.buffer, self.cursor, self.anchor, text);
        self.preedit = None;
        if buffer == before {
            return false;
        }
        self.buffer = buffer;
        self.cursor = cursor;
        self.anchor = None;
        self.undo
            .record((&before, caret), (&self.buffer, self.cursor), now);
        self.sync_selection();
        true
    }

    /// Apply an IME `delete_surrounding_text` (UTF-8 byte lengths around the
    /// cursor, clamped to whole characters). Returns whether the buffer
    /// changed.
    fn apply_ime_delete(&mut self, before_len: u32, after_len: u32, now: Duration) -> bool {
        let (before, caret) = (self.buffer.clone(), self.selection_range().start);
        let (buffer, cursor) =
            apply_delete_surrounding(&self.buffer, self.cursor, before_len, after_len);
        if buffer == before {
            return false;
        }
        self.buffer = buffer;
        self.cursor = cursor;
        self.anchor = None;
        self.undo
            .record((&before, caret), (&self.buffer, self.cursor), now);
        self.sync_selection();
        true
    }

    /// Copy, cut or paste. Returns `true` if the buffer changed.
    fn clip<Msg: Clone + 'static>(&mut self, clip: ClipKey, cx: &mut EventCx<'_, Msg>) -> bool {
        use crate::window::selection::{MAX_OFFER_BYTES, PASTE_WITHIN};
        let range = self.selection_range();
        if matches!(clip, ClipKey::Copy | ClipKey::Cut) && !range.is_empty() {
            cx.cmds
                .push(Cmd::Copy(self.buffer[range.clone()].to_owned()));
        }
        if !self.editable {
            return false;
        }
        let text = match clip {
            ClipKey::Copy => return false,
            ClipKey::Cut => String::new(),
            ClipKey::Held => {
                cx.handled = true;
                return false;
            }
            ClipKey::Paste => {
                cx.handled = true;
                let text = cx.clipboard.paste(PASTE_WITHIN, MAX_OFFER_BYTES);
                let text = text.unwrap_or_default().replace("\r\n", "\n");
                if text.is_empty() {
                    return false;
                }
                let shown = |c: char| match c {
                    '\r' => '\n',
                    '\n' | '\t' => c,
                    c if c.is_control() => ' ',
                    c => c,
                };
                text.chars().map(shown).collect()
            }
        };
        if text.is_empty() && range.is_empty() {
            return false;
        }
        let before = self.buffer.clone();
        self.buffer.replace_range(range.clone(), &text);
        self.cursor = range.start + text.len();
        self.anchor = None;
        self.undo.record(
            (&before, range.start),
            (&self.buffer, self.cursor),
            cx.clock.now(),
        );
        true
    }

    /// Apply one key to the buffer. Returns `true` if the buffer changed.
    fn apply_key(&mut self, key: &crate::window::keyboard::KeyEvent, now: Duration) -> bool {
        use xkbcommon::xkb::keysyms;
        if !key.pressed {
            return false;
        }
        let ctrl = key.effective_mods().contains(Mods::CTRL);
        let shift = key.effective_mods().contains(Mods::SHIFT);
        let extend = |this: &mut Self, to: usize| {
            if shift {
                this.anchor.get_or_insert(this.cursor);
            } else {
                this.anchor = None;
            }
            this.cursor = to;
        };
        let (sym, shifted) = key.shortcut_letter();
        match sym {
            keysyms::KEY_z if ctrl && !shifted => match self.undo.undo() {
                Some((buffer, cursor)) => {
                    self.buffer = buffer;
                    self.cursor = clamp_to_boundary(&self.buffer, cursor);
                    self.anchor = None;
                    true
                }
                None => false,
            },
            keysyms::KEY_y | keysyms::KEY_z if ctrl => match self.undo.redo() {
                Some((buffer, cursor)) => {
                    self.buffer = buffer;
                    self.cursor = clamp_to_boundary(&self.buffer, cursor);
                    self.anchor = None;
                    true
                }
                None => false,
            },
            keysyms::KEY_Left => {
                let to = if ctrl {
                    step::prev_word(&self.buffer, self.cursor)
                } else {
                    step::prev_grapheme(&self.buffer, self.cursor)
                };
                extend(self, to);
                false
            }
            keysyms::KEY_Right => {
                let to = if ctrl {
                    step::next_word(&self.buffer, self.cursor)
                } else {
                    step::next_grapheme(&self.buffer, self.cursor)
                };
                extend(self, to);
                false
            }
            keysyms::KEY_Home => {
                extend(self, 0);
                false
            }
            keysyms::KEY_End => {
                let end = self.buffer.len();
                extend(self, end);
                false
            }
            keysyms::KEY_a if ctrl && !shifted => {
                self.anchor = Some(0);
                self.cursor = self.buffer.len();
                false
            }
            keysyms::KEY_BackSpace if self.editable => {
                let (before, caret) = (self.buffer.clone(), self.selection_range().start);
                let range = self.selection_range();
                if range.is_empty() {
                    let from = step::prev_grapheme(&self.buffer, self.cursor);
                    if from == self.cursor {
                        return false;
                    }
                    self.buffer.replace_range(from..self.cursor, "");
                    self.cursor = from;
                } else {
                    self.buffer.replace_range(range.clone(), "");
                    self.cursor = range.start;
                }
                self.anchor = None;
                self.undo
                    .record((&before, caret), (&self.buffer, self.cursor), now);
                true
            }
            keysyms::KEY_Delete if self.editable => {
                let (before, caret) = (self.buffer.clone(), self.selection_range().start);
                let range = self.selection_range();
                if range.is_empty() {
                    let to = step::next_grapheme(&self.buffer, self.cursor);
                    if to == self.cursor {
                        return false;
                    }
                    self.buffer.replace_range(self.cursor..to, "");
                } else {
                    self.buffer.replace_range(range.clone(), "");
                    self.cursor = range.start;
                }
                self.anchor = None;
                self.undo
                    .record((&before, caret), (&self.buffer, self.cursor), now);
                true
            }
            _ => {
                // As in an entry, a shortcut writes nothing.
                let held = key.effective_mods();
                let types = !held.intersects(Mods::CTRL | Mods::ALT | Mods::LOGO);
                // Return has no text of its own.
                let text = match sym {
                    keysyms::KEY_Return | keysyms::KEY_KP_Enter | keysyms::KEY_ISO_Enter => {
                        Some("\n")
                    }
                    _ => key.utf8.as_deref(),
                };
                let Some(text) = text.filter(|_| self.editable && types) else {
                    return false;
                };
                if text.chars().all(|c| c.is_control() && c != '\n') {
                    return false;
                }
                let (before, caret) = (self.buffer.clone(), self.selection_range().start);
                let range = self.selection_range();
                self.buffer.replace_range(range.clone(), text);
                self.cursor = range.start + text.len();
                self.anchor = None;
                self.undo
                    .record((&before, caret), (&self.buffer, self.cursor), now);
                true
            }
        }
    }

    /// The ordered, clamped selection range; empty when there is no selection.
    fn selection_range(&self) -> std::ops::Range<usize> {
        let anchor = clamp_to_boundary(&self.buffer, self.anchor.unwrap_or(self.cursor));
        let cursor = clamp_to_boundary(&self.buffer, self.cursor);
        anchor.min(cursor)..anchor.max(cursor)
    }
}

impl<Msg: Clone + 'static> Controller<Msg> for TextViewC {
    fn kind(&self) -> Kind {
        Kind::TextView
    }

    fn input_shown(
        &self,
        tree: &crate::layout::LayoutTree,
        node: &Node,
    ) -> Option<crate::text_input::Snapshot> {
        tree.allocation(node)?;
        Some(self.snapshot(tree, node))
    }

    fn build(node: &Node, props: &Props, cx: &mut BuildCx<'_>) -> Self {
        node.add_class("view");
        // The focus ring only walks nodes carrying `FOCUSABLE_CLASS`
        // (mirrors `SearchEntryC::build`); without this no text view is
        // ever a Tab stop.
        node.add_class(FOCUSABLE_CLASS);
        for side in ["top", "left"] {
            let border = Node::with_classes("border", &[side]);
            node.append_child(&border);
        }
        let text_node = Node::new("text");
        node.append_child(&text_node);
        for side in ["right", "bottom"] {
            let border = Node::with_classes("border", &[side]);
            node.append_child(&border);
        }
        let layouts = Layouts::new(cx.env);
        let mut this = TextViewC {
            buffer: props.str(PropName::Text).unwrap_or("").to_owned(),
            layout: TextLayout::build(
                "",
                layouts.style(),
                cx.fonts,
                None,
                WrapMode::None,
                Ellipsize::None,
            ),
            layouts,
            focused: false,
            cursor: 0,
            anchor: None,
            scroll: (0.0, 0.0),
            kinetic: Kinetic::default(),
            text_node,
            selection_node: None,
            preedit: None,
            composing: None,
            undo: UndoStack::new(props.bool(PropName::EnableUndo, true)),
            editable: props.bool(PropName::Editable, true),
            wrap: wrap_from(props.get(PropName::Wrap)),
            pointer: PointerState::default(),
        };
        this.reshape(cx, None);
        this
    }

    fn set_prop(&mut self, _node: &Node, name: PropName, value: &Prop, cx: &mut BuildCx<'_>) {
        match (name, value) {
            (PropName::Text, Prop::Str(text)) => {
                if self.buffer.as_str() != text.as_ref() {
                    self.buffer = text.to_string();
                    self.cursor = clamp_to_boundary(&self.buffer, self.cursor);
                    self.anchor = None;
                    self.preedit = None;
                    // As in the other fields: `TextEditState::set_text`.
                    self.undo.clear();
                    self.reshape(cx, None);
                    self.sync_selection();
                }
            }
            (PropName::Wrap, value) => {
                let wrap = wrap_from(Some(value));
                if self.wrap != wrap {
                    self.wrap = wrap;
                    self.layouts.forget();
                    self.reshape(cx, None);
                }
            }
            (PropName::Editable, Prop::Bool(on)) => {
                self.editable = *on;
                if *on {
                    self.text_node.remove_class("readonly");
                } else {
                    self.text_node.add_class("readonly");
                }
            }
            (PropName::EnableUndo, _) => {
                self.undo.set_enabled(!matches!(value, Prop::Bool(false)));
            }
            _ => {}
        }
    }

    fn on_event(&mut self, ev: &Event, cx: &mut EventCx<'_, Msg>) -> Vec<Msg> {
        if is_for_child(ev, cx) {
            return Vec::new();
        }
        // Left button only, exactly as `GenericC` gates it
        // (`view/controller.rs`): a right- or middle-click neither focuses a
        // GTK text view nor moves its caret.
        // GTK grabs focus to a clicked focusable widget itself; the
        // generic controller does this for every widget it owns
        // (`view/controller.rs`'s `GenericC`), but a dedicated
        // `Controller` — this one included — must repeat it, since
        // nothing above `Controller::on_event` grants focus on click
        // (plan reconciliation: the plan's `on_event` omitted this, and
        // without it `TextView` could never receive keyboard focus).
        focus_on_press(ev, cx);
        // Not `local_rect` of `text_node`: that has no place in the layout, and
        // the caret never went where the click was (see `EntryC::on_event`).
        if let Some(rect) = content_rect_local(cx.tree, cx.node) {
            let shifted = shift_event(ev, rect);
            self.pointer.observe(
                &self.text_node,
                &shifted,
                Some(Rect::new(0.0, 0.0, rect.width, rect.height)),
            );
            if let Some(local) = left_press(&shifted) {
                let at = (local.0 + self.scroll.0, local.1 + self.scroll.1);
                let at = match self.composing() {
                    Some(composing) => composing.in_text(composing.layout.byte_at(at)),
                    None => self.layout.byte_at(at),
                };
                self.cursor = clamp_to_boundary(&self.buffer, at);
                self.anchor = None;
                self.sync_selection();
                cx.handled = true;
            }
        }
        if let Event::Key(key) = ev {
            let caret = (self.cursor, self.anchor);
            let changed = match ClipKey::of(key) {
                Some(clip) => self.clip(clip, cx),
                None => self.apply_key(key, cx.clock.now()),
            };
            self.sync_selection();
            // As much its own as a letter is.
            cx.handled |= (self.cursor, self.anchor) != caret;
            if changed {
                cx.handled = true;
                self.ime_resync(cx);
                let text = self.buffer.clone();
                if let Some(msg) = cx.handlers.fire_text(EventKind::Change, &text) {
                    return vec![msg];
                }
            }
        }
        // An IME session follows the focus; composition applies to the
        // buffer above. Only a real buffer change fires `Change` (and
        // re-syncs the new surrounding text back to the IME).
        match ev {
            Event::FocusIn { .. } | Event::TextInputEnter => {
                self.focused = true;
                let tree = cx.tree;
                let node = cx.node;
                cx.cmds.extend(self.ime_enable_cmds(tree, node));
            }
            Event::FocusOut => {
                self.focused = false;
                self.preedit = None;
                cx.cmds.push(Cmd::ImeDisable);
            }
            Event::TextInputLeave => self.preedit = None,
            Event::ImePreedit {
                text,
                cursor_begin,
                cursor_end,
            } => {
                self.preedit = (!text.is_empty()).then(|| Preedit {
                    text: text.clone(),
                    cursor_begin: *cursor_begin,
                    cursor_end: *cursor_end,
                });
            }
            Event::ImeCommit(text) => {
                if self.apply_ime_commit(text, cx.clock.now()) {
                    cx.handled = true;
                    self.ime_resync(cx);
                    let buffer = self.buffer.clone();
                    if let Some(msg) = cx.handlers.fire_text(EventKind::Change, &buffer) {
                        return vec![msg];
                    }
                }
            }
            Event::ImeDelete { before, after }
                if self.apply_ime_delete(*before, *after, cx.clock.now()) =>
            {
                cx.handled = true;
                self.ime_resync(cx);
                let buffer = self.buffer.clone();
                if let Some(msg) = cx.handlers.fire_text(EventKind::Change, &buffer) {
                    return vec![msg];
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn measure(
        &mut self,
        available: (Option<f32>, Option<f32>),
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        let room = available.0.filter(|w| w.is_finite() && *w > 0.0);
        self.reshape(cx, room);
        self.compose(cx.fonts);
        let (w, h) = self.layout.size();
        // It gets higher with what is composed, as it is with each letter that is typed, and no wider.
        let h = self.composing().map_or(h, |it| it.layout.size().1);
        let least = room.map_or(LEAST_WIDTH, |room| room.min(LEAST_WIDTH));
        Some((w.max(least), h))
    }

    fn measure_styled(
        &mut self,
        available: (Option<f32>, Option<f32>),
        style: &ComputedStyle,
        cx: &mut BuildCx<'_>,
    ) -> Option<(f32, f32)> {
        self.layouts.restyle(style);
        Controller::<Msg>::measure(self, available, cx)
    }

    fn ink(&self, _content: crate::layout::Rect) -> crate::layout::Rect {
        crate::view::controller::ANYWHERE
    }

    fn paint(
        &mut self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        alloc: &crate::layout::Allocation,
        style: &ComputedStyle,
        cx: &mut crate::view::controller::PaintCx<'_>,
    ) -> bool {
        let content = alloc.content_box;
        self.compose(cx.fonts);
        self.scroll.0 = self
            .composing()
            .map_or(0.0, |it| it.scroll_for(0.0, content.width));
        let origin = (content.x - self.scroll.0, content.y - self.scroll.1);
        if let Some(composing) = self.composing() {
            // With the caret at its end. It does not go on over what is beside the view.
            let height = content.height.max(composing.layout.size().1);
            let shown = Rect::new(content.x, content.y, content.width + 1.0, height);
            canvas.save();
            crate::scale::clip_rect(canvas, &shown, true);
            composing.draw(canvas, origin, style, cx);
        } else {
            for rect in self.layout.selection_rects(self.selection_range()) {
                let (x, y) = (origin.0 + rect.x, origin.1 + rect.y);
                let placed = Rect::new(x, y, rect.width, rect.height);
                crate::scale::draw_rect(
                    canvas,
                    &placed,
                    &crate::widgets::edit::selection_paint(style, cx),
                );
            }
            self.layout.draw(canvas, origin, style.color());
        }
        let caret = match self.composing() {
            Some(composing) => composing.caret(),
            None => Some(self.layout.caret_rect(self.cursor)),
        };
        if let Some(caret) = caret.filter(|_| self.focused) {
            let placed = Rect::new(origin.0 + caret.x, origin.1 + caret.y, 1.0, caret.height);
            crate::scale::draw_rect(canvas, &placed, &crate::paint::fill_paint(style.color()));
        }
        if self.composing().is_some() {
            canvas.restore();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::TextViewC;
    use crate::css::node::Node;
    use crate::view::{Controller, Kind, Prop, PropName, Props};
    use crate::widgets::{Headless, build_widget};
    use crate::window::layer::BTN_LEFT;

    fn with_text() -> Props {
        let mut p = Props::default();
        p.set(PropName::Text, Prop::Str("hello world".into()));
        p
    }

    /// What is composed goes to where the selection begins, which is where an input method shows what
    /// there is to choose from.
    // Mutation check: take where the caret is.
    #[test]
    fn with_a_selection_the_place_is_where_that_begins() {
        let node = Node::new("textview");
        let mut hx = Headless::new();
        let mut c = <TextViewC as Controller<()>>::build(&node, &with_text(), &mut hx.cx());
        c.reshape(&mut hx.cx(), None);
        let tree = hx.laid_out(&node);
        let mut place = |cursor, anchor| {
            (c.cursor, c.anchor) = (cursor, anchor);
            c.place(&tree, &node)
        };
        let (start, end) = (place(2, None), place(8, None));
        assert_ne!(start, end);
        assert_eq!(place(8, Some(2)), start);
        assert_eq!(place(2, Some(8)), start);
    }

    /// Also at a width it was laid out for in the mode before.
    #[test]
    fn a_changed_wrap_mode_lays_the_text_out_again() {
        let node = Node::new("textview");
        let mut hx = Headless::new();
        let mut c = <TextViewC as Controller<()>>::build(&node, &with_text(), &mut hx.cx());
        let mut lines = |c: &mut TextViewC, mode| {
            if let Some(mode) = mode {
                Controller::<()>::set_prop(c, &node, PropName::Wrap, &mode, &mut hx.cx());
            }
            // Narrower than either word.
            let room = (Some(20.0), None);
            Controller::<()>::measure(c, room, &mut hx.cx());
            c.layout.line_count()
        };
        assert_eq!(lines(&mut c, None), 1);
        assert_eq!(lines(&mut c, Some(Prop::Enum(1))), 2);
        assert!(lines(&mut c, Some(Prop::Enum(2))) > 2);
        assert_eq!(lines(&mut c, Some(Prop::None)), 1);
    }

    /// An empty view asks for some width, but for no more than the layout says there is.
    // Mutation checks: ask for none; ask for it in any case.
    #[test]
    fn an_empty_view_takes_what_width_there_is() {
        let node = Node::new("textview");
        let mut hx = Headless::new();
        let props = Props::default();
        let mut c = <TextViewC as Controller<()>>::build(&node, &props, &mut hx.cx());
        let mut width = |room| {
            let size = Controller::<()>::measure(&mut c, (room, None), &mut hx.cx());
            size.expect("a size").0
        };
        assert_eq!(
            [None, Some(200.0), Some(20.0)].map(&mut width),
            [48.0, 48.0, 20.0]
        );
    }

    /// Mutation checks: keep the steps; drop them for the same text as well.
    #[test]
    fn a_text_from_the_model_is_not_undone() {
        let node = Node::new("textview");
        let mut hx = Headless::new();
        let mut c = <TextViewC as Controller<()>>::build(&node, &with_text(), &mut hx.cx());
        let mut set = |c: &mut TextViewC, text: &str| {
            let text = Prop::Str(text.into());
            Controller::<()>::set_prop(c, &node, PropName::Text, &text, &mut hx.cx());
        };
        c.undo
            .record(("hello", 5), ("hello world", 11), Duration::ZERO);
        set(&mut c, "hello world");
        assert!(c.undo.can_undo());
        set(&mut c, "another");
        assert_eq!(c.undo.undo(), None);
    }

    /// Mutation: gate `on_event`'s focus grab and caret move on
    /// `Event::PointerDown { .. }` again (any button, as this module
    /// shipped) and the right-click below takes the focus and moves the
    /// caret -- neither of which a GTK text view does.
    #[test]
    fn only_a_left_click_focuses_the_view_and_moves_the_caret() {
        const BTN_RIGHT: u32 = 0x111;
        let built = build_widget::<()>(Kind::TextView, &with_text());
        let mut c = built.controller;
        let mut hx = Headless::new();
        let mut cx = hx.event_cx::<()>(&built.node);
        c.on_event(
            &crate::view::controller::Event::PointerDown {
                local: (40.0, 4.0),
                button: BTN_RIGHT,
                serial: 1,
            },
            &mut cx,
        );
        assert!(
            cx.focus.focus().is_none(),
            "a right-click must not take the focus"
        );
        c.on_event(
            &crate::view::controller::Event::PointerDown {
                local: (40.0, 4.0),
                button: BTN_LEFT,
                serial: 2,
            },
            &mut cx,
        );
        assert!(
            cx.focus.focus().is_some(),
            "a left-click focuses the view, as GTK does"
        );
    }

    #[test]
    fn focus_in_reports_multiline_and_a_commit_fires_change() {
        // mutation: enable with no multiline hint and the IME offers a
        // single-line layout for a wrapped view; mutation: skip the commit
        // apply and the composed text never lands.
        use std::rc::Rc;

        use crate::view::cmd::Cmd;
        use crate::view::controller::Event;
        use crate::view::{EventKind, Handler, Handlers, Kind, Prop, PropName, Props};
        use crate::widgets::{Headless, build_widget};
        use crate::window::focus::FocusCause;

        let mut props = Props::default();
        props.set(PropName::Text, Prop::Str("hi".into()));
        let (mut hx, built) = (
            Headless::new(),
            build_widget::<String>(Kind::TextView, &props),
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
            vec![(0x200, 0)],
            "a text view enables multiline/normal, saw {:?}",
            cx.cmds
        );

        let mut cx = hx.event_cx_with_handlers(&built.node, |handlers: &mut Handlers<String>| {
            handlers.set(
                EventKind::Change,
                Handler::Text(Rc::new(|text: &str| text.to_owned())),
            );
        });
        let msgs = {
            // `TextViewC` builds with the cursor at 0; move it to the end
            // through the public key path before composing.
            c.on_event(&Event::Key(Headless::key("End")), &mut cx);
            c.on_event(&Event::ImeCommit("\nthere".into()), &mut cx)
        };
        assert_eq!(msgs, vec!["hi\nthere".to_owned()]);
    }
}
