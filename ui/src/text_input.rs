//! The `zwp_text_input_v3` client: IME composition for entry-family widgets.
//!
//! Pure protocol logic lives here so libtest covers it without a compositor:
//! [`apply_commit_string`]/[`apply_delete_surrounding`] splice IME-delivered
//! text into a buffer, [`Preedit`] is display-only state that never touches
//! the buffer, [`PendingState`] diffs the double-buffered client state so
//! unchanged state is never re-sent, and [`ContentPurpose`]/[`ContentHint`]
//! map to the wire `content_type` values. The live proxy wrapper
//! ([`TextInputConn`]) and the `Window` wiring sit on top of this.

use zeroize::Zeroize as _;

use crate::css::node::Node;
use crate::layout::{LayoutTree, Rect};
use crate::widgets::edit::clamp_to_boundary;
use crate::window::InputEvent;

/// Apply an IME `commit_string` to `buffer`: replace the selection
/// (`cursor`..`anchor`, `None` anchor means no selection) with `text`.
///
/// Returns the new buffer and the new cursor (byte offset just past the
/// inserted text). Untrusted input never panics: offsets are clamped to
/// `char` boundaries first.
#[must_use]
pub fn apply_commit_string(
    buffer: &str,
    cursor: usize,
    anchor: Option<usize>,
    text: &str,
) -> (String, usize) {
    let cursor = clamp_to_boundary(buffer, cursor);
    let anchor = clamp_to_boundary(buffer, anchor.unwrap_or(cursor));
    let start = anchor.min(cursor);
    let end = anchor.max(cursor);
    let mut out = String::with_capacity(buffer.len() + text.len());
    out.push_str(&buffer[..start]);
    out.push_str(text);
    out.push_str(&buffer[end..]);
    (out, start + text.len())
}

/// Apply an IME `delete_surrounding_text` to `buffer`: delete `before_len`
/// bytes before the cursor and `after_len` bytes after it.
///
/// Lengths are UTF-8 bytes per the protocol. Both ends are walked down to
/// the nearest `char` boundary, so only whole characters are ever removed
/// and this never panics, even when the IME names a range that splits a
/// codepoint. Returns the new buffer and the new cursor.
#[must_use]
pub fn apply_delete_surrounding(
    buffer: &str,
    cursor: usize,
    before_len: u32,
    after_len: u32,
) -> (String, usize) {
    let cursor = clamp_to_boundary(buffer, cursor);
    let before = (before_len as usize).min(cursor);
    let mut start = cursor - before;
    while !buffer.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (cursor.saturating_add(after_len as usize)).min(buffer.len());
    while !buffer.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(buffer.len().saturating_sub(end - start));
    out.push_str(&buffer[..start]);
    out.push_str(&buffer[end..]);
    (out, start)
}

/// What an IME has composed. It may be for a password: it is wiped when it is dropped, and only its
/// length is printed.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Composed(String);

impl std::ops::Deref for Composed {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl From<String> for Composed {
    fn from(text: String) -> Self {
        Composed(text)
    }
}

impl From<&str> for Composed {
    fn from(text: &str) -> Self {
        Composed(text.to_owned())
    }
}

impl std::fmt::Debug for Composed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} bytes", self.0.len())
    }
}

impl Drop for Composed {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// An in-flight IME preedit: display-only text that never touches the buffer
/// until a `commit_string` arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preedit {
    /// The composing text.
    pub text: Composed,
    /// Byte offset of the cursor within [`Preedit::text`]. There is none if this and
    /// [`Preedit::cursor_end`] are -1.
    pub cursor_begin: i32,
    /// Where what is marked from the cursor on ends within [`Preedit::text`].
    pub cursor_end: i32,
}

impl Preedit {
    /// Where the caret is in [`Preedit::text`], if there is to be one.
    #[must_use]
    pub fn caret(&self) -> Option<usize> {
        let is_hidden = self.cursor_begin < 0 && self.cursor_end < 0;
        (!is_hidden).then(|| self.offset(self.cursor_begin))
    }

