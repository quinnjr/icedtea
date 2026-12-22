//! The `org.freedesktop.Notifications` / `org.icedtea.Notifications` IPC
//! vocabulary shared by the `icedtea-notifications` daemon (which serves both
//! interfaces) and the shell's popups (which render the icedtea one).
//!
//! Everything in a [`Notification`] but its [`NotificationKey`] was picked by
//! some app, so this is also where the most of each is fixed: the constants
//! below, which [`Notification::bound`] holds one to. (The whole budget, with
//! what is not on the wire, is a table in the B3 popup spec.)

use serde::{Deserialize, Serialize};
use zvariant::Type;

use crate::Pixels;

/// Well-known bus name the notification daemon claims — the standard
/// freedesktop name, required verbatim since every sender looks it up.
pub const NOTIF_BUS_NAME: &str = "org.freedesktop.Notifications";
/// Object path both interfaces are served at.
pub const NOTIF_PATH: &str = "/org/freedesktop/Notifications";

/// The most notifications live at once, and the most closed ones remembered.
pub const MAX_NOTIFICATIONS: usize = 200;
/// The longest one-line string: an app's name, a summary, a category, an
/// action's label. This and the limits below are in bytes.
pub const MAX_LINE: usize = 1024;
/// The longest body, markup and all.
pub const MAX_BODY: usize = 16 * 1024;
/// The most actions, but for a `default` one past them.
pub const MAX_ACTIONS: usize = 16;
/// The longest action key. A key goes back to the app verbatim, so an action
/// with a longer one is dropped rather than cut.
pub const MAX_ACTION_KEY: usize = 1024;
/// The most names an icon goes by (`image-path`, `image_path`, `app_icon`),
/// and the longest: past what the kernel takes for a path, it names nothing.
pub const MAX_ICON_NAMES: usize = 3;
pub const MAX_ICON_NAME: usize = 4096;
/// The longest side of an image: a card's icon (20 px) on an output of the
/// largest scale, and to spare.
pub const MAX_ICON_SIDE: u32 = 128;

/// The most one [`Notification`] takes in a message. The last term is its
/// numbers, and the length, terminator and padding of every string.
pub const MAX_NOTIFICATION_BYTES: usize = 3 * MAX_LINE
    + MAX_BODY
    + (MAX_ACTIONS + 1) * (MAX_ACTION_KEY + MAX_LINE)
    + MAX_ICON_NAMES * MAX_ICON_NAME
    + (MAX_ICON_SIDE * MAX_ICON_SIDE * 4) as usize
    + 1024;

/// The longest reply (`GetHistory`: every live notification and every closed
/// one) is well within what D-Bus carries in one message, 128 MiB.
const _: () = assert!(2 * MAX_NOTIFICATIONS * MAX_NOTIFICATION_BYTES < 64 * 1024 * 1024);

/// The action key the notification spec reserves for "the notification
/// itself was clicked".
pub const DEFAULT_ACTION: &str = "default";

/// Which notification: the only thing that says so, in the daemon, on the
/// wire and in the shell.
///
/// An id alone does not. An app may notify again under the same id, and a
/// daemon that restarted may give it to another app altogether. The standard
/// interface has nothing but the id; the daemon looks up which notification
/// has it now, once, as a call comes in.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Type,
)]
pub struct NotificationKey {
    /// The daemon process that gave it out, at random.
    pub instance: u64,
    /// Counts the `Notify` calls of that daemon: of two notifications, the
    /// one with the higher number was sent later, whatever the clock says.
    pub seq: u64,
    /// The id of the standard interface (`Notify`'s reply, `replaces_id`,
    /// `CloseNotification`, `NotificationClosed`, `ActionInvoked`).
    pub id: u32,
}

/// A key names one version of a card, and a card can have many: an app that
/// notifies again under the same id updates the card it has there. These two
/// are the only comparisons of versions there are, for the daemon and the shell
/// alike; which event goes by the card and which by its version is a table in
/// the B3 popup spec ("A card and its versions").
impl NotificationKey {
    /// Whether this is a version of the card that is at `now`, and whose
    /// unbroken run of versions from one app began with number `since`.
    #[must_use]
    pub fn is_version_of(self, since: u64, now: NotificationKey) -> bool {
        now.covers(self) && since <= self.seq
    }

