//! The `GtkText` engine every entry-family widget embeds.
//!
//! Contract §5.3: `GtkText`'s own shortcut and action tables are the single
//! source for editing behaviour, not the per-entry class pages. The shared
//! `text` subnode's tree is
//!
//! ```text
//! text[.read-only]
//! ├── placeholder
//! ├── undershoot.left
//! ├── undershoot.right
//! ├── [selection]
//! ├── [block-cursor]
//! ╰── [window.popup]
//! ```
//!
//! Shortcuts implemented here: `Ctrl+A`/`Ctrl+/` select all;
//! `Ctrl+Shift+A`/`Ctrl+\` unselect; `Ctrl+Z` undo; `Ctrl+Y`/`Ctrl+Shift+Z`
//! redo; `Ctrl+C`/`X`/`V` clipboard; `Clear` clears. `Ctrl+Shift+T` (toggle
//! direction) and `misc.insert-emoji` are out of scope (spec §Out of scope).

use std::time::Duration;

use unicode_segmentation::UnicodeSegmentation as _;
use zeroize::Zeroize as _;

use crate::css::computed::ComputedStyle;
use crate::css::node::Node;
use crate::layout::LayoutTree;
use crate::text::{Ellipsize, FontDatabase, TextLayout, TextStyle, WrapMode, step};
use crate::text_input::{
    CaretPlace, ContentHint, ContentPurpose, Preedit, Snapshot, apply_delete_surrounding,
    caret_surface_rect,
};
use crate::view::BuildCx;
use crate::view::cmd::Cmd;
use crate::view::controller::{Event, EventCx};
use crate::widgets::composing::{Composing, Room, Word, scroll_for};
use crate::widgets::layouts::Layouts;
use crate::window::keyboard::{KeyEvent, Mods};

/// Clamp `offset` into `s`, walking *down* to the nearest `char` boundary.
///
/// A caret is a byte offset into the buffer it was placed in. When the model
/// swaps the text underneath it, `offset.min(s.len())` keeps the caret inside
/// the new string but can leave it inside a multi-byte codepoint — and the
/// next `String::replace_range` over a range starting there panics. Untrusted
/// input never panics (part-5 global constraint), so every clamp of a caret,
/// an anchor or a hit-tested offset goes through here.
#[must_use]
pub fn clamp_to_boundary(s: &str, offset: usize) -> usize {
    let mut n = offset.min(s.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    n
}

/// What one key did, so the embedding controller knows what to emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditOutcome {
    /// The key was not ours.
    Ignored,
    /// The cursor or selection moved; the buffer did not change.
    Moved,
    /// The buffer changed; fire `EventKind::Change`.
    Changed,
    /// Enter was pressed; fire `EventKind::Activate`.
    Activated,
}

/// One recorded edit.
#[derive(Clone)]
struct Edit {
    before: String,
    after: String,
    cursor_before: usize,
    cursor_after: usize,
    at: Duration,
}

/// How long a password can be before its buffer has to grow.
const SECRET_ROOM: usize = 128;

/// The most that is pasted into one line, in bytes.
const LONGEST_PASTE: usize = 64 * 1024;

/// What a key does with the clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClipKey {
    Copy,
    Cut,
    Paste,
    /// It is a paste that is held. The first one was that.
    Held,
}

impl ClipKey {
    pub fn of(key: &KeyEvent) -> Option<ClipKey> {
        use xkbcommon::xkb::keysyms;
        let mods = key.effective_mods();
        if !key.pressed || mods.intersects(Mods::ALT | Mods::LOGO) {
            return None;
        }
        let (ctrl, shift) = (mods.contains(Mods::CTRL), mods.contains(Mods::SHIFT));
        let (sym, shifted) = key.shortcut_letter();
        let is = match sym {
            keysyms::KEY_Insert if ctrl != shift => {
                if ctrl {
                    ClipKey::Copy
                } else {
                    ClipKey::Paste
                }
            }
            keysyms::KEY_c if ctrl && !shifted => ClipKey::Copy,
            keysyms::KEY_x if ctrl && !shifted => ClipKey::Cut,
            keysyms::KEY_v if ctrl && !shifted => ClipKey::Paste,
            _ => return None,
        };
        Some(if is == ClipKey::Paste && key.repeat {
            ClipKey::Held
        } else {
            is
        })
    }
}

/// `GtkText`'s undo stack.
pub struct UndoStack {
    steps: Vec<Edit>,
    /// Index of the next step `redo` would replay; `steps.len()` at the top.
    cursor: usize,
    enabled: bool,
}

impl UndoStack {
    /// Consecutive single-character insertions within this window merge.
    const COALESCE: Duration = Duration::from_millis(1_000);
    /// The deepest the stack ever grows; older steps are dropped.
    pub const MAX_STEPS: usize = 512;
    /// The most bytes in it, but for the last step: each has all of the text, twice.
    const MAX_BYTES: usize = 16 * 1024 * 1024;

    /// A stack honouring `GtkEditable:enable-undo`.
    #[must_use]
    pub fn new(enabled: bool) -> Self {
        UndoStack {
            steps: Vec::new(),
            cursor: 0,
            enabled,
        }
    }

    /// Turn it on or off. What it held is dropped, as GTK does: the text goes
    /// on changing while it is off, and those steps would bring back an old one.
    pub fn set_enabled(&mut self, on: bool) {
        if self.enabled != on {
            *self = UndoStack::new(on);
        }
    }

    /// Drop all steps.
    pub(crate) fn clear(&mut self) {
        *self = UndoStack::new(self.enabled);
    }

    /// Drop all steps, and leave nothing of them in memory.
    fn wipe(&mut self) {
        for step in &mut self.steps {
            step.before.zeroize();
            step.after.zeroize();
        }
        self.clear();
    }

    /// Record the transition from `before` to `after`, each a text and where the caret is in it.
    pub fn record(&mut self, before: (&str, usize), after: (&str, usize), now: Duration) {
        let ((before, cursor_before), (after, cursor)) = (before, after);
        if !self.enabled || before == after {
            return;
        }
        self.steps.truncate(self.cursor);
        let single_char_insert = after.len() > before.len()
            && after.starts_with(before)
            && after[before.len()..].chars().count() == 1;
        if let Some(last) = self.steps.last_mut().filter(|_| single_char_insert) {
            let recent = now.saturating_sub(last.at) < Self::COALESCE;
            let continues = last.after == before;
            if recent && continues {
                last.after = after.to_owned();
                last.cursor_after = cursor;
                last.at = now;
                return;
            }
        }
        self.steps.push(Edit {
            before: before.to_owned(),
            after: after.to_owned(),
            cursor_before,
            cursor_after: cursor,
            at: now,
        });
        if self.steps.len() > Self::MAX_STEPS {
            let excess = self.steps.len() - Self::MAX_STEPS;
            self.steps.drain(..excess);
        }
        let mut bytes = 0;
        let fits = self.steps.iter().rev().take_while(|step| {
            bytes += step.before.len() + step.after.len();
            bytes <= Self::MAX_BYTES
        });
        let kept = fits.count().max(1);
        self.steps.drain(..self.steps.len() - kept);
        self.cursor = self.steps.len();
    }

    /// Step back.
    pub fn undo(&mut self) -> Option<(String, usize)> {
        if !self.enabled || self.cursor == 0 {
            return None;
        }
        self.cursor -= 1;
        let step = self.steps.get(self.cursor)?;
        Some((step.before.clone(), step.cursor_before))
    }

    /// Step forward.
    pub fn redo(&mut self) -> Option<(String, usize)> {
        if !self.enabled || self.cursor >= self.steps.len() {
            return None;
        }
        let step = self.steps.get(self.cursor)?.clone();
        self.cursor += 1;
        Some((step.after, step.cursor_after))
    }

    /// Whether `undo` would do anything.
    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.enabled && self.cursor > 0
    }

    /// Whether `redo` would do anything.
    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.enabled && self.cursor < self.steps.len()
    }
}

/// Who is to read the text of a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Privacy {
    /// Whoever sees the field.
    Shown,
    /// Nobody, until it is shown: see [`TextEditState::set_visibility`].
    Hidden,
    /// It is a password, and hidden. It can be shown, and stays as secret then. There is no undo,
    /// which would keep each text there was, and what the buffer leaves behind in memory is wiped.
    Password,
}

/// The editing state all five entry kinds embed.
pub struct TextEditState {
    /// The plain-text buffer, as the model sees it.
    pub buffer: String,
    /// The shaped single line over [`TextEditState::display`].
    pub layout: TextLayout,
    /// The font it is shaped in, and whether it still has to be.
    pub layouts: Layouts,
    /// What no font has of a text that is secret. Who else is asked for a font does not hear of it.
    lacking: crate::text::Lacking,
    /// Cursor byte offset into `buffer`.
    pub cursor: usize,
    /// Selection anchor; `None` means no selection.
    pub anchor: Option<usize>,
    /// Horizontal scroll of the text inside the entry, in px.
    pub scroll_offset: f32,
    /// The same if nothing were composed. What is being composed makes the line go on with each
    /// letter, and the input method is not to hear of that: what it writes before it has is lost.
    resting_scroll: f32,
    /// How wide the part of the line is that was painted last.
    shown_width: f32,
    /// How wide the caret was then, if it was a block.
    block: Option<f32>,
    /// The same when nothing was composed last.
    resting_block: f32,
    /// How far into the content box the text begins: an entry's icon is there.
    pub inset: f32,
    /// The undo stack.
    pub undo: UndoStack,
    /// `GtkText:overwrite-mode`.
    pub overwrite: bool,
    /// `GtkText:visibility`; `false` renders the invisible character. See
    /// [`TextEditState::set_visibility`].
    pub visibility: bool,
    /// `GtkText:max-length`; `None` is unlimited.
    pub max_length: Option<usize>,
    /// The same in bytes, for what has only so much room for a text.
    pub max_bytes: Option<usize>,
    /// The `text` subnode.
    pub text_node: Node,
    /// The `placeholder` subnode.
    pub placeholder_node: Node,
    /// `placeholder-text`: painted while there is nothing else to show.
    pub placeholder: String,
    /// The in-flight IME preedit: display-only text that never touches
    /// [`TextEditState::buffer`] until a `commit_string` arrives. It is painted as if it stood at
    /// the caret.
    pub preedit: Option<Preedit>,
    /// The line with that in it, as it was painted last.
    composing: Option<Composing>,
    /// The `selection` subnode, present only while a selection exists.
    pub selection_node: Option<Node>,
    /// Whether what is typed goes here.
    has_focus: bool,
    /// See [`Privacy::Password`].
    is_secret: bool,
    /// What [`TextEditState::visibility`] was as the input method was last told of the field, while
    /// it is one for it.
    told: Option<bool>,
}