    /// What of [`Preedit::text`] is marked, as the word that the choice is of.
    #[must_use]
    pub fn marked(&self) -> std::ops::Range<usize> {
        let ends = [self.cursor_begin, self.cursor_end].map(|end| self.offset(end));
        ends[0].min(ends[1])..ends[0].max(ends[1])
    }

    fn offset(&self, said: i32) -> usize {
        clamp_to_boundary(&self.text, usize::try_from(said).unwrap_or(0))
    }
}

/// The toolkit-side content purpose, mapped 1:1 to the wire
/// `content_purpose` enum (`text-input-unstable-v3.xml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentPurpose {
    Normal,
    Password,
    Terminal,
}

impl ContentPurpose {
    /// The wire value.
    #[must_use]
    pub fn wire(self) -> u32 {
        match self {
            Self::Normal => 0,
            Self::Password => 8,
            Self::Terminal => 13,
        }
    }
}

/// The toolkit-side content hint bitfield, mapped 1:1 to the wire
/// `content_hint` bitfield.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentHint(u32);

impl ContentHint {
    /// No special behavior.
    pub const NONE: Self = Self(0);
    /// Characters should be hidden.
    pub const HIDDEN_TEXT: Self = Self(0x40);
    /// Typed text should not be stored.
    pub const SENSITIVE_DATA: Self = Self(0x80);
    /// The text input is multiline.
    pub const MULTILINE: Self = Self(0x200);

    /// This and `other`.
    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The wire value.
    #[must_use]
    pub fn wire(self) -> u32 {
        self.0
    }
}

/// The longest text, in bytes, that is sent in a request. A message has 4096 with all that is in
/// it, and the connection ends with one that is longer; `set_surrounding_text` asks for this.
const MOST_SENT: usize = 4000;

/// `text` as a request can have it: not too long, and without a NUL, which would end it.
#[must_use]
pub fn sendable(text: &str) -> String {
    text[..clamp_to_boundary(text, MOST_SENT)].replace('\0', " ")
}

/// The part of `text` that is sent for a caret and what is selected from it to `anchor`: all of
/// it, or as much as goes, with about as much before as after. What is selected is in it, unless
/// it is too long itself.
fn around(text: &str, cursor: usize, anchor: usize) -> std::ops::Range<usize> {
    if text.len() <= MOST_SENT {
        return 0..text.len();
    }
    let (mut first, mut last) = (cursor.min(anchor), cursor.max(anchor));
    if last - first > MOST_SENT {
        (first, last) = (cursor, cursor);
    }
    let before = (MOST_SENT - (last - first)) / 2;
    let mut start = first.saturating_sub(before).min(text.len() - MOST_SENT);
    let end = clamp_to_boundary(text, start + MOST_SENT);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    start..end
}

/// What an IME wants done, all of it at once with the `done` that comes last.
#[derive(Debug, Default)]
pub(crate) struct Said {
    /// What is being composed, and where the caret is in it.
    pub(crate) preedit: Option<(Composed, i32, i32)>,
    pub(crate) commit: Option<Composed>,
    /// How many bytes to take away before the caret and after it.
    pub(crate) delete: (u32, u32),
    /// Whether something is being composed since the last `done`.
    composes: bool,
}

impl Said {
    /// All of it, in the order that the protocol has it done in, whatever it was said in. What was
    /// being composed is gone when nothing is said of it.
    pub(crate) fn done(&mut self) -> impl Iterator<Item = InputEvent> + use<> {
        let said = std::mem::take(self);
        let (before, after) = said.delete;
        let deletes = said.delete != (0, 0);
        let delete = deletes.then_some(InputEvent::ImeDelete { before, after });
        let preedit = said.preedit.unwrap_or_default();
        self.composes = !preedit.0.is_empty();
        let (text, cursor_begin, cursor_end) = preedit;
        let preedit = (self.composes || said.composes).then_some(InputEvent::ImePreedit {
            text,
            cursor_begin,
            cursor_end,
        });
        let commit = said.commit.map(InputEvent::ImeCommit);
        delete.into_iter().chain(commit).chain(preedit)
    }
}