    /// Whether word of this version is also word of `other`: that has the same
    /// id of the same daemon, and was sent no later.
    #[must_use]
    pub fn covers(self, other: NotificationKey) -> bool {
        (self.instance, self.id) == (other.instance, other.id) && other.seq <= self.seq
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
pub enum CloseReason {
    Expired,
    Dismissed,
    ClosedByRequest,
    Undefined,
}

/// What to show for a notification, in the order to try it: each of the names,
/// then the pixels, then nothing. A name is a file's path, a `file://` URI, or
/// an icon theme's; only who draws it can tell whether it is any good.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Icon {
    pub names: Vec<String>,
    pub pixels: Option<Pixels>,
}

impl Icon {
    #[must_use]
    pub fn named(name: &str) -> Self {
        Icon {
            names: vec![name.to_owned()],
            pixels: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct NotificationAction {
    pub key: String,
    pub label: String,
}

/// A stored notification as it crosses `org.icedtea.Notifications`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Notification {
    pub key: NotificationKey,
    pub app_name: String,
    pub icon: Icon,
    pub summary: String,
    pub body: String,
    pub actions: Vec<NotificationAction>,
    pub urgency: Urgency,
    pub category: Option<String>,
    pub resident: bool,
    pub transient: bool,
    /// When it was sent, by the clock on the wall: to read, not to compare
    /// ([`NotificationKey::seq`] is for that).
    pub created_at_ms: u64,
    pub expire_at_ms: Option<u64>,
    pub suppressed: bool,
}

impl Notification {
    /// Cut it down to the limits above. Whoever takes one in does this: the
    /// daemon from an app, the shell from whatever owns the daemon's name.
    pub fn bound(&mut self) {
        cut(&mut self.app_name, MAX_LINE);
        cut(&mut self.summary, MAX_LINE);
        if let Some(category) = &mut self.category {
            cut(category, MAX_LINE);
        }
        cut_markup(&mut self.body, MAX_BODY);
        self.actions.retain(|a| a.key.len() <= MAX_ACTION_KEY);
        // The default action is the card's own click, wherever it is listed.
        let default = self.actions.iter().position(|a| a.key == DEFAULT_ACTION);
        if let Some(at) = default.filter(|at| *at >= MAX_ACTIONS) {
            self.actions.swap(MAX_ACTIONS, at);
            self.actions.truncate(MAX_ACTIONS + 1);
        } else {
            self.actions.truncate(MAX_ACTIONS);
        }
        self.actions.shrink_to_fit();
        for action in &mut self.actions {
            cut(&mut action.label, MAX_LINE);
        }
        let names = &mut self.icon.names;
        names.retain(|name| !name.is_empty() && name.len() <= MAX_ICON_NAME);
        names.truncate(MAX_ICON_NAMES);
        names.shrink_to_fit();
        self.icon.pixels = self
            .icon
            .pixels
            .take()
            .and_then(|pixels| pixels.fit(MAX_ICON_SIDE));
    }
}

/// Keep at most `max` bytes of `s`, in whole characters.
fn cut(s: &mut String, max: usize) {
    if s.len() > max {
        s.truncate(s.floor_char_boundary(max));
        s.shrink_to_fit();
    }
}

/// [`cut`], but never inside a tag or an entity: half of one would show as
/// text. (A `<` that no name follows starts none.)
fn cut_markup(s: &mut String, max: usize) {
    /// The longest entity's inside: `#x10FFFF`, and some zeros to spare.
    const MAX_ENTITY: usize = 10;
    if s.len() <= max {
        return;
    }
    let kept = &s[..s.floor_char_boundary(max)];
    let past_the_cut = |end: usize| end >= kept.len();
    let tag = kept.rfind('<').filter(|tag| {
        let inside = &s[tag + 1..];
        inside.starts_with(|c: char| c == '/' || c.is_ascii_alphabetic())
            && tag_end(inside).is_some_and(|end| past_the_cut(tag + 1 + end))
    });
    let entity = kept.rfind('&').filter(|entity| {
        let inside = s[entity + 1..].bytes().take(MAX_ENTITY + 1);
        let name = inside.take_while(|b| b.is_ascii_alphanumeric() || *b == b'#');
        let end = entity + 1 + name.count();
        s.as_bytes().get(end) == Some(&b';') && past_the_cut(end)
    });
    let whole = tag.into_iter().chain(entity).min();
    cut(s, whole.unwrap_or(max));
}

/// Where the `>` is that ends the tag `inside` is the rest of: one in a quoted
/// value does not. There is no `<` in a tag, quoted or not, so looking for the
/// end of each never reads the same text twice.
#[must_use]
pub fn tag_end(inside: &str) -> Option<usize> {
    let mut quote = None;
    let mut value = false;
    for (at, byte) in inside.bytes().enumerate() {
        match byte {
            b'<' => return None,
            b'>' if quote.is_none() => return Some(at),
            b'"' | b'\'' if quote == Some(byte) => quote = None,
            b'"' | b'\'' if quote.is_none() && value => quote = Some(byte),
            _ => {}
        }
        value = byte == b'=' || (value && byte.is_ascii_whitespace());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use zvariant::{LE, serialized::Context, to_bytes};

    /// Mutation check: leave out any part of either comparison, or turn it
    /// round.
    #[test]
    fn a_version_is_of_a_card_from_its_first_to_its_last() {
        let key = |instance, seq, id| NotificationKey { instance, seq, id };
        let now = key(1, 7, 3);
        let run: Vec<u64> = (0..10)
            .filter(|seq| key(1, *seq, 3).is_version_of(5, now))
            .collect();
        assert_eq!(run, [5, 6, 7]);
        let covered: Vec<u64> = (0..10).filter(|seq| now.covers(key(1, *seq, 3))).collect();
        assert_eq!(covered, (0..8).collect::<Vec<_>>());
        for other in [key(2, 6, 3), key(1, 6, 4)] {
            assert!(!other.is_version_of(5, now) && !now.covers(other));
        }
    }

    #[test]
    fn notification_wire_signature_is_locked() {
        // Pin what the derives emit so a field reorder or a type change breaks
        // the daemon<->shell ABI here rather than silently at runtime.
        // (`option-as-array` renders `Option<T>` as `aT`.) (ttu)(key)
        // s(app_name) (asa(uuay))(icon) s(summary) s(body) a(ss)(actions)
        // u(urgency) as(category) b(resident) b(transient) t(created_at_ms)
        // at(expire_at_ms) b(suppressed)
        assert_eq!(
            Notification::SIGNATURE.to_string(),
            "((ttu)s(asa(uuay))ssa(ss)uasbbtatb)"
        );
    }

    /// One with `n` bytes (or things) of everything.
    fn filled(n: usize) -> Notification {
        let long = "x".repeat(n);
        let action = |key: String| NotificationAction {
            key,
            label: long.clone(),
        };
        let mut actions = vec![action(long.clone())];
        actions.extend(
            (0..n.min(100)).map(|i| action(format!("{i:0>width$}", width = MAX_ACTION_KEY))),
        );
        actions.push(action(DEFAULT_ACTION.into()));
        let side = u32::try_from(n.min(300)).expect("small");
        let mut names = vec![long.clone(), String::new()];
        names.extend(vec!["n".repeat(MAX_ICON_NAME); n.min(10)]);
        Notification {
            key: NotificationKey::default(),
            app_name: long.clone(),
            icon: Icon {
                names,
                pixels: Pixels::new(side, side, vec![0x55; (side * side * 4) as usize]),
            },
            summary: long.clone(),
            body: long.clone(),
            actions,
            urgency: Urgency::Critical,
            category: Some(long),
            resident: true,
            transient: true,
            created_at_ms: u64::MAX,
            expire_at_ms: Some(u64::MAX),
            suppressed: true,
        }
    }

    /// Mutation check: drop any line of `bound`, or the last term of
    /// `MAX_NOTIFICATION_BYTES`.
    #[test]
    fn a_bounded_notification_is_within_every_limit_and_the_message_budget() {
        let mut n = filled(100_000);
        n.bound();
        assert_eq!(n.app_name.len(), MAX_LINE);
        assert_eq!(n.summary.len(), MAX_LINE);
        assert_eq!(n.category.as_ref().map(String::len), Some(MAX_LINE));
        assert_eq!(n.body.len(), MAX_BODY);
        assert_eq!(
            n.icon.names,
            vec!["n".repeat(MAX_ICON_NAME); MAX_ICON_NAMES]
        );
        let pixels = n.icon.pixels.as_ref().expect("scaled, not dropped");
        assert_eq!((pixels.width(), pixels.height()), (128, 128));
        assert_eq!(n.actions.len(), MAX_ACTIONS + 1);
        assert_eq!(n.actions[MAX_ACTIONS].key, DEFAULT_ACTION);
        assert!(n.actions.iter().all(|a| a.label.len() == MAX_LINE));
        assert!(n.actions[0].key.starts_with("00"), "the longest key went");
        let size = |n: &Notification| {
            let context = Context::new_dbus(LE, 0);
            to_bytes(context, n).expect("serializes").len()
        };
        let most = size(&n);
        assert!(most <= MAX_NOTIFICATION_BYTES, "{most}");
        assert!(most > MAX_NOTIFICATION_BYTES - 2048, "the budget is tight");
        // An ordinary one is untouched.
        let mut small = filled(3);
        small.icon.names.retain(|name| !name.is_empty());
        small.icon.names.truncate(MAX_ICON_NAMES);
        let before = small.clone();
        small.bound();
        assert_eq!(small, before);
    }

    #[test]
    fn a_cut_falls_between_characters_and_outside_tags_and_entities() {
        let mut line = "é".repeat(MAX_LINE);
        cut(&mut line, 5);
        assert_eq!(line, "éé");
        for (body, kept) in [
            ("ab <a href='x'>c</a>", "ab "),
            ("5 < 7 and 9 > 8", "5 < 7 and "),
            ("a <b then and more", "a <b then "),
            ("<b>a</b> then more", "<b>a</b> t"),
            // A `>` in a value ends no tag, and one in the text no value.
            ("a <a b='>x'>c</a>", "a "),
            ("a <b>it's> so", "a <b>it's>"),
            ("ab &amp; c &lt; d", "ab &amp; c"),
            ("a <b> &amp;c</b>", "a <b> "),
            ("a <b> &#x1f600; c", "a <b> "),
            ("a <b> &amp", "a <b> &amp"),
            ("a <b> &amp and so on", "a <b> &amp"),
            ("a <b> &abcdefghijkl; c", "a <b> &abc"),
        ] {
            let mut body = body.to_owned();
            cut_markup(&mut body, 10);
            assert_eq!(body, kept);
        }
    }
}