impl TextEditState {
    /// GTK's own invisible character.
    const INVISIBLE: char = '\u{2022}';

    /// Build the shared `text` subtree under `parent`. Nothing of a `text` that nobody is to read is
    /// laid out or kept, not even at first.
    pub fn build(parent: &Node, text: &str, privacy: Privacy, cx: &mut BuildCx<'_>) -> Self {
        let text_node = Node::new("text");
        parent.append_child(&text_node);
        let placeholder_node = Node::new("placeholder");
        text_node.append_child(&placeholder_node);
        text_node.append_child(&Node::with_classes("undershoot", &["left"]));
        text_node.append_child(&Node::with_classes("undershoot", &["right"]));
        let layouts = Layouts::new(cx.env);
        let mut this = TextEditState {
            buffer: text.to_owned(),
            layout: TextLayout::build(
                "",
                layouts.style(),
                cx.fonts,
                None,
                WrapMode::None,
                Ellipsize::None,
            ),
            layouts,
            lacking: crate::text::Lacking::default(),
            cursor: text.len(),
            anchor: None,
            scroll_offset: 0.0,
            resting_scroll: 0.0,
            shown_width: f32::INFINITY,
            block: None,
            resting_block: 0.0,
            inset: 0.0,
            undo: UndoStack::new(privacy != Privacy::Password),
            overwrite: false,
            visibility: privacy == Privacy::Shown,
            max_length: None,
            max_bytes: None,
            text_node,
            placeholder_node,
            placeholder: String::new(),
            preedit: None,
            composing: None,
            selection_node: None,
            has_focus: false,
            is_secret: privacy == Privacy::Password,
            told: None,
        };
        this.make_room(SECRET_ROOM);
        this.reshape(cx);
        this
    }

    /// Show the text or hide it. What is typed while it is hidden is as secret as a password, and
    /// no step of the undo stack brings a text over from the one to the other.
    pub fn set_visibility(&mut self, on: bool) {
        if self.visibility != on {
            self.visibility = on;
            self.undo.wipe();
            if let Some(composing) = self.composing.as_mut().filter(|_| !on) {
                composing.is_secret = true;
            }
        }
    }

    fn wipe(&self, mut text: String) {
        if !self.may_be_told() {
            text.zeroize();
        }
    }

    fn replace_buffer(&mut self, text: String) {
        let last = std::mem::replace(&mut self.buffer, text);
        self.wipe(last);
    }

    /// Before the buffer grows: it would leave a copy behind where it was.
    fn make_room(&mut self, more: usize) {
        let needs = self.buffer.len() + more;
        if !self.may_be_told() && self.buffer.capacity() < needs {
            let mut larger = String::with_capacity(needs.max(SECRET_ROOM) * 2);
            larger.push_str(&self.buffer);
            self.replace_buffer(larger);
        }
    }

    /// What there is before a change, with where the caret is, or what is selected begins.
    fn before(&self) -> (String, usize) {
        (self.buffer.clone(), self.selection().start)
    }

    /// The buffer has changed from `before`: a step for the undo stack.
    fn record(&mut self, (before, caret): (String, usize), now: Duration) {
        if self.may_be_told() {
            let after = (self.buffer.as_str(), self.cursor);
            self.undo.record((&before, caret), after, now);
        }
        self.wipe(before);
    }

    /// Replace the buffer from a prop, without recording an undo step — the
    /// model, not the user, made this change. A model write supersedes any
    /// in-flight composition, so a pending preedit is dropped with it. A caret
    /// at the end stays at the end, to go on typing after the new text. There is
    /// nothing to undo then, as in GTK: it would bring back what this replaced,
    /// which may have been the text of something else.
    pub fn set_text(&mut self, text: &str, cx: &mut BuildCx<'_>) {
        if self.buffer == text {
            return;
        }
        let at_end = self.cursor >= self.buffer.len();
        self.replace_buffer(text.to_owned());
        self.cursor = if at_end {
            self.buffer.len()
        } else {
            clamp_to_boundary(&self.buffer, self.cursor)
        };
        self.anchor = None;
        self.preedit = None;
        self.undo.clear();
        self.reshape(cx);
        self.sync_selection_node();
    }

    /// Shape the currently displayed string, unless the layout is of it.
    pub fn reshape(&mut self, cx: &mut BuildCx<'_>) {
        self.reshape_in(cx.fonts);
    }

    fn reshape_in(&mut self, fonts: &mut FontDatabase) {
        let display = self.display();
        let is_secret = !self.may_be_told();
        if is_secret && self.layout.text() != display {
            self.layout.wipe();
            self.layouts.forget();
            self.lacking.keep_those_in(&display);
        }
        let last = self.layouts.fit(&mut self.layout, &display, None, |style| {
            let lay_out = |fonts: &mut FontDatabase| {
                let (wrap, ellipsize) = (WrapMode::None, Ellipsize::None);
                TextLayout::build(&display, style, fonts, None, wrap, ellipsize)
            };
            if is_secret {
                fonts.apart(&mut self.lacking, lay_out)
            } else {
                lay_out(fonts)
            }
        });
        // It may be of the same text, in another font.
        if let Some(mut last) = last.filter(|_| is_secret) {
            last.wipe();
        }
        self.wipe(display);
        self.placeholder_node.set_state(
            crate::css::node::PseudoStates::DISABLED,
            !self.buffer.is_empty(),
        );
    }

    /// What is actually drawn: the buffer, or one bullet per character when
    /// `visibility` is off.
    #[must_use]
    pub fn display(&self) -> String {
        if self.visibility {
            self.buffer.clone()
        } else {
            Self::INVISIBLE
                .to_string()
                .repeat(self.buffer.chars().count())
        }
    }

    /// Where the line is in `content`: in the middle, if that is taller.
    #[must_use]
    pub fn line_rect(&self, content: crate::layout::Rect) -> crate::layout::Rect {
        // Whole pixels, or the text is blurred.
        let above = ((content.height - self.layout.size().1) / 2.0).floor();
        let above = above.max(0.0);
        crate::layout::Rect::new(
            content.x,
            content.y + above,
            content.width,
            content.height - above,
        )
    }

    /// The buffer byte offset that a point of what is shown of the line names.
    ///
    /// [`TextLayout::byte_at`] answers in offsets into
    /// [`TextEditState::display`], which is the buffer itself only while
    /// `visibility` is on; with it off the layout is one three-byte bullet per
    /// *character*, so a display offset has to come back through the character
    /// index to be a valid `buffer` offset (and `cursor` is documented as a
    /// `buffer` offset).
    #[must_use]
    pub fn buffer_offset_at(&self, local: (f32, f32)) -> usize {
        let at = (local.0 + self.scroll_offset, local.1);
        let display_offset = match self.composing() {
            Some(composing) => composing.in_text(composing.layout.byte_at(at)),
            None => self.layout.byte_at(at),
        };
        self.of_display(display_offset)
    }

    /// Where in the buffer that is what is at `offset` of [`Self::display`].
    fn of_display(&self, offset: usize) -> usize {
        if self.visibility {
            return clamp_to_boundary(&self.buffer, offset);
        }
        let mut chars = self.buffer.char_indices();
        let at = chars.nth(offset / Self::INVISIBLE.len_utf8());
        at.map_or(self.buffer.len(), |(byte, _)| byte)
    }

    /// Where in [`Self::display`], and so in the layout, that is what is at `offset` of the
    /// buffer.
    fn in_display(&self, offset: usize) -> usize {
        self.as_displayed(&self.buffer, offset)
    }

    /// The same for any `text` that is shown as that of the buffer is.
    fn as_displayed(&self, text: &str, offset: usize) -> usize {
        if self.visibility {
            return offset;
        }
        let before = &text[..clamp_to_boundary(text, offset)];
        before.chars().count() * Self::INVISIBLE.len_utf8()
    }

    /// Where the caret is on the line.
    fn caret(&self) -> crate::layout::Rect {
        self.layout.caret_rect(self.in_display(self.cursor))
    }

    /// Where the caret comes to by a `step`. The layout can be that of what was there before the
    /// last key.
    fn stepped(&self, step: fn(&str, usize) -> usize) -> usize {
        let display = self.display();
        let to = step(&display, self.in_display(self.cursor));
        self.wipe(display);
        self.of_display(to)
    }

    /// Whether what is typed takes the place of what is after the caret.
    fn overwrites(&self) -> bool {
        self.overwrite && self.selection().is_empty()
    }