/// Where a caret is on its surface: x, y, width and height.
pub type CaretPlace = (i32, i32, i32, i32);

/// One snapshot of the double-buffered client state, as one `commit` sends.
#[derive(Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The text around the caret. The offsets are in this. Nothing of a password: the IME is not
    /// told that there is one.
    pub surrounding: Option<String>,
    /// Cursor byte offset, as the wire's `i32`.
    pub cursor: i32,
    /// Anchor byte offset (`== cursor` when there is no selection).
    pub anchor: i32,
    /// Wire `content_hint` bits.
    pub hint: u32,
    /// Wire `content_purpose` value.
    pub purpose: u32,
    /// Cursor rectangle in surface-local coordinates (x, y, w, h).
    pub cursor_rect: (i32, i32, i32, i32),
}

impl std::fmt::Debug for Snapshot {
    /// Of the text only the length.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("surrounding", &self.surrounding.as_ref().map(String::len))
            .field("cursor", &self.cursor)
            .field("anchor", &self.anchor)
            .field("hint", &self.hint)
            .field("purpose", &self.purpose)
            .field("cursor_rect", &self.cursor_rect)
            .finish()
    }
}

impl Snapshot {
    /// Of a field whose text is nobody's business, nor how long it is.
    #[must_use]
    pub fn without_text(
        hint: ContentHint,
        purpose: ContentPurpose,
        cursor_rect: (i32, i32, i32, i32),
    ) -> Self {
        Snapshot {
            surrounding: None,
            cursor: 0,
            anchor: 0,
            hint: hint.wire(),
            purpose: purpose.wire(),
            cursor_rect,
        }
    }

    /// Build a snapshot from live widget state. Offsets are clamped to
    /// `char` boundaries and saturated to the wire's `i32`: controllers
    /// always hold valid offsets, but this is the trust boundary, so it
    /// does not assume that.
    #[must_use]
    pub fn new(
        buffer: &str,
        cursor: usize,
        anchor: Option<usize>,
        hint: ContentHint,
        purpose: ContentPurpose,
        cursor_rect: (i32, i32, i32, i32),
    ) -> Self {
        fn wire(offset: usize) -> i32 {
            i32::try_from(offset).unwrap_or(i32::MAX)
        }
        let cursor = clamp_to_boundary(buffer, cursor);
        let anchor = clamp_to_boundary(buffer, anchor.unwrap_or(cursor));
        let part = around(buffer, cursor, anchor);
        Snapshot {
            surrounding: Some(sendable(&buffer[part.clone()])),
            cursor: wire(cursor - part.start),
            anchor: wire(anchor.clamp(part.start, part.end) - part.start),
            hint: hint.wire(),
            purpose: purpose.wire(),
            cursor_rect,
        }
    }
}

/// The caret's surface-local rectangle for `set_cursor_rectangle`.
///
/// `tree.allocation(node)` is absolute (surface space); the `caret` rect the
/// layout reports is relative to the shaped line's origin, which paints at
/// the content-box origin minus the scroll offset. Falls back to an empty
/// rect at the origin when nothing is laid out yet — `Window::ime_shown`
/// after the layout repairs it.
#[must_use]
pub fn caret_surface_rect(
    tree: &LayoutTree,
    node: &Node,
    caret: &Rect,
    scroll: (f32, f32),
) -> (i32, i32, i32, i32) {
    let Some(alloc) = tree.allocation(node) else {
        return (0, 0, 0, 0);
    };
    let x = alloc.content_box.x - scroll.0 + caret.x;
    let y = alloc.content_box.y - scroll.1 + caret.y;
    (
        x as i32,
        y as i32,
        caret.width.max(1.0) as i32,
        caret.height as i32,
    )
}

/// The double-buffered client state: staged values are diffed against the
/// last committed ones so unchanged state is never re-sent.
#[derive(Debug, Clone, Default)]
pub struct PendingState {
    last: Option<Snapshot>,
    next: Option<Snapshot>,
}

impl PendingState {
    /// An empty state: nothing staged, nothing committed.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stage a snapshot; overwrites whatever was staged but uncommitted.
    pub fn stage(&mut self, snapshot: Snapshot) {
        self.next = Some(snapshot);
    }

    /// Take the staged snapshot if it differs from the last commit.
    ///
    /// Returns `None` when nothing is staged or the staged snapshot is
    /// identical to the last commit. A taken snapshot becomes the last
    /// commit.
    pub fn take_commit(&mut self) -> Option<Snapshot> {
        let next = self.next.take()?;
        if self.last.as_ref() == Some(&next) {
            return None;
        }
        self.last = Some(next.clone());
        Some(next)
    }

    /// Whether anything was committed since the session began.
    #[must_use]
    pub fn has_begun(&self) -> bool {
        self.last.is_some()
    }

    /// Whether `snapshot` has another text than the last commit, or the caret elsewhere in it.
    #[must_use]
    pub fn is_other_text(&self, snapshot: &Snapshot) -> bool {
        fn text(it: &Snapshot) -> (Option<&str>, i32, i32) {
            (it.surrounding.as_deref(), it.cursor, it.anchor)
        }
        self.last
            .as_ref()
            .is_some_and(|last| text(last) != text(snapshot))
    }

    /// Whether `snapshot` is news that may wait until the input method is quiet: that the caret is
    /// seen elsewhere, and nothing else. Not the first place of a field that had none yet: the
    /// words are to be there from the start.
    #[must_use]
    pub fn may_wait(&self, snapshot: &Snapshot) -> bool {
        self.last.as_ref().is_some_and(|last| {
            let was = last.cursor_rect;
            let is_same_text = Snapshot {
                cursor_rect: was,
                ..snapshot.clone()
            } == *last;
            is_same_text && was != snapshot.cursor_rect && was != (0, 0, 0, 0)
        })
    }

    /// Forget the last commit, so the next staged snapshot is always sent.
    /// Used on `enable`: the relay treats enable as fresh state.
    pub fn reset(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ContentHint, ContentPurpose, MOST_SENT, PendingState, Said, Snapshot, apply_commit_string,
        apply_delete_surrounding, sendable,
    };

    fn snapshot(surrounding: &str) -> Snapshot {
        Snapshot {
            surrounding: Some(surrounding.to_owned()),
            cursor: surrounding.len() as i32,
            anchor: surrounding.len() as i32,
            hint: 0,
            purpose: 0,
            cursor_rect: (0, 0, 0, 0),
        }
    }

    // Mutation checks: let the first place wait as any other; let another caret in the text wait.
    #[test]
    fn only_a_place_after_the_first_may_wait() {
        let mut pending = PendingState::new();
        let at = |y: i32| Snapshot {
            cursor_rect: (10, y, 1, 16),
            ..snapshot("ab")
        };
        assert!(!pending.may_wait(&at(20)), "nothing is told yet");
        pending.stage(snapshot("ab"));
        pending.take_commit().expect("a change");
        assert!(!pending.may_wait(&at(20)), "it is at no place yet");
        pending.stage(at(20));
        pending.take_commit().expect("a change");
        assert!(!pending.may_wait(&at(20)), "it is there");
        assert!(pending.may_wait(&at(40)));
        let (cursor, anchor) = (
            Snapshot {
                cursor: 1,
                ..at(40)
            },
            Snapshot {
                anchor: 0,
                ..at(40)
            },
        );
        assert!(!pending.may_wait(&cursor), "what is deleted is there");
        assert!(!pending.may_wait(&anchor), "what is written replaces that");
        assert!(!pending.may_wait(&Snapshot {
            cursor_rect: (10, 40, 1, 16),
            ..snapshot("b")
        }));
    }