    /// [`Self::insert`] what is typed, in the place of what is after the caret if it is to
    /// overwrite that.
    fn type_in(&mut self, text: &str, now: Duration) -> bool {
        let overwrites = self.overwrites();
        if overwrites {
            self.anchor = Some(self.stepped(step::next_grapheme));
        }
        let is_new = self.insert(text, now);
        if overwrites {
            self.anchor = None;
        }
        is_new
    }

    /// How wide the caret is where that is a block: as what it is on, or as usual after the last
    /// of the text.
    fn block_width(
        &self,
        style: &ComputedStyle,
        cx: &mut crate::paint::PaintCx<'_>,
    ) -> Option<f32> {
        if !self.has_focus || self.preedit.is_some() || !self.overwrites() {
            return None;
        }
        let next = self.stepped(step::next_grapheme);
        let next = self.layout.caret_rect(self.in_display(next));
        let width = next.x - self.caret().x;
        if width >= 1.0 {
            return Some(width);
        }
        let usual = if self.visibility {
            "0".to_string()
        } else {
            Self::INVISIBLE.to_string()
        };
        let style = TextStyle::from_computed(style);
        let (wrap, ellipsize) = (WrapMode::None, Ellipsize::None);
        let usual = TextLayout::build(&usual, &style, cx.fonts, None, wrap, ellipsize);
        Some(usual.size().0.max(1.0))
    }

    /// The ordered, clamped selection range.
    #[must_use]
    pub fn selection(&self) -> std::ops::Range<usize> {
        let anchor = clamp_to_boundary(&self.buffer, self.anchor.unwrap_or(self.cursor));
        let cursor = clamp_to_boundary(&self.buffer, self.cursor);
        anchor.min(cursor)..anchor.max(cursor)
    }

    /// Have all of the text selected, and the caret behind it.
    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.cursor = self.buffer.len();
        self.sync_selection_node();
    }

    fn sync_selection_node(&mut self) {
        let has = !self.selection().is_empty();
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

    /// [`Self::max_bytes`] as a property has it: none if that is not positive.
    pub(crate) fn set_max_bytes(&mut self, most: i64) {
        self.max_bytes = usize::try_from(most).ok().filter(|most| *most > 0);
    }

    /// Insert `text` at the cursor, replacing any selection and honouring
    /// `max_length` (counted in characters, as GTK does) and `max_bytes`, which cuts no character
    /// as it is seen.
    fn insert(&mut self, wanted: &str, now: Duration) -> bool {
        let text = wanted;
        let (before, caret) = self.before();
        let range = self.selection();
        let remaining = self.max_length.map(|max| {
            let kept = before.chars().count() - before[range.clone()].chars().count();
            max.saturating_sub(kept)
        });
        let text = match remaining {
            Some(room) => {
                let end = text
                    .char_indices()
                    .nth(room)
                    .map_or(text.len(), |(offset, _)| offset);
                &text[..end]
            }
            None => text,
        };
        let text = match self.max_bytes {
            Some(max) => {
                let room = max.saturating_sub(before.len() - range.len());
                let ends = text.grapheme_indices(true).map(|(at, it)| at + it.len());
                &text[..ends.take_while(|end| *end <= room).last().unwrap_or(0)]
            }
            None => text,
        };
        // What there is no room for takes the place of nothing.
        if text.is_empty() && (range.is_empty() || !wanted.is_empty()) {
            self.wipe(before);
            return false;
        }
        self.make_room(text.len());
        self.buffer.replace_range(range.clone(), text);
        self.cursor = range.start + text.len();
        self.anchor = None;
        self.record((before, caret), now);
        true
    }

    /// Stage an IME `preedit_string`: display-only, never touches the buffer.
    /// `None` clears a pending preedit (the protocol's null preedit string).
    pub fn apply_ime_preedit(&mut self, preedit: Option<Preedit>) {
        self.preedit = preedit.filter(|it| !it.text.is_empty());
    }

    /// The `ImeEnable` + `ImeSync` pair a controller pushes on `FocusIn`:
    /// enable first (the relay treats enable as fresh state), then the
    /// buffer's current surrounding text, content type and cursor rectangle.
    pub fn ime_enable_cmds<Msg>(
        &self,
        hint: ContentHint,
        purpose: ContentPurpose,
        tree: &LayoutTree,
        node: &Node,
    ) -> [Cmd<Msg>; 2] {
        let (hint, purpose) = self.content(hint, purpose);
        [
            Cmd::ImeEnable {
                hint: hint.wire(),
                purpose: purpose.wire(),
            },
            self.ime_sync_cmd(hint, purpose, tree, node),
        ]
    }

    /// What the input method is told that the field is for. It is not to learn or show what is
    /// hidden.
    fn content(&self, hint: ContentHint, purpose: ContentPurpose) -> (ContentHint, ContentPurpose) {
        if self.may_be_told() {
            return (hint, purpose);
        }
        let hint = hint.with(ContentHint::SENSITIVE_DATA);
        let hint = if self.visibility {
            hint
        } else {
            hint.with(ContentHint::HIDDEN_TEXT)
        };
        (hint, ContentPurpose::Password)
    }

    /// The `ImeSync` a controller pushes whenever the buffer or the caret
    /// moves while focused. Of a text that is hidden, or a secret, there is nothing in it, and the
    /// caret is where the text begins: how it moves tells of the length, or of the letters.
    pub fn ime_sync_cmd<Msg>(
        &self,
        hint: ContentHint,
        purpose: ContentPurpose,
        tree: &LayoutTree,
        node: &Node,
    ) -> Cmd<Msg> {
        Cmd::ImeSync(self.snapshot(hint, purpose, tree, node))
    }

    fn snapshot(
        &self,
        hint: ContentHint,
        purpose: ContentPurpose,
        tree: &LayoutTree,
        node: &Node,
    ) -> Snapshot {
        let (hint, purpose) = self.content(hint, purpose);
        let at = self.place(tree, node);
        if self.may_be_told() {
            Snapshot::new(&self.buffer, self.cursor, self.anchor, hint, purpose, at)
        } else {
            Snapshot::without_text(hint, purpose, at)
        }
    }

    /// Where the caret is on the surface, or with a selection where that begins, as what is written
    /// goes there. It stays while something is composed. Of a text that nobody is to know the length
    /// of, where it begins.
    fn place(&self, tree: &LayoutTree, node: &Node) -> CaretPlace {
        let (caret, scroll) = if self.may_be_told() {
            let scroll = self.resting_scroll_for(self.shown_width);
            let mut start = self
                .layout
                .caret_rect(self.in_display(self.selection().start));
            start.x = start.x.max(scroll);
            (start, scroll)
        } else {
            (self.layout.caret_rect(0), 0.0)
        };
        let above = tree.allocation(node).map_or(0.0, |at| {
            self.line_rect(at.content_box).y - at.content_box.y
        });
        caret_surface_rect(tree, node, &caret, (scroll - self.inset, -above))
    }

    /// See [`Controller::input_shown`](crate::view::Controller::input_shown). That the text is
    /// hidden or shown now is for [`Self::ime_catch_up`] to say.
    #[must_use]
    pub fn input_shown(
        &self,
        hint: ContentHint,
        purpose: ContentPurpose,
        tree: &LayoutTree,
        node: &Node,
    ) -> Option<Snapshot> {
        tree.allocation(node).filter(|_| !self.is_ime_behind())?;
        Some(self.snapshot(hint, purpose, tree, node))
    }

    /// Push the `ImeSync` for a buffer or caret move while focused. For a text that was shown and is
    /// hidden now that begins another session, and what was composed in the last one is gone. That
    /// of a password goes on.
    pub fn ime_resync<Msg>(
        &mut self,
        cx: &mut EventCx<'_, Msg>,
        hint: ContentHint,
        purpose: ContentPurpose,
    ) {
        if self.told == Some(true) && !self.visibility && !self.is_secret {
            self.apply_ime_preedit(None);
        }
        // The input method is told before the next layout, and of the caret in the text as it is now.
        self.reshape_in(cx.fonts);
        let tree = cx.tree;
        let node = cx.node;
        cx.cmds.push(self.ime_sync_cmd(hint, purpose, tree, node));
        self.told = self.told.map(|_| self.visibility);
    }

    /// Whether the input method has still to be told that the text is hidden or shown now. A view
    /// does that, which has no way to say so itself: the next tick does it, by
    /// [`Self::ime_catch_up`].
    #[must_use]
    pub fn is_ime_behind(&self) -> bool {
        self.told.is_some_and(|told| told != self.visibility)
    }

    /// See [`Self::is_ime_behind`].
    pub fn ime_catch_up<Msg>(
        &mut self,
        cx: &mut EventCx<'_, Msg>,
        hint: ContentHint,
        purpose: ContentPurpose,
    ) {
        if self.is_ime_behind() {
            self.ime_resync(cx, hint, purpose);
        }
    }

    /// The caret is only there with the focus. [`Self::ime_event`] does this too.
    pub fn note_focus(&mut self, ev: &Event) {
        match ev {
            Event::FocusIn { .. } => self.has_focus = true,
            Event::FocusOut => self.has_focus = false,
            _ => {}
        }
    }

    /// Handle `FocusIn`/`FocusOut` and the IME event family for the embedding
    /// controller. Returns `Some(messages)` when handled — pushing any
    /// `Cmd::Ime*` into `cx.cmds` — or `None` when `ev` is none of those and
    /// the controller should keep going (pointer, key, …).
    ///
    /// An IME session follows the focus: `FocusIn` enables (with the
    /// buffer's current state), as does `TextInputEnter`, when the surface gets
    /// the keyboard back; `FocusOut` disables, and like `TextInputLeave` drops
    /// what was being composed. Composition applies to
    /// the engine; only a real buffer change fires `Change` (and re-syncs
    /// the new surrounding text back to the IME, which is what lets the
    /// relay re-forward it).
    pub fn ime_event<Msg: Clone + 'static>(
        &mut self,
        ev: &Event,
        cx: &mut EventCx<'_, Msg>,
        hint: ContentHint,
        purpose: ContentPurpose,
    ) -> Option<Vec<Msg>> {
        self.note_focus(ev);
        match ev {
            Event::FocusIn { .. } | Event::TextInputEnter => {
                let tree = cx.tree;
                let node = cx.node;
                cx.cmds
                    .extend(self.ime_enable_cmds(hint, purpose, tree, node));
                self.told = Some(self.visibility);
                Some(Vec::new())
            }
            Event::FocusOut => {
                self.told = None;
                self.apply_ime_preedit(None);
                cx.cmds.push(Cmd::ImeDisable);
                Some(Vec::new())
            }
            Event::TextInputLeave => {
                self.told = None;
                self.apply_ime_preedit(None);
                Some(Vec::new())
            }
            Event::ImePreedit {
                text,
                cursor_begin,
                cursor_end,
            } => {
                self.apply_ime_preedit(Some(Preedit {
                    text: text.clone(),
                    cursor_begin: *cursor_begin,
                    cursor_end: *cursor_end,
                }));
                Some(Vec::new())
            }
            Event::ImeCommit(text) => {
                let now = cx.clock.now();
                if self.apply_ime_commit(text, now) {
                    cx.handled = true;
                    self.ime_resync(cx, hint, purpose);
                    Some(
                        cx.handlers
                            .fire_text(crate::view::EventKind::Change, &self.buffer)
                            .map_or_else(Vec::new, |m| vec![m]),
                    )
                } else {
                    Some(Vec::new())
                }
            }
            Event::ImeDelete { before, after } => {
                let now = cx.clock.now();
                if self.apply_ime_delete(*before, *after, now) {
                    cx.handled = true;
                    self.ime_resync(cx, hint, purpose);
                    Some(
                        cx.handlers
                            .fire_text(crate::view::EventKind::Change, &self.buffer)
                            .map_or_else(Vec::new, |m| vec![m]),
                    )
                } else {
                    Some(Vec::new())
                }
            }
            _ => None,
        }
    }

    /// What the pending preedit paints as, or `None` when no composition is
    /// staged. Masked (one bullet per character) while `visibility` is off,
    /// so a password entry never paints raw composing text.
    #[must_use]
    pub fn preedit_display(&self) -> Option<String> {
        self.preedit.as_ref().map(|preedit| {
            if self.visibility {
                preedit.text.to_string()
            } else {
                Self::INVISIBLE
                    .to_string()
                    .repeat(preedit.text.chars().count())
            }
        })
    }

    /// The line with what is being composed in it, as it was painted last.
    pub(crate) fn composing(&self) -> Option<&Composing> {
        self.composing.as_ref().filter(|_| self.preedit.is_some())
    }

    /// Lay out the line with what is being composed in it, unless it is.
    pub(crate) fn compose(&mut self, fonts: &mut FontDatabase) {
        let last = self.composing.take();
        let (Some(preedit), Some(word)) = (&self.preedit, self.preedit_display()) else {
            return;
        };
        let selected = self.selection();
        let selected = self.in_display(selected.start)..self.in_display(selected.end);
        let display = self.display();
        // At once as long as it gets: it would leave a copy of a password behind.
        let mut text = String::with_capacity(display.len() + word.len());
        text.push_str(&display[..selected.start]);
        text.push_str(&word);
        text.push_str(&display[selected.end..]);
        let is_secret = !self.may_be_told();
        let style = self.layouts.style();
        let (wrap, ellipsize) = (WrapMode::None, Ellipsize::None);
        let room = Room {
            style: style.clone(),
            width: None,
            wrap,
        };
        let word_at = Word::new(preedit, &selected, |at| {
            self.as_displayed(&preedit.text, at)
        });
        let lacking = &mut self.lacking;
        let composing = Composing::new(last, &text, word_at, (room, is_secret), || {
            let lay_out = |fonts: &mut FontDatabase| {
                TextLayout::build(&text, style, fonts, None, wrap, ellipsize)
            };
            if is_secret {
                fonts.apart(lacking, lay_out)
            } else {
                lay_out(fonts)
            }
        });
        self.composing = Some(composing);
        for text in [display, word, text] {
            self.wipe(text);
        }
    }

    /// How far down the line begins with what is being composed in it, for the letters to stand
    /// where they do without: what is composed may be higher.
    fn composing_down(&self, composing: &Composing) -> f32 {
        self.layout.baseline(0) - composing.layout.baseline(0)
    }

    /// How far the line is moved to the left for the caret to be in the `width` that is shown, if
    /// nothing is composed. Without the focus the line shows its start.
    fn resting_scroll_for(&self, width: f32) -> f32 {
        if !self.has_focus {
            return 0.0;
        }
        let at = (self.caret().x, self.resting_block, 0.0);
        scroll_for(self.resting_scroll, self.layout.size().0, at, width)
    }

    /// Paint the line into `content`: the selection behind the text, then the caret. What is being
    /// composed stands in the text, in the place of what is selected. A text that is longer than
    /// that is moved to where the caret is, and does not go on over what is beside the field.
    pub fn paint(
        &mut self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        content: crate::layout::Rect,
        style: &ComputedStyle,
        cx: &mut crate::paint::PaintCx<'_>,
    ) {
        self.compose(cx.fonts);
        self.block = self.block_width(style, cx);
        let caret_width = self.block.unwrap_or(0.0);
        if self.composing.is_none() {
            self.resting_block = caret_width;
        }
        self.resting_scroll = self.resting_scroll_for(content.width);
        self.shown_width = content.width;
        self.scroll_offset = match self.composing() {
            Some(composing) if self.has_focus => {
                composing.scroll_for(self.resting_scroll, content.width)
            }
            _ => self.resting_scroll,
        };
        let end = self.layout.size().0.max(self.caret().x + caret_width);
        let is_whole = end <= content.width && self.composing.is_none();
        if !is_whole {
            // With the caret at its end.
            let mut shown = crate::layout::Rect {
                width: content.width + 1.0,
                ..content
            };
            if let Some(composing) = self.composing() {
                let above = -self.composing_down(composing);
                let below = composing.layout.size().1 - self.layout.size().1 - above;
                shown = shown.outset([above.max(0.0), 0.0, below.max(0.0), 0.0]);
            }
            canvas.save();
            crate::scale::clip_rect(canvas, &shown, true);
        }
        if self.composing.is_none() {
            let origin = (content.x - self.scroll_offset, content.y);
            let selected = self.selection();
            let selected = self.in_display(selected.start)..self.in_display(selected.end);
            for rect in self.layout.selection_rects(selected) {
                let (x, y) = (origin.0 + rect.x, origin.1 + rect.y);
                let placed = crate::layout::Rect::new(x, y, rect.width, rect.height);
                crate::scale::draw_rect(canvas, &placed, &selection_paint(style, cx));
            }
        }
        self.paint_line(canvas, &content, style, cx);
        self.paint_placeholder(canvas, &content, style, cx);
        self.paint_caret_now(canvas, &content, style);
        if !is_whole {
            canvas.restore();
        }
    }

    /// Paint the text into `content`, with what is being composed in it, and nothing else.
    pub fn paint_text(
        &mut self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        content: &crate::layout::Rect,
        style: &ComputedStyle,
        cx: &mut crate::paint::PaintCx<'_>,
    ) {
        self.compose(cx.fonts);
        self.paint_line(canvas, content, style, cx);
    }

    fn paint_line(
        &self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        content: &crate::layout::Rect,
        style: &ComputedStyle,
        cx: &crate::paint::PaintCx<'_>,
    ) {
        let (x, y) = (content.x - self.scroll_offset, content.y);
        match self.composing() {
            Some(composing) => {
                let down = self.composing_down(composing);
                composing.draw(canvas, (x, y + down), style, cx);
            }
            None => self.layout.draw(canvas, (x, y), style.color()),
        }
    }

    /// Paint the caret of a line that something else painted into `content`, if this has the
    /// focus.
    pub fn paint_caret(
        &mut self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        content: &crate::layout::Rect,
        style: &ComputedStyle,
        cx: &mut crate::paint::PaintCx<'_>,
    ) {
        self.block = self.block_width(style, cx);
        self.paint_caret_now(canvas, content, style);
    }

    /// A line, or a block with what is under it in a colour that can be read on that.
    fn paint_caret_now(
        &self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        content: &crate::layout::Rect,
        style: &ComputedStyle,
    ) {
        let caret = self.caret();
        let x = match self.composing() {
            Some(composing) => composing.caret().map(|caret| caret.x),
            None => Some(caret.x),
        };
        let Some(x) = x.filter(|_| self.has_focus) else {
            return;
        };
        let origin = (content.x - self.scroll_offset, content.y);
        let placed = crate::layout::Rect::new(
            origin.0 + x,
            origin.1 + caret.y,
            self.block.unwrap_or(1.0),
            caret.height,
        );
        let color = style.color();
        crate::scale::draw_rect(canvas, &placed, &crate::paint::fill_paint(color));
        if self.block.is_none() {
            return;
        }
        let is_light = 0.299 * color.r + 0.587 * color.g + 0.114 * color.b > 0.5;
        let level = if is_light { 0.0 } else { 1.0 };
        let against = crate::css::value::Rgba {
            r: level,
            g: level,
            b: level,
            a: color.a,
        };
        canvas.save();
        crate::scale::clip_rect(canvas, &placed, true);
        self.layout.draw(canvas, origin, against);
        canvas.restore();
    }

    /// Paint the placeholder at the content origin while the buffer and any
    /// composition are empty: in the sheet's `placeholder_text_color`, the name
    /// that GTK 3's themes have for it, or else at the half strength GTK 4 gives
    /// `text > placeholder`.
    pub fn paint_placeholder(
        &self,
        canvas: &mut skia_rs_safe::canvas::Canvas<'_>,
        content: &crate::layout::Rect,
        style: &ComputedStyle,
        cx: &mut crate::paint::PaintCx<'_>,
    ) {
        if self.placeholder.is_empty() || !self.buffer.is_empty() || self.preedit.is_some() {
            return;
        }
        let text = style.color();
        let named = cx.colors.get("placeholder_text_color");
        let color = named.and_then(|color| color.resolve(&cx.color_ctx(text)));
        let color = color.unwrap_or(crate::css::value::Rgba {
            a: text.a * 0.5,
            ..text
        });
        TextLayout::build(
            &self.placeholder,
            &TextStyle::from_computed(style),
            cx.fonts,
            Some(content.width),
            WrapMode::None,
            Ellipsize::End,
        )
        .draw(canvas, (content.x, content.y), color);
    }

    /// Apply an IME `commit_string`: splice `text` over the selection, or over what is after the
    /// caret as with a key, record
    /// one undo step, and consume any pending preedit. Returns whether the
    /// buffer changed (an empty commit over no selection is a no-op, so the
    /// controller fires `Change` — and re-syncs surrounding text — only on
    /// `true`).
    pub fn apply_ime_commit(&mut self, text: &str, now: Duration) -> bool {
        self.preedit = None;
        let is_new = if text.is_empty() {
            self.insert(text, now)
        } else {
            self.type_in(text, now)
        };
        self.sync_selection_node();
        is_new
    }

    /// Apply an IME `delete_surrounding_text`: delete `before_len` bytes
    /// before the cursor and `after_len` bytes after it (UTF-8 bytes per the
    /// protocol, clamped to whole characters). Records one undo step.
    /// Returns whether the buffer changed.
    pub fn apply_ime_delete(&mut self, before_len: u32, after_len: u32, now: Duration) -> bool {
        let (before, caret) = self.before();
        let (buffer, cursor) =
            apply_delete_surrounding(&self.buffer, self.cursor, before_len, after_len);
        if buffer == before {
            self.wipe(before);
            self.wipe(buffer);
            return false;
        }
        self.replace_buffer(buffer);
        self.cursor = cursor;
        self.anchor = None;
        self.record((before, caret), now);
        self.sync_selection_node();
        true
    }

    /// Nobody is told what is hidden, nor a secret that is shown: not whoever reads the clipboard,
    /// nor an input method.
    pub(crate) fn may_be_told(&self) -> bool {
        self.visibility && !self.is_secret
    }

    /// Put in what is on the clipboard, as one line and without the end of it: a password is
    /// often copied with that.
    fn paste(
        &mut self,
        clipboard: &mut crate::window::selection::Clipboard,
        now: Duration,
    ) -> EditOutcome {
        let Some(text) = clipboard.paste(crate::window::selection::PASTE_WITHIN, LONGEST_PASTE)
        else {
            return EditOutcome::Moved;
        };
        let mut line = String::with_capacity(text.len());
        let chars = text.trim_end_matches(['\n', '\r']).chars();
        line.extend(chars.map(|c| if c.is_control() { ' ' } else { c }));
        let is_new = !line.is_empty() && self.insert(&line, now);
        self.wipe(text);
        self.wipe(line);
        if is_new {
            EditOutcome::Changed
        } else {
            EditOutcome::Moved
        }
    }

    fn clip<Msg: Clone + 'static>(
        &mut self,
        clip: ClipKey,
        cx: &mut EventCx<'_, Msg>,
    ) -> EditOutcome {
        let range = self.selection();
        match clip {
            ClipKey::Paste => return self.paste(cx.clipboard, cx.clock.now()),
            ClipKey::Held => return EditOutcome::Moved,
            _ if range.is_empty() || !self.may_be_told() => return EditOutcome::Ignored,
            ClipKey::Copy | ClipKey::Cut => {
                cx.cmds.push(Cmd::Copy(self.buffer[range].to_owned()));
            }
        }
        if clip == ClipKey::Copy {
            return EditOutcome::Ignored;
        }
        self.insert("", cx.clock.now());
        EditOutcome::Changed
    }

    /// Apply one key from `GtkText`'s table.
    pub fn key<Msg: Clone + 'static>(
        &mut self,
        key: &KeyEvent,
        cx: &mut EventCx<'_, Msg>,
    ) -> EditOutcome {
        use xkbcommon::xkb::keysyms;
        if !key.pressed {
            return EditOutcome::Ignored;
        }
        let now = cx.clock.now();
        if let Some(clip) = ClipKey::of(key) {
            let outcome = self.clip(clip, cx);
            self.sync_selection_node();
            return outcome;
        }
        let mods = key.effective_mods();
        let ctrl = mods.contains(Mods::CTRL);
        let shift = mods.contains(Mods::SHIFT);
        // Then it is a shortcut: a notebook's, a menu's or the desktop's.
        let shortcut = mods.intersects(Mods::CTRL | Mods::ALT | Mods::LOGO);
        let (sym, shifted) = key.shortcut_letter();

        let move_to = |this: &mut Self, to: usize| {
            if shift {
                this.anchor.get_or_insert(this.cursor);
            } else {
                this.anchor = None;
            }
            this.cursor = to;
        };

        let outcome = match sym {
            keysyms::KEY_Left => {
                let to = if ctrl {
                    self.stepped(step::prev_word)
                } else {
                    self.stepped(step::prev_grapheme)
                };
                move_to(self, to);
                EditOutcome::Moved
            }
            keysyms::KEY_Right => {
                let to = if ctrl {
                    self.stepped(step::next_word)
                } else {
                    self.stepped(step::next_grapheme)
                };
                move_to(self, to);
                EditOutcome::Moved
            }
            keysyms::KEY_Home => {
                move_to(self, 0);
                EditOutcome::Moved
            }
            keysyms::KEY_End => {
                let end = self.buffer.len();
                move_to(self, end);
                EditOutcome::Moved
            }
            keysyms::KEY_a if ctrl && shifted => {
                self.anchor = None;
                EditOutcome::Moved
            }
            keysyms::KEY_backslash if ctrl => {
                self.anchor = None;
                EditOutcome::Moved
            }
            keysyms::KEY_a | keysyms::KEY_slash if ctrl => {
                self.anchor = Some(0);
                self.cursor = self.buffer.len();
                EditOutcome::Moved
            }
            keysyms::KEY_z if ctrl && !shifted => match self.undo.undo() {
                Some((buffer, cursor)) => {
                    self.buffer = buffer;
                    self.cursor = clamp_to_boundary(&self.buffer, cursor);
                    self.anchor = None;
                    EditOutcome::Changed
                }
                None => EditOutcome::Ignored,
            },
            keysyms::KEY_y | keysyms::KEY_z if ctrl => match self.undo.redo() {
                Some((buffer, cursor)) => {
                    self.buffer = buffer;
                    self.cursor = clamp_to_boundary(&self.buffer, cursor);
                    self.anchor = None;
                    EditOutcome::Changed
                }
                None => EditOutcome::Ignored,
            },
            keysyms::KEY_Clear => {
                let (before, caret) = self.before();
                self.buffer.clear();
                self.cursor = 0;
                self.anchor = None;
                self.record((before, caret), now);
                EditOutcome::Changed
            }
            keysyms::KEY_BackSpace => {
                let (before, caret) = self.before();
                let range = self.selection();
                if range.is_empty() {
                    let from = self.stepped(step::prev_grapheme);
                    if from == self.cursor {
                        self.wipe(before);
                        return EditOutcome::Ignored;
                    }
                    self.buffer.replace_range(from..self.cursor, "");
                    self.cursor = from;
                } else {
                    self.buffer.replace_range(range.clone(), "");
                    self.cursor = range.start;
                }
                self.anchor = None;
                self.record((before, caret), now);
                EditOutcome::Changed
            }
            keysyms::KEY_Delete => {
                let (before, caret) = self.before();
                let range = self.selection();
                if range.is_empty() {
                    let to = self.stepped(step::next_grapheme);
                    if to == self.cursor {
                        self.wipe(before);
                        return EditOutcome::Ignored;
                    }
                    self.buffer.replace_range(self.cursor..to, "");
                } else {
                    self.buffer.replace_range(range.clone(), "");
                    self.cursor = range.start;
                }
                self.anchor = None;
                self.record((before, caret), now);
                EditOutcome::Changed
            }
            keysyms::KEY_Return | keysyms::KEY_KP_Enter | keysyms::KEY_ISO_Enter => {
                EditOutcome::Activated
            }
            keysyms::KEY_Insert if !shift && !shortcut => {
                self.overwrite = !self.overwrite;
                EditOutcome::Moved
            }
            _ => {
                let Some(text) = key.utf8.as_deref().filter(|_| !shortcut) else {
                    return EditOutcome::Ignored;
                };
                if text.chars().all(char::is_control) {
                    return EditOutcome::Ignored;
                }
                if self.type_in(text, now) {
                    EditOutcome::Changed
                } else {
                    EditOutcome::Ignored
                }
            }
        };
        self.sync_selection_node();
        outcome
    }
}