    #[test]
    fn a_commit_string_replaces_the_selection_and_advances_the_cursor() {
        // mutation: splice at the cursor instead of the selection and the
        // selected text survives alongside the insertion.
        let (buffer, cursor) = apply_commit_string("hello world", 5, Some(11), "there");
        assert_eq!(buffer, "hellothere");
        assert_eq!(cursor, 10);
    }

    #[test]
    fn a_commit_string_with_no_selection_inserts_at_a_mid_cjk_cursor() {
        // mutation: use `cursor + 1` and the insertion lands inside the next
        // codepoint's bytes.
        let buffer = "あいう";
        let (out, cursor) = apply_commit_string(buffer, 6, None, "え");
        assert_eq!(out, "あいえう");
        assert_eq!(cursor, 9);
    }

    #[test]
    fn a_commit_string_clamps_a_mid_codepoint_cursor_to_a_boundary() {
        // mutation: skip `clamp_to_boundary` and the splice panics on
        // `&buffer[..start]` with a non-boundary index.
        let buffer = "a\u{1F600}c";
        let (out, cursor) = apply_commit_string(buffer, 3, None, "z");
        assert_eq!(out, "az\u{1F600}c");
        assert_eq!(cursor, 2);
    }

    #[test]
    fn delete_surrounding_removes_whole_characters_only() {
        // mutation: slice at the raw byte offsets and this panics on the
        // emoji; mutation: walk the end *up* and this eats the trailing 'c'.
        let buffer = "a\u{1F600}c";
        let (out, cursor) = super::apply_delete_surrounding(buffer, 5, 4, 0);
        assert_eq!(out, "ac");
        assert_eq!(cursor, 1);
    }

    #[test]
    fn delete_surrounding_clamps_past_both_ends() {
        // mutation: drop the `.min` clamps and the subtraction underflows /
        // the end slice reads past the buffer.
        let (out, cursor) = super::apply_delete_surrounding("ab", 1, 99, 99);
        assert_eq!(out, "");
        assert_eq!(cursor, 0);
    }

    #[test]
    fn an_unchanged_snapshot_is_never_recommitted() {
        // mutation: always return the staged snapshot and the second commit
        // is `Some`, re-sending identical surrounding text on every keystroke.
        let mut pending = PendingState::new();
        pending.stage(snapshot("hi"));
        assert!(pending.take_commit().is_some());
        pending.stage(snapshot("hi"));
        assert_eq!(
            pending.take_commit(),
            None,
            "identical state must not recommit"
        );
        pending.stage(snapshot("hi!"));
        assert!(pending.take_commit().is_some(), "changed state must commit");
    }

    #[test]
    fn reset_forces_the_next_snapshot_through() {
        // mutation: drop `reset`'s body and enable carries a stale diff.
        let mut pending = PendingState::new();
        pending.stage(snapshot("hi"));
        assert!(pending.take_commit().is_some());
        pending.reset();
        pending.stage(snapshot("hi"));
        assert!(
            pending.take_commit().is_some(),
            "post-enable state always sends"
        );
    }

    #[test]
    fn content_enums_carry_the_protocol_wire_values() {
        // mutation: renumber any variant and the IME offers the wrong layout.
        assert_eq!(ContentPurpose::Normal.wire(), 0);
        assert_eq!(ContentPurpose::Password.wire(), 8);
        assert_eq!(ContentPurpose::Terminal.wire(), 13);
        assert_eq!(ContentHint::NONE.wire(), 0);
        assert_eq!(ContentHint::HIDDEN_TEXT.wire(), 0x40);
        assert_eq!(ContentHint::SENSITIVE_DATA.wire(), 0x80);
        assert_eq!(ContentHint::MULTILINE.wire(), 0x200);
    }

    /// What is to go goes before what comes is there, and what is composed is after that.
    // Mutation checks: the order it was said in; keep what was composed; say it again.
    #[test]
    fn what_an_ime_says_is_done_in_order() {
        use crate::window::InputEvent::{ImeCommit, ImeDelete, ImePreedit};
        let mut said = Said {
            preedit: Some(("c".into(), 0, 1)),
            commit: Some("b".into()),
            delete: (3, 0),
            ..Said::default()
        };
        let all: Vec<_> = said.done().collect();
        let [
            ImeDelete {
                before: 3,
                after: 0,
            },
            ImeCommit(put),
            ImePreedit { text, .. },
        ] = all.as_slice()
        else {
            panic!("{all:?}");
        };
        assert_eq!((&**put, &**text), ("b", "c"));
        let next: Vec<_> = said.done().collect();
        assert!(
            matches!(next.as_slice(), [ImePreedit { text, .. }] if text.is_empty()),
            "{next:?}"
        );
        assert_eq!(said.done().count(), 0);
    }

    /// Of a long text the part around the caret is sent, in whole characters, and all of a short
    /// one. What is done to it is done to the text at the same place.
    // Mutation checks: send all; cut anywhere; leave the offsets as they are in the text; the
    // caret at the edge; do not hold on to the anchor.
    #[test]
    fn a_part_of_a_long_text_is_sent() {
        for (unit, length) in [
            ("a", 3999),
            ("a", 4000),
            ("a", 4001),
            ("a", 4095),
            ("a", 4096),
            ("ö", 4096),
            ("€", 4095),
            ("🍵", 4096),
            ("a€", 60_000),
            ("🍵ö€a", 60_000),
        ] {
            let text = unit.repeat(length / unit.len());
            let whole = |at: usize| crate::widgets::edit::clamp_to_boundary(&text, at);
            let end = text.len();
            for (cursor, anchor) in [
                (0, 0),
                (end, end),
                (end / 2, end / 2),
                (end / 2, end / 2 + 1500),
                (end / 2 + 3990, end / 2),
                (1, 0),
                (end, 0),
                (0, end),
                (end - 7, end),
            ] {
                let (cursor, anchor) = (whole(cursor), whole(anchor));
                let (hint, purpose) = (ContentHint::NONE, ContentPurpose::Normal);
                let sent = Snapshot::new(&text, cursor, Some(anchor), hint, purpose, (0, 0, 0, 0));
                let (part, at, to) = (
                    sent.surrounding.as_ref().expect("a text"),
                    sent.cursor as usize,
                    sent.anchor as usize,
                );
                let case = format!(
                    "{unit} {length} {cursor} {anchor}: {at} {to} {}",
                    part.len()
                );
                assert!(part.len() <= MOST_SENT, "{case}");
                assert!(part.len() > MOST_SENT.min(end) - 8, "{case}");
                // Where it begins in the text.
                let start = cursor - at;
                assert_eq!(
                    text.get(start..start + part.len()),
                    Some(part.as_str()),
                    "{case}"
                );
                assert_eq!(
                    start + to,
                    anchor.clamp(start, start + part.len()),
                    "{case}"
                );
                if cursor.abs_diff(anchor) <= MOST_SENT - 8 {
                    assert_eq!(start + to, anchor, "{case}");
                }
                // There is something on both sides, as far as there is.
                assert!(at >= cursor.min(1), "{case}");
                assert!(part.len() - at >= (end - cursor).min(1), "{case}");
                let (before, after) = (at.min(9) as u32, (part.len() - at).min(5) as u32);
                let (whole, now) = apply_delete_surrounding(&text, cursor, before, after);
                let (cut, here) = apply_delete_surrounding(part, at, before, after);
                assert_eq!(
                    whole,
                    format!("{}{cut}{}", &text[..start], &text[start + part.len()..])
                );
                assert_eq!(now, start + here);
            }
        }
        assert_eq!(sendable("a\0b"), "a b");
        assert_eq!(sendable(&"€".repeat(2000)).len(), 3999);
    }
}