impl Drop for TextEditState {
    fn drop(&mut self) {
        if !self.may_be_told() {
            self.buffer.zeroize();
            self.layout.wipe();
        }
    }
}

/// What the selection is filled with, below the text: the theme's selection
/// colour, thin enough to read the text's own colour on. (In the text's colour
/// the selected text could not be seen.)
#[must_use]
pub fn selection_paint(
    style: &ComputedStyle,
    cx: &crate::paint::PaintCx<'_>,
) -> skia_rs_safe::paint::Paint {
    let color = crate::paint::outline::selection_color(style, cx);
    crate::paint::fill_paint(crate::css::value::Rgba { a: 0.4, ..color })
}

#[cfg(test)]
mod tests {
    use super::{Privacy, TextEditState, UndoStack, clamp_to_boundary};
    use crate::css::node::Node;
    use crate::text_input::Preedit;
    use crate::widgets::Headless;
    use std::time::Duration;

    fn edit_with(text: &str) -> (Headless, TextEditState) {
        let mut hx = Headless::new();
        let parent = Node::new("entry");
        let state = TextEditState::build(&parent, text, Privacy::Shown, &mut hx.cx());
        (hx, state)
    }

    /// What was composed for all to see is wiped as what a hidden text has.
    // Mutation check: leave it as it is.
    #[test]
    fn what_is_composed_is_secret_once_the_text_is_hidden() {
        let (mut hx, mut edit) = edit_with("ab");
        edit.preedit = Some(Preedit {
            text: "cd".into(),
            cursor_begin: 2,
            cursor_end: 2,
        });
        edit.compose(hx.cx().fonts);
        assert!(edit.composing().is_some_and(|it| !it.is_secret));
        edit.set_visibility(false);
        assert!(edit.composing().is_some_and(|it| it.is_secret));
    }

    /// What is composed goes to where the selection begins, which is where an input method shows what
    /// there is to choose from.
    // Mutation check: take where the caret is.
    #[test]
    fn with_a_selection_the_place_is_where_that_begins() {
        let (hx, mut edit) = edit_with("hello world");
        let node = Node::new("entry");
        let tree = hx.laid_out(&node);
        (edit.has_focus, edit.shown_width) = (true, 1000.0);
        let mut place = |cursor, anchor| {
            (edit.cursor, edit.anchor) = (cursor, anchor);
            edit.place(&tree, &node)
        };
        let (start, end) = (place(2, None), place(8, None));
        assert_ne!(start, end);
        assert_eq!(place(8, Some(2)), start);
        assert_eq!(place(2, Some(8)), start);
    }

    /// A sheet can say what colour the placeholder has, and has it as it says.
    // Mutation check: go by the text's colour whatever the sheet says.
    #[test]
    fn the_placeholder_has_the_colour_the_sheet_gives_it() {
        use crate::view::builders::EntryExt;
        use crate::view::{Cmd, app::App, app::ScriptStep};
        let shows_red = |name: &str| {
            let css = format!("@define-color {name} #ff0000;\nentry {{ color: #000000; }}");
            let frames = App::new(
                (),
                |(): &mut (), ()| Cmd::None,
                |(): &()| EntryExt::placeholder(crate::widgets::entry::entry(""), "HHHH"),
            )
            .with_sheet(crate::css::cascade::CompiledSheet::compile(&css))
            .with_fonts(crate::text::FontDatabase::new())
            .run_offscreen(
                (200, 40),
                std::rc::Rc::new(crate::anim::ManualClock::new()),
                vec![ScriptStep::Capture],
            )
            .expect("the offscreen loop runs");
            (0..40 * 200)
                .filter_map(|at| frames.pixel(0, at % 200, at / 200))
                .any(|(r, g, _, a)| a > 200 && r > 200 && g < 60)
        };
        assert!(shows_red("placeholder_text_color"));
        assert!(!shows_red("another_color"));
    }

    /// What is composed stands on the line of the text, also if one of them has a character that
    /// is higher than the line, and that is not cut off.
    // Mutation checks: draw it from the top of the line, in a field and in a text view; clip it to
    // the line, in either.
    #[test]
    fn what_is_composed_is_on_the_line_of_the_text() {
        use crate::view::{App, Cmd, View, app::ScriptStep, builders as w};
        use crate::window::{InputEvent, SurfaceTarget};
        const SIZE: (u32, u32) = (200, 100);
        if !crate::text::is_higher_than_a_line("〱") {
            return;
        }
        // Where each letter begins and ends from top to bottom, from left to right.
        let letters = |is_view: bool, text: &'static str, composed: &'static str| {
            let view = move |(): &()| -> View<()> {
                let field = if is_view {
                    w::text_view(text).on_change(|_| ())
                } else {
                    crate::widgets::entry::entry(text).on_change(|_| ())
                };
                field
                    .halign(crate::layout::Align::Fill)
                    .valign(crate::layout::Align::Center)
            };
            let css = "* { min-height: 0; padding: 0; border: none; background: #fff; \
                       color: #f00; font-size: 24px; outline: none; }";
            let sym = xkbcommon::xkb::keysyms::KEY_End.into();
            let end = crate::window::keyboard::KeyEvent {
                keycode: 0,
                keysym: sym,
                base: sym,
                utf8: None,
                mods: crate::window::keyboard::Mods::empty(),
                consumed: crate::window::keyboard::Mods::empty(),
                pressed: true,
                repeat: false,
                serial: 0,
                time_ms: 0,
            };
            let frames = App::new((), |(): &mut (), ()| Cmd::None, view)
                .with_autofocus_first(true)
                .with_sheet(crate::css::cascade::CompiledSheet::compile(css))
                .with_fonts(crate::text::FontDatabase::new())
                .run_offscreen(
                    SIZE,
                    std::rc::Rc::new(crate::anim::ManualClock::new()),
                    vec![
                        ScriptStep::Event(InputEvent::KeyboardEnter {
                            serial: 1,
                            target: SurfaceTarget::Window,
                        }),
                        ScriptStep::Advance(Duration::from_millis(16)),
                        ScriptStep::Event(InputEvent::Key(end)),
                        ScriptStep::Event(InputEvent::ImePreedit {
                            text: composed.into(),
                            cursor_begin: -1,
                            cursor_end: -1,
                        }),
                        ScriptStep::Advance(Duration::from_millis(16)),
                        ScriptStep::Capture,
                    ],
                )
                .expect("the offscreen loop runs");
            let is_ink = |x, y| frames.pixel(0, x, y).is_some_and(|it| it.1 < 128);
            let mut letters: Vec<(u32, u32)> = Vec::new();
            let mut is_in_one = false;
            for x in 0..SIZE.0 {
                let mut ink: Vec<u32> = (0..SIZE.1).filter(|y| is_ink(x, *y)).collect();
                // The line below what is composed is no part of a letter.
                let gap = ink.windows(2).rposition(|two| two[1] > two[0] + 1);
                let last = gap.map_or(0, |gap| gap + 1);
                if ink.get(last).is_some_and(|y| *y > 58) && ink.len() - last <= 2 {
                    ink.truncate(last);
                }
                if let (Some(top), Some(bottom)) = (ink.first(), ink.last()) {
                    if !is_in_one {
                        letters.push((*top, *bottom));
                    }
                    let last = letters.last_mut().expect("one");
                    *last = (last.0.min(*top), last.1.max(*bottom));
                }
                is_in_one = !ink.is_empty();
            }
            letters
        };
        for is_view in [false, true] {
            let mut heights = Vec::new();
            for (text, composed) in [("〱H", "H"), ("H", "〱H")] {
                let mut letters = letters(is_view, text, composed);
                assert_eq!(letters.len(), 3, "{is_view} {text}: {letters:?}");
                let highest = (0..3).max_by_key(|at| letters[*at].1 - letters[*at].0);
                let high = letters.remove(highest.expect("three"));
                assert_eq!(letters[0], letters[1], "{is_view} {text}: {high:?}");
                assert!(high.0 < letters[0].0, "{is_view} {text}: {high:?}");
                heights.push(high.1 - high.0);
            }
            assert_eq!(heights[0], heights[1], "{is_view}: it is cut off");
        }
    }

    /// The placeholder shows in an empty entry, goes with the first
    /// character, and is absent without the prop.
    // Mutation check: drop the `buffer.is_empty()` test and the typed frame
    // still carries it; drop the draw and the first pair is equal.
    #[test]
    fn an_empty_entry_paints_its_placeholder_until_text_arrives() {
        use crate::view::builders::{EntryExt, PasswordEntryExt, SearchEntryExt};
        use crate::view::{Cmd, View, app::App, app::ScriptStep};
        use crate::widgets::{
            entry::entry, password_entry::password_entry, search_entry::search_entry,
        };
        let ink = |view: fn(&'static str, &'static str) -> View<()>,
                   text: &'static str,
                   hint: &'static str| {
            let frames = App::new(
                (),
                |(): &mut (), ()| Cmd::None,
                move |(): &()| view(text, hint),
            )
            .with_fonts(crate::text::FontDatabase::new())
            .with_icons(crate::icons::IconTheme::with_name_and_roots(
                "hicolor",
                vec![],
            ))
            .run_offscreen(
                (200, 40),
                std::rc::Rc::new(crate::anim::ManualClock::new()),
                vec![ScriptStep::Capture],
            )
            .expect("the offscreen loop runs");
            (0..40)
                .flat_map(|y| (0..200).map(move |x| (x, y)))
                .map(|(x, y)| frames.pixel(0, x, y))
                .collect::<Vec<_>>()
        };
        let kinds: [fn(&'static str, &'static str) -> View<()>; 3] = [
            |text, hint| EntryExt::placeholder(entry(text), hint).width_request(180),
            |text, hint| SearchEntryExt::placeholder(search_entry(text), hint).width_request(180),
            |text, hint| {
                PasswordEntryExt::placeholder(password_entry(text), hint).width_request(180)
            },
        ];
        for (i, kind) in kinds.into_iter().enumerate() {
            assert_ne!(ink(kind, "", "Hint"), ink(kind, "", ""), "kind {i}: shown");
            assert_eq!(ink(kind, "a", "Hint"), ink(kind, "a", ""), "kind {i}: gone");
        }
    }

    /// The caret says where what is typed goes, so it is in no other field.
    // Mutation checks, for each kind: always paint it; never do; leave it as the focus goes.
    #[test]
    fn only_the_field_with_the_focus_has_a_caret() {
        use crate::view::builders::box_;
        use crate::view::{App, Cmd, ScriptStep, View};
        use crate::widgets::types::Orientation;
        use crate::widgets::{
            entry::entry, password_entry::password_entry, search_entry::search_entry,
        };
        use crate::window::layer::BTN_LEFT;
        use crate::window::{InputEvent, SurfaceTarget};
        const HEIGHT: u32 = 50;
        let kinds: [fn() -> View<()>; 3] =
            [|| entry(""), || search_entry(""), || password_entry("")];
        for (kind, field) in kinds.into_iter().enumerate() {
            let click = |y: f64| {
                let button = |pressed| {
                    ScriptStep::Event(InputEvent::PointerButton {
                        button: BTN_LEFT,
                        pressed,
                        serial: 1,
                        time_ms: 0,
                    })
                };
                let to = InputEvent::PointerMotion {
                    x: 100.0,
                    y,
                    time_ms: 0,
                };
                let settled = ScriptStep::Advance(Duration::from_secs(2));
                [ScriptStep::Event(to), button(true), button(false), settled]
            };
            let enter = ScriptStep::Event(InputEvent::PointerEnter {
                x: 100.0,
                y: 25.0,
                serial: 1,
                target: SurfaceTarget::Window,
            });
            let mut script = vec![enter, ScriptStep::Capture];
            for y in [25.0, 75.0] {
                script.extend(click(y));
                script.push(ScriptStep::Capture);
            }
            let frames = App::new(
                (),
                |(): &mut (), ()| Cmd::None,
                move |(): &()| {
                    let fields = [field(), field()];
                    let fields =
                        fields.map(|it| it.width_request(200).height_request(HEIGHT as i32));
                    box_(Orientation::Vertical, fields)
                },
            )
            .with_fonts(crate::text::FontDatabase::new())
            .with_icons(crate::icons::IconTheme::with_name_and_roots(
                "hicolor",
                vec![],
            ))
            .run_offscreen(
                (200, 2 * HEIGHT),
                std::rc::Rc::new(crate::anim::ManualClock::new()),
                script,
            )
            .expect("the offscreen loop runs");
            // A line of one pixel, apart from the edges, that is not there without the focus.
            let has_caret = |frame: usize, field: u32| {
                let at = |frame, x, y| frames.pixel(frame, x, field * HEIGHT + y);
                (6..194).any(|x| {
                    let is_new = |x: u32| (20..30).all(|y| at(frame, x, y) != at(0, x, y));
                    is_new(x) && !is_new(x - 1) && !is_new(x + 1)
                })
            };
            let carets = |frame| [has_caret(frame, 0), has_caret(frame, 1)];
            assert_eq!(
                carets(1),
                [true, false],
                "kind {kind}: the first is clicked"
            );
            assert_eq!(carets(2), [false, true], "kind {kind}: then the second");
            // And neither had one at first, which is what the others are compared to.
            let line = |x: u32| (20..30).map(move |y| (x, y));
            let is_plain = (100..190)
                .all(|x| line(x).all(|(x, y)| frames.pixel(0, x, y) == frames.pixel(0, 100, 25)));
            let left = |field: u32| {
                (6..99)
                    .filter(|x| {
                        let at = |x, y| frames.pixel(0, x, field * HEIGHT + y);
                        (20..30).all(|y| at(*x, y) != at(x - 1, y) && at(*x, y) != at(x + 1, y))
                    })
                    .count()
            };
            assert!(is_plain && left(0) + left(1) == 0, "kind {kind}: at rest");
        }
    }

    #[test]
    fn a_caret_landing_inside_a_codepoint_walks_back_to_its_start() {
        // mutation: return `offset.min(s.len())` from clamp_to_boundary and
        // the three multi-byte cases below all report a mid-codepoint offset,
        // which is exactly the offset `String::replace_range` panics on.
        let s = "a\u{1F600}c"; // 'a', a four-byte emoji at 1..5, 'c'
        assert_eq!(clamp_to_boundary(s, 3), 1, "mid-emoji walks back to 1");
        assert_eq!(clamp_to_boundary(s, 4), 1);
        assert_eq!(clamp_to_boundary(s, 5), 5, "a real boundary stands");
        assert_eq!(clamp_to_boundary(s, 99), s.len(), "past the end clamps");
        assert_eq!(clamp_to_boundary("", 7), 0, "an empty buffer has only 0");
        for n in 0..=s.len() + 4 {
            let at = clamp_to_boundary(s, n);
            assert!(s.is_char_boundary(at), "{n} -> {at} must be splittable");
            let mut owned = s.to_owned();
            owned.replace_range(at..at, "z"); // must never panic
        }
    }

    #[test]
    fn consecutive_single_character_insertions_coalesce_into_one_undo_step() {
        // mutation: drop the COALESCE window check in `record` and undo walks
        // back one character at a time, so the first assertion sees "ab".
        let mut undo = UndoStack::new(true);
        undo.record(("", 0), ("a", 1), Duration::from_millis(0));
        undo.record(("a", 1), ("ab", 2), Duration::from_millis(100));
        undo.record(("ab", 2), ("abc", 3), Duration::from_millis(200));
        assert_eq!(
            undo.undo(),
            Some((String::new(), 0)),
            "one step back to empty"
        );
        assert_eq!(undo.undo(), None, "and nothing below it");
        assert_eq!(undo.redo(), Some(("abc".to_owned(), 3)));
    }

    #[test]
    fn a_pause_breaks_the_coalescing_run() {
        // mutation: widen COALESCE to an hour and this collapses to one step.
        let mut undo = UndoStack::new(true);
        undo.record(("", 0), ("a", 1), Duration::from_millis(0));
        undo.record(("a", 1), ("ab", 2), Duration::from_millis(5_000));
        assert_eq!(
            undo.undo(),
            Some(("a".to_owned(), 1)),
            "the pause split the run"
        );
        assert_eq!(undo.undo(), Some((String::new(), 0)));
    }

    #[test]
    fn a_disabled_undo_stack_records_nothing_and_never_panics() {
        // mutation: ignore `enabled` in `record` and can_undo becomes true.
        let mut undo = UndoStack::new(false);
        undo.record(("", 0), ("a", 1), Duration::ZERO);
        assert!(!undo.can_undo() && !undo.can_redo());
        assert_eq!(undo.undo(), None);
        assert_eq!(undo.redo(), None);
    }

    #[test]
    fn the_stack_is_bounded_so_a_held_key_cannot_grow_it_without_limit() {
        // mutation: remove the MAX_STEPS truncation and the depth grows to 5000.
        let mut undo = UndoStack::new(true);
        for step in 0..5_000u64 {
            let before = "x".repeat(step as usize);
            let after = "x".repeat(step as usize + 1);
            // Steps a full second apart never coalesce.
            undo.record(
                (&before, before.len()),
                (&after, after.len()),
                Duration::from_secs(step),
            );
        }
        let mut depth = 0usize;
        while undo.undo().is_some() {
            depth += 1;
            assert!(depth <= UndoStack::MAX_STEPS, "the stack must be bounded");
        }
        assert_eq!(depth, UndoStack::MAX_STEPS);
    }

    #[test]
    fn an_ime_commit_replaces_the_selection_and_records_one_undo_step() {
        // mutation: splice at the cursor instead of the selection and
        // " world" survives; mutation: skip `undo.record` and the undo below
        // returns `None`.
        let (_hx, mut edit) = edit_with("hello world");
        edit.cursor = 5;
        edit.anchor = Some(11);
        assert!(edit.apply_ime_commit("there", Duration::ZERO));
        assert_eq!(edit.buffer, "hellothere");
        assert_eq!(edit.cursor, 10);
        assert_eq!(edit.anchor, None);
        assert_eq!(
            edit.undo.undo(),
            Some(("hello world".to_owned(), 5)),
            "one step back to the pre-commit buffer"
        );
    }

    /// Of a long text there are not as many steps, but always the last.
    // Mutation checks: keep all; not even the last.
    #[test]
    fn the_undo_stack_of_a_long_text_is_not_as_deep() {
        let depth = |length: usize| {
            let mut stack = UndoStack::new(true);
            let texts = ["a", "b"].map(|it| it.repeat(length));
            for step in 0..1000 {
                let (before, after) = (&texts[step % 2], &texts[(step + 1) % 2]);
                stack.record((before, 0), (after, 0), Duration::ZERO);
            }
            std::iter::from_fn(|| stack.undo()).count()
        };
        assert_eq!(depth(20), UndoStack::MAX_STEPS);
        assert_eq!(depth(64 * 1024), 128);
        assert_eq!(depth(9 * 1024 * 1024), 1);
    }

    /// The most that is pasted is there at once, and so is what is typed then.
    // Mutation check: shape each prefix for its caret.
    #[test]
    fn a_long_paste_and_the_keys_after_it_take_no_time() {
        for text in ["x".repeat(super::LONGEST_PASTE), "wörd €uro ".repeat(5041)] {
            let (mut hx, mut edit) = edit_with("");
            for typed in [text.as_str(), "a", "b"] {
                let begun = std::time::Instant::now();
                assert!(edit.apply_ime_commit(typed, Duration::ZERO));
                edit.reshape(&mut hx.cx());
                let took = begun.elapsed();
                println!("{} bytes more: {took:?}", typed.len());
                // Some 20 ms; it was minutes.
                assert!(took < Duration::from_secs(5), "{took:?}");
            }
            assert_eq!(
                edit.layout.byte_at((edit.layout.size().0, 0.0)),
                edit.buffer.len()
            );
        }
    }

    /// The text that the model had before is not brought back by an undo, in what
    /// may be the field of something else by now. The user's own is.
    // Mutation checks: keep the steps; drop them for the same text as well; turn
    // it on again.
    #[test]
    fn a_text_from_the_model_is_not_undone() {
        let (mut hx, mut edit) = edit_with("one");
        assert!(edit.apply_ime_commit("s", Duration::ZERO));
        let typed = edit.buffer.clone();
        edit.set_text(&typed, &mut hx.cx());
        assert!(edit.undo.can_undo());
        edit.set_text("two", &mut hx.cx());
        assert_eq!(edit.undo.undo(), None);
        assert_eq!(edit.undo.redo(), None);
        edit.undo.set_enabled(false);
        edit.set_text("three", &mut hx.cx());
        edit.undo.record(("three", 5), ("four", 0), Duration::ZERO);
        assert!(!edit.undo.can_undo());
    }

    #[test]
    fn an_ime_commit_with_no_change_reports_unchanged() {
        // mutation: always return `true` and the controller fires a spurious
        // `Change` (and an `ime_sync`) for an empty commit.
        let (_hx, mut edit) = edit_with("hi");
        assert!(!edit.apply_ime_commit("", Duration::ZERO));
        assert_eq!(edit.buffer, "hi");
    }

    /// What is composed goes in as what is typed does.
    // Mutation checks: put it before what is there; take that away for a commit of nothing.
    #[test]
    fn an_ime_commit_overwrites_as_a_key_does() {
        let (_hx, mut edit) = edit_with("abc");
        edit.overwrite = true;
        edit.cursor = 0;
        assert!(!edit.apply_ime_commit("", Duration::ZERO));
        assert_eq!(edit.buffer, "abc");
        assert!(edit.apply_ime_commit("に", Duration::ZERO));
        assert_eq!((edit.buffer.as_str(), edit.cursor), ("にbc", 3));
        // With a selection it is that.
        edit.anchor = Some(0);
        assert!(edit.apply_ime_commit("x", Duration::ZERO));
        assert_eq!(edit.buffer, "xbc");
        edit.cursor = 3;
        assert!(edit.apply_ime_commit("d", Duration::ZERO));
        assert_eq!(edit.buffer, "xbcd");
        edit.max_length = Some(4);
        assert!(!edit.apply_ime_commit("e", Duration::ZERO));
        assert_eq!(edit.buffer, "xbcd");
    }

    /// A text with room for so many bytes has no more, and no half of a character.
    // Mutation checks: leave out the limit; cut at it; do not count what is selected.
    #[test]
    fn a_limit_in_bytes_cuts_no_character() {
        let (_hx, mut edit) = edit_with("abc");
        (edit.max_bytes, edit.anchor) = (Some(8), Some(2));
        // An `e` with an accent of its own, which is three bytes.
        assert!(edit.apply_ime_commit("中e\u{301}国", Duration::ZERO));
        assert_eq!(edit.buffer, "ab中e\u{301}");
        assert!(!edit.apply_ime_commit("x", Duration::ZERO));
        // There is room for the `e` alone.
        let (_hx, mut edit) = edit_with("abc");
        edit.max_bytes = Some(7);
        assert!(edit.apply_ime_commit("中e\u{301}", Duration::ZERO));
        assert_eq!(edit.buffer, "abc中");
    }

    /// With a letter that there is no room for, neither what it is typed over nor what is selected
    /// goes.
    // Mutation checks: take it away; leave it selected.
    #[test]
    fn what_has_no_room_overwrites_nothing() {
        let (_hx, mut edit) = edit_with("abc");
        (edit.max_bytes, edit.overwrite, edit.cursor) = (Some(4), true, 0);
        assert!(!edit.apply_ime_commit("中", Duration::ZERO));
        assert_eq!((edit.buffer.as_str(), edit.cursor), ("abc", 0));
        assert!(edit.selection().is_empty(), "it looks selected");
        assert!(edit.apply_ime_commit("é", Duration::ZERO));
        assert_eq!((edit.buffer.as_str(), edit.cursor), ("ébc", 2));
        edit.anchor = Some(3);
        assert!(!edit.apply_ime_commit("中", Duration::ZERO));
        assert_eq!((edit.buffer.as_str(), edit.selection()), ("ébc", 2..3));
    }

    /// What is pasted is one line, without the end that it was copied with.
    // Mutation checks: keep the end; keep what is no character; put it in without a limit.
    #[test]
    fn what_is_pasted_is_one_line() {
        let cases = [
            ("pass word\r\n", None, "abpass wordc"),
            ("a\tb\n\nc\n", None, "aba b  cc"),
            ("\n", None, "abc"),
            ("", None, "abc"),
            ("wxyz", Some(5), "abwxc"),
        ];
        for (there, limit, expected) in cases {
            let (mut hx, mut edit) = edit_with("abc");
            (edit.cursor, edit.max_length) = (2, limit);
            let node = Node::new("entry");
            let mut cx = hx.event_cx::<()>(&node);
            cx.clipboard.copy(there, 0);
            edit.key(&Headless::key_with_mods("v", &["Control"]), &mut cx);
            assert_eq!(edit.buffer, expected, "{there:?}");
        }
    }

    /// A paste that is held is one, and what is too long for a line is none.
    // Mutation checks: paste with each repeat; leave out the limit.
    #[test]
    fn a_paste_is_once_and_not_endless() {
        for (length, repeats, expected) in [(3, false, 6), (3, true, 3), (65_537, false, 3)] {
            let (mut hx, mut edit) = edit_with("abc");
            let node = Node::new("entry");
            let mut cx = hx.event_cx::<()>(&node);
            cx.clipboard.copy(&"x".repeat(length), 0);
            let mut key = Headless::key_with_mods("v", &["Control"]);
            key.repeat = repeats;
            let outcome = edit.key(&key, &mut cx);
            assert_ne!(outcome, super::EditOutcome::Ignored);
            assert_eq!(edit.buffer.len(), expected);
        }
    }

    #[test]
    fn a_preedit_is_display_only_until_the_commit_lands() {
        // mutation: write the preedit text into `buffer` and the assertion
        // below sees it early; mutation: leave `preedit` set after the commit
        // and a stale composition keeps painting.
        let (_hx, mut edit) = edit_with("hi");
        edit.apply_ime_preedit(Some(Preedit {
            text: "に".into(),
            cursor_begin: 3,
            cursor_end: 3,
        }));
        assert_eq!(edit.buffer, "hi", "preedit must not touch the buffer");
        assert!(edit.preedit.is_some());
        assert!(edit.apply_ime_commit("に", Duration::ZERO));
        assert_eq!(edit.buffer, "hiに");
        assert_eq!(edit.preedit, None, "the commit consumes the preedit");
    }

    #[test]
    fn an_ime_delete_clamps_to_char_boundaries() {
        // mutation: slice at the raw byte offsets and this panics inside the
        // emoji; mutation: ignore the undo record and Ctrl+Z cannot restore.
        let (_hx, mut edit) = edit_with("a\u{1F600}c");
        edit.cursor = 5;
        assert!(edit.apply_ime_delete(4, 0, Duration::ZERO));
        assert_eq!(edit.buffer, "ac");
        assert_eq!(edit.cursor, 1);
        assert_eq!(
            edit.undo.undo().map(|(buffer, _)| buffer),
            Some("a\u{1F600}c".to_owned())
        );
    }

    #[test]
    fn a_model_text_write_clears_a_pending_preedit() {
        // mutation: drop the clear in `set_text` and a model-driven buffer
        // swap leaves a stale composition painting over the new text.
        let (mut hx, mut edit) = edit_with("hi");
        edit.apply_ime_preedit(Some(Preedit {
            text: "に".into(),
            cursor_begin: 3,
            cursor_end: 3,
        }));
        edit.set_text("bye", &mut hx.cx());
        assert_eq!(edit.preedit, None);
        // It has been told of the last word only now, and the next one has begun.
        edit.apply_ime_preedit(Some(Preedit {
            text: "next".into(),
            cursor_begin: 4,
            cursor_end: 4,
        }));
        edit.set_text("bye", &mut hx.cx());
        assert!(edit.preedit.is_some());
    }

    /// Mutation check: start at the top.
    #[test]
    fn a_line_is_in_the_middle_of_a_taller_box() {
        use crate::layout::Rect;
        let mut hx = crate::widgets::Headless::new();
        let node = Node::new("entry");
        let edit = TextEditState::build(&node, "hi", Privacy::Shown, &mut hx.cx());
        let high = edit.layout.size().1;
        let top = |height: f32| edit.line_rect(Rect::new(3.0, 5.0, 50.0, height)).y;
        assert_eq!(top(high), 5.0);
        assert_eq!(top(high + 20.0), 15.0);
        assert_eq!(
            top(high - 4.0),
            5.0,
            "one that is too high starts at the top"
        );
    }
}
