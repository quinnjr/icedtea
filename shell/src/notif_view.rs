//! The notification popup surface (B3 Task 2): the daemon's live cards as a
//! top-right stack.
//!
//! One `Layer::Top` surface for the whole session, anchored top-right with no
//! exclusive zone and no keyboard, so it never pushes or steals from a window.
//! It stays mapped and paints transparent wherever there is no card; the
//! frame hook ([`frame_hook`]) shrinks its input region to the stack, so the
//! empty part passes clicks through to whatever is beneath.
//!
//! The daemon is the source of truth: cards arrive from the
//! [`notif_client`](crate::notif_client) as [`NotifUpdate`]s, and the
//! daemon alone expires and closes notifications. The only thing the stack
//! decides for itself is when a *popup* has been up long enough: its timer
//! retires the popup, and the notification stays live (and in the center)
//! until the daemon expires it or the user dismisses it.
//!
//! # Staying true to the daemon
//!
//! A surface shows the daemon's cards, or knows that it may not. One thread,
//! the [`Forwarder`], keeps account of which, and does all the reading:
//!
//! ```text
//!   DOWN ──Up──▶ UNSEEDED ──a snapshot read──▶ SEEDED ──a signal──▶ (applied)
//!    ▲            │  ▲  ▲                        │
//!    │            └──┘  └────────────────────────┤ Up, Stale, a card that
//!    │   the read failed: again, after           │ could not be read, or
//!    │   a growing pause                         │ another surface
//!    └──────────────────── Down ─────────────────┘
//! ```
//!
//! - **Down:** no daemon can be reached. Nothing is read; the link
//!   ([`BusLink`](crate::bus_link::BusLink)) says `Up` as soon as one can. One
//!   that turns out to be another program's, without our interface, is as good
//!   as none.
//! - **Unseeded:** the surface may be missing something. Whatever happens
//!   next, a signal or the pause running out, a [`Snapshot`] is read. Signals
//!   themselves are not passed on: the snapshot is read after them and has
//!   what they say in it.
//! - **Seeded:** each signal is passed on as it comes. One about a change
//!   the snapshot already had changes nothing ([`Card::succeed`]).
//!
//! A snapshot is the daemon's state as of one moment and reaches the surface
//! as one message ([`NotifMsg::Seed`]). A surface that has had none yet
//! ([`NotifView::seeded`]) decides nothing: it lets go of no hold that its
//! predecessor left, and forgets no card. With the first, and each one after,
//! the holds it wants are compared with those the daemon says it has.
//!
//! So whatever is lost on the way, a signal, a reply or a command, one
//! snapshot puts right; and one is read again and again until it arrives. A
//! forwarder that has fallen far behind ([`MAX_WAITING`]) uses that: it skips
//! what is waiting and reads a snapshot instead.
//!
//! # Clicks
//!
//! A click is on a card as the user saw it, and the daemon it came from may be
//! gone by the time the click is made, or its call sent. What becomes of it:
//!
//! | The daemon is                          | an action, or the card with one     | ×, or a card without a default action |
//! |----------------------------------------|-------------------------------------|---------------------------------------|
//! | there, and does it                     | the card goes (a resident one stays)| the card goes                         |
//! | there, and the card no longer has that action | the card comes back, as it is now | (it always can)                  |
//! | there, and has another card under the id | that one shows                    | the same                              |
//! | there, and refuses or never answers    | the card comes back                 | gone; told again at the next seed     |
//! | not known to be gone yet               | the card comes back, as below       | gone; told again at the next seed     |
//! | known to be gone ([`NotifMsg::Offline`])| nothing: the buttons are insensitive | × puts it away, as above           |
//! | gone for [`GONE_AFTER`]                | (every card has left the screen)    | (the same)                            |
//! | another one of ours (it restarted)     | nothing: it has no such notification; the seed takes the card away | the same |
//! | another program                        | the card comes back, then every card goes | gone                            |
//! | behind on 512 commands                 | the card comes back                 | gone; told again at the next seed     |
//!
//! So no click starts a daemon ([`BusLink`](crate::bus_link::BusLink) calls
//! whoever is there, never a mere name), and an action the user chose is
//! carried out or the card is there again to choose from
//! ([`NotifUpdate::ActionLost`]). It never turns into a dismissal, which would
//! tell the app that the user wanted nothing of it.
//!
//! The app may update the card meanwhile. Which of all this goes by the card, and
//! which by the one version of it, is a table in the B3 popup spec ("A card and
//! its versions"); the comparisons themselves are
//! [`NotificationKey::is_version_of`] and [`NotificationKey::covers`]. In short:
//! a click names the version it was made on, the daemon applies it to the card as
//! that is by then, and answers with the last version of a card that is gone.
//! Until then the card stays away, whatever its app sends.
//!
//! # Presses
//!
//! A click is a press and a release, and an app may update its card between
//! the two, several times a second. One rule says what comes of it: *a press is
//! on a part of a card, and counts at the release if that part is still there
//! and still says the same*. The click then goes to the notification as it is
//! by then.
//!
//! | Pressed   | It counts, after any number of updates, if                       |
//! |-----------|------------------------------------------------------------------|
//! | ×         | the card is there                                                |
//! | an action | one with that key and that label is there, wherever in the row   |
//! | the body  | its default action has the same key and label, or still none    |
//!
//! It is the same card while it has the id, the daemon and the app name it had:
//! any app may name any id in `replaces_id`, so another's card in its place is
//! one that nobody has pressed. A card that moved in the stack, as an updated
//! one does, is the same card, and a pointer that stayed where it was is still
//! on the button it pressed.
//!
//! # Icons
//!
//! An app can name several pictures for one card. The daemon passes on all of
//! them in order ([`Icon`](icedtea_contract::Icon)), and the
//! [`IconLoader`] finds the first that is any good. A card does not wait for
//! it: it is up at once, with its app's initial, and the picture takes that
//! one's place. Only cards on screen ask, for the scale of the output they are
//! on, so what a hidden card names is never opened.
//! One that was not ready in time is asked for again after a pause, twice.
//!
//! An icon belongs to every version in a row that names the same one
//! ([`Card::icon_key`]): an update neither starts it over nor outruns it.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::{
    DEFAULT_ACTION, MAX_NOTIFICATIONS, Notification, NotificationAction, NotificationKey, Urgency,
};
use icedtea_ui::icons::Palette;
use icedtea_ui::icons::helper::Helper;
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::scale::Scale;
use icedtea_ui::text::{
    Ellipsize, MarkupRuns, MarkupSpan, WrapMode, decode_entity, markup_attributes, read_tag,
};
use icedtea_ui::view::builders::{BoxExt as _, LabelExt as _, box_, button, button_from, label};
use icedtea_ui::view::{App, Cmd, Inbox, InboxSender, View};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::widgets::picture::{DecodedPicture, picture_sized};
use icedtea_ui::window::{LayerSpec, Role, SurfaceSpec, Window};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::bus_link::next_pause;
use crate::notif_client::{Card, NotifModel, NotifUpdate, NotifierCommands, ReadError, Snapshot};
use crate::notif_icons::{ICON_SIZE, IconJob, IconLoader, LoadedIcon, MAX_SCALE, from_pixels};
use crate::style::Look;

/// The size the surface asks for. The width is the stack's; the height fits
/// [`MAX_SHOWN`] usual cards, or three as tall as a card gets
/// (`the_tallest_cards_are_whole` in `notif_popups.rs` measures them). Where
/// it is empty it is transparent and takes no input. On an output with less
/// room than that the compositor makes it lower.
pub const SURFACE_SIZE: (u32, u32) = (380, 640);

/// The most cards on screen at once, newest first, and only as many as fit
/// ([`NotifView::fitting`]). The rest wait their turn (and their timers wait
/// with them, so none expires unseen).
pub const MAX_SHOWN: usize = 4;

/// Most action buttons a card shows (GNOME shows three): the app picks how
/// many it sends, and the row has one card's width for all of them.
pub const MAX_ACTIONS: usize = 3;

/// The gap between two cards, in px.
pub const CARD_GAP: i32 = 8;

/// The gap between the stack and the output's top and right edges.
pub const EDGE_MARGIN: i32 = 8;

/// The longest summary or app name a card shapes. Every string on a card
/// comes from another process: unbounded and possibly hostile, as with the
/// panel's window titles (see `panel::clamp_label`).
const MAX_LINE_CHARS: usize = 256;

/// The most lines a card's summary and body take; longer text ends in an
/// ellipsis. They bound a card's height, so that one never takes the whole
/// stack.
const SUMMARY_LINES: i32 = 2;
const BODY_LINES: i32 = 4;

/// The longest body a card shapes. A card shows [`BODY_LINES`] lines of it
/// (about 200 characters at the stack's width), and wrapping re-shapes each
/// line's growing prefix, so every character past what can show is layout
/// work on the stack's thread for nothing: twice the visible amount is kept,
/// enough for the ellipsis to fall where the text really continues.
const MAX_BODY_CHARS: usize = 400;

/// How long the pointer must be off a card before it counts as gone. Moving
/// from one part of a card to another is a leave and an enter, and must
/// neither let go of the card's hold for a moment, nor take away one that
/// only the pointer keeps up (the daemon expired it, or newer ones pushed it
/// past its app's cap).
const LINGER: Duration = Duration::from_millis(150);

/// How long the daemon may be gone before its cards leave the screen. A restart
/// takes less, and the same cards are then still there or not. Without it they
/// say what no one answers for any more, a critical one for ever.
pub const GONE_AFTER: Duration = Duration::from_secs(5);

/// The surface: top-right, above windows, no exclusive zone (an overlay never
/// pushes windows around) and no keyboard (a card is dismissed with the
/// pointer, so it can never take a key meant for the focused window).
#[must_use]
pub fn spec() -> SurfaceSpec {
    SurfaceSpec {
        role: Role::Layer(LayerSpec {
            layer: zwlr_layer_shell_v1::Layer::Top,
            anchor: zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Right,
            margin: [EDGE_MARGIN, EDGE_MARGIN, 0, 0],
            exclusive_zone: 0,
            keyboard: zwlr_layer_surface_v1::KeyboardInteractivity::None,
        }),
        size: SURFACE_SIZE,
        // A layer surface has no `namespace` field: `title` is the namespace.
        title: "icedtea-notifications".to_string(),
        app_id: "org.icedtea.Notifications".to_string(),
    }
}

/// How long a card's popup stays up, by urgency (low 5 s, normal 8 s). A
/// critical card has no popup timeout: it stays until it is dismissed or the
/// daemon closes it. The clock restarts whenever the pointer leaves the card.
#[must_use]
pub fn timeout_for(urgency: Urgency) -> Option<Duration> {
    match urgency {
        Urgency::Low => Some(Duration::from_secs(5)),
        Urgency::Critical => None,
        // `Urgency` may grow; anything new times out like a normal card.
        _ => Some(Duration::from_secs(8)),
    }
}

/// Icons are drawn for no larger one than that.
const MOST: Scale = Scale::from_120ths(120 * MAX_SCALE);

/// What the forwarder, the timers and the widgets tell the stack.
///
/// Whatever is about a notification has its key: a click may come in after
/// another took its place, and must not count for that one. The rest is about
/// the card's node, which goes by the id alone and outlives a replacement.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum NotifMsg {
    /// The daemon's whole state: a cold start, a reconnect, a surface
    /// reopening, or anything else that may have left the stack behind.
    Seed(Arc<Snapshot>),
    /// The mode has changed: the sheet is the news, and the colour of the
    /// symbolic icons ([`crate::style`]).
    LookChanged,
    /// One card, new or replaced in place.
    Arrived(Arc<Notification>),
    /// The daemon closed a card.
    Closed(NotificationKey),
    /// The daemon closed a card because its deadline passed: it goes, unless
    /// the pointer is on it, and then once the pointer has left.
    DaemonExpired(NotificationKey),
    /// DND hid a card without closing it.
    Suppressed(NotificationKey),
    /// The daemon's do-not-disturb flag.
    Dnd(bool),
    /// The daemon is gone. Its cards can be read, and do nothing; the next
    /// seed ends that.
    Offline,
    /// It has been for [`GONE_AFTER`], or what is there now is no daemon of
    /// ours: its cards go.
    Gone,
    /// The action of this card that was clicked may have come to nothing.
    ActionLost(NotificationKey),
    /// What the last frame came out as.
    Laid(Laid),
    /// A card's icon is ready, or there is none to be had, or not yet.
    Icon(LoadedIcon),
    /// This card's icon was late, and may be asked for again.
    IconRested(NotificationKey),
    /// A card's popup timer ran out. `generation` tells a stale timer (one
    /// armed before the card was last hovered, replaced or moved off screen)
    /// from the live one.
    Expired { id: u32, generation: u64 },
    /// The pointer entered or left a card.
    Hover { id: u32, hovered: bool },
    /// The pointer left a card [`LINGER`] ago. `generation` tells whether it
    /// has been back since, as in `Expired`.
    Left { id: u32, generation: u64 },
    /// The card's close button was clicked: the user dismissed it.
    Dismiss(NotificationKey),
    /// The card's body (or a link in it) was clicked: its `default` action
    /// when it has one (the notification spec's "the notification was
    /// clicked"), otherwise a dismissal. With the action it had.
    Activate(NotificationKey, Option<NotificationAction>),
    /// One of the card's action buttons was clicked.
    Action(NotificationKey, NotificationAction),
}

/// What a frame came out as ([`frame_hook`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Laid {
    /// The scale of the output the surface is on.
    pub scale: Scale,
    /// The surface's height, which is the compositor's to say.
    pub room: f32,
    /// The height of each card on screen, by its id.
    pub cards: Vec<(u32, f32)>,
}

/// What a surface knows of the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Daemon {
    /// Nothing yet. The model is what the last surface left: it says which
    /// popups were seen and which cards are held, and nothing of what is live
    /// now.
    Unread,
    /// The model has its state.
    Here,
    /// The model has the state it had when it was lost.
    Away,
}

/// Takes the icons a surface wants, in place of the ones it wanted before; see
/// [`IconLoader::want`].
pub type WantIcons = Rc<dyn Fn(Vec<IconJob>)>;

/// The stack's state: the [`NotifModel`], which holds one record per card
/// (its popup's state, timer, hover and image), and what acts on it.
///
/// Nothing here blocks: cards arrive as they are shown, icons are loaded
/// elsewhere ([`NotifView::with_icons`]), and the commands it issues
/// ([`NotifierCommands::dismiss`], [`NotifierCommands::invoke_action`]) are
/// sent without waiting for a reply.
pub struct NotifView {
    pub stack: NotifModel,
    cmds: Rc<dyn NotifierCommands>,
    next_generation: u64,
    daemon: Daemon,
    /// The scale of the output the surface is on.
    scale: Scale,
    /// The surface's height.
    room: f32,
    /// How tall each card on the stack was when it was last on screen, by its
    /// id. An updated one is taken to be as tall as it was until it is drawn.
    heights: BTreeMap<u32, f32>,
    icons: Option<WantIcons>,
    /// The icons last asked for that have not come, by card and scale.
    wanted: Vec<(NotificationKey, Scale)>,
    /// Where the model goes when this surface ends ([`Kept`]).
    kept: Option<Kept>,
    /// How long a card's popup stays up, by urgency ([`timeout_for`]).
    timeout: fn(Urgency) -> Option<Duration>,
    /// What this surface looks like: its sheet and its icons go by this one, so that they change
    /// in the same frame.
    look: Look,
}

impl NotifView {
    #[must_use]
    pub fn new(cmds: Rc<dyn NotifierCommands>) -> Self {
        Self {
            stack: NotifModel::default(),
            cmds,
            next_generation: 0,
            daemon: Daemon::Unread,
            scale: Scale::ONE,
            room: SURFACE_SIZE.1 as f32,
            heights: BTreeMap::new(),
            icons: None,
            wanted: Vec::new(),
            kept: None,
            timeout: timeout_for,
            look: crate::style::look(),
        }
    }

    /// What a symbolic icon beside the text of a card is drawn in.
    fn text_palette(&self) -> Palette {
        Palette::for_color(crate::style::text_colour(&self.look))
    }

    /// Take over the model the last surface left in `kept`, and leave it
    /// there for the next one: a popup the user is done with must not come
    /// back because the compositor recycled the surface.
    #[must_use]
    pub fn with_kept(mut self, kept: Kept) -> Self {
        // A poisoned lock is a record lost, not a crash: at worst a popup
        // shows again.
        if let Ok(mut left) = kept.lock() {
            self.stack = std::mem::take(&mut *left);
        }
        self.kept = Some(kept);
        self
    }

    /// Have the icons that are files loaded by `icons`, which answers with
    /// [`NotifMsg::Icon`]s. Without it a card shows only pixels an app sent.
    #[must_use]
    pub fn with_icons(mut self, icons: WantIcons) -> Self {
        self.icons = Some(icons);
        self
    }

    /// Replace the popup timeout policy (by default [`timeout_for`]). A
    /// harness that drives cards by hand turns timeouts off, so a slow run
    /// never loses a card to its clock mid-test.
    #[must_use]
    pub fn with_timeouts(mut self, timeout: fn(Urgency) -> Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// How many cards are on screen: the newest ones that fit, whole, at most
    /// [`MAX_SHOWN`]. One that was never on screen is given a frame to say how
    /// tall it is. The newest is there whatever its height: it is cut off at
    /// the bottom, and its close button is at the top.
    fn fitting(&self) -> usize {
        let mut bottom = -(CARD_GAP as f32);
        let cards = self.stack.up().take(MAX_SHOWN).enumerate();
        cards
            .take_while(|(at, card)| {
                let height = self.heights.get(&card.n.key.id).copied();
                bottom += CARD_GAP as f32 + height.unwrap_or(0.0);
                *at == 0 || bottom <= self.room
            })
            .count()
    }

    /// Take in how the cards came out. What is known of one that waits is
    /// kept, or it would be tried again with every frame.
    fn laid(&mut self, laid: Laid) {
        self.scale = laid.scale.clamp(Scale::ONE, MOST);
        self.room = laid.room;
        self.heights
            .retain(|id, _| self.stack.card(*id).is_some_and(Card::is_up));
        self.heights.extend(laid.cards);
    }

    /// The cards on screen ([`NotifView::fitting`]).
    #[must_use]
    pub fn shown(&self) -> Vec<&Notification> {
        self.stack
            .up()
            .take(self.fitting())
            .map(|card| &card.n)
            .collect()
    }

    /// Arm a fresh timer for `id`, superseding any earlier one.
    fn arm(&mut self, id: u32) -> Cmd<NotifMsg> {
        let Some(card) = self.stack.card_mut(id) else {
            return Cmd::None;
        };
        let Some(after) = (self.timeout)(card.n.urgency) else {
            return Cmd::None;
        };
        self.next_generation += 1;
        let generation = self.next_generation;
        card.timer = Some(generation);
        Cmd::After(after, Rc::new(move || NotifMsg::Expired { id, generation }))
    }

    /// After a change to the stack: arm every card on screen that is neither
    /// timed nor hovered, stop the clocks of those off it, and have the
    /// daemon stop and start its own along with them.
    fn sync(&mut self) -> Cmd<NotifMsg> {
        self.sync_holds(None)
    }

    /// [`NotifView::sync`], with the holds the daemon says it has (see
    /// [`NotifModel::holds`]).
    fn sync_holds(&mut self, confirmed: Option<&[NotificationKey]>) -> Cmd<NotifMsg> {
        if self.daemon == Daemon::Unread {
            return Cmd::None;
        }
        let shown = self.fitting();
        self.stack.settle(shown);
        // One that is away holds nothing. What it held is settled with the
        // next seed.
        if self.daemon == Daemon::Here {
            for (key, hold) in self.stack.holds(shown, confirmed) {
                self.cmds.hold_expiry(key, hold);
            }
        }
        let due: Vec<u32> = self
            .stack
            .up()
            .take(shown)
            .filter(|card| card.timer.is_none() && !card.hovered)
            .map(|card| card.n.key.id)
            .collect();
        Cmd::Batch(due.into_iter().map(|id| self.arm(id)).collect())
    }

    /// Ask for the icons of the cards on screen that have yet to be drawn for
    /// this output, if those are not the ones asked for already. Pixels are
    /// scaled here and now, a few thousand at most.
    fn sync_icons(&mut self) {
        let (scale, shown) = (self.scale, self.fitting());
        let mut wanted = Vec::new();
        for card in self.stack.shown_mut(shown) {
            if !card.wants_icon(scale) {
                continue;
            }
            if card.n.icon.names.is_empty() || self.icons.is_none() {
                card.draw(scale, from_pixels(card.n.icon.pixels.clone(), scale));
            } else {
                wanted.push((card.icon_key(), scale));
            }
        }
        if wanted == self.wanted {
            return;
        }
        if let Some(icons) = &self.icons {
            let on_screen = self.stack.up().take(shown);
            let jobs = on_screen.filter(|card| wanted.contains(&(card.icon_key(), scale)));
            icons(
                jobs.map(|card| IconJob {
                    key: card.icon_key(),
                    scale,
                    app: card.n.app_name.clone(),
                    icon: card.n.icon.clone(),
                })
                .collect(),
            );
        }
        self.wanted = wanted;
    }
}

impl Drop for NotifView {
    fn drop(&mut self) {
        if let Some(icons) = &self.icons {
            icons(Vec::new());
        }
        let Some(mut kept) = self.kept.as_ref().and_then(|kept| kept.lock().ok()) else {
            return;
        };
        // No leave will come for a card under the pointer: let go of it now,
        // as there may be no next surface to do it.
        // (A surface never seeded has nothing of its own to let go of, and a
        // daemon that is away nothing to be told.)
        if self.daemon != Daemon::Unread {
            self.stack.pointer_gone();
            if self.daemon == Daemon::Here {
                for (key, hold) in self.stack.holds(self.fitting(), None) {
                    self.cmds.hold_expiry(key, hold);
                }
            }
            self.stack.surface_ended();
        }
        *kept = std::mem::take(&mut self.stack);
    }
}

pub fn update(m: &mut NotifView, msg: NotifMsg) -> Cmd<NotifMsg> {
    let cmd = apply(m, msg);
    m.sync_icons();
    cmd
}

fn apply(m: &mut NotifView, msg: NotifMsg) -> Cmd<NotifMsg> {
    if !counts(m, &msg) {
        return Cmd::None;
    }
    match msg {
        NotifMsg::Seed(seed) => {
            m.stack.seed(seed.dnd, seed.active.clone(), &seed.hidden);
            m.daemon = Daemon::Here;
            // Read before the daemon heard of these, or it never did; or one is
            // another card by now. Asking it again settles them all.
            for key in m.stack.dismissed() {
                m.cmds.dismiss(key);
            }
            m.sync_holds(Some(&seed.held))
        }
        NotifMsg::LookChanged => {
            m.look = crate::style::look();
            m.stack.recolour(&m.text_palette());
            Cmd::None
        }
        NotifMsg::Arrived(card) => {
            m.stack.apply_added(Arc::unwrap_or_clone(card));
            m.sync()
        }
        NotifMsg::Closed(key) => {
            m.stack.apply_closed(key);
            m.sync()
        }
        NotifMsg::DaemonExpired(key) => {
            m.stack.apply_expired(key);
            m.sync()
        }
        NotifMsg::Suppressed(key) => {
            m.stack.apply_suppressed(key);
            m.sync()
        }
        NotifMsg::Dnd(on) => {
            m.stack.set_dnd(on);
            m.sync()
        }
        NotifMsg::Offline => {
            if m.daemon == Daemon::Here {
                m.daemon = Daemon::Away;
            }
            Cmd::None
        }
        NotifMsg::Gone => {
            if m.daemon != Daemon::Unread {
                m.daemon = Daemon::Away;
                m.stack.surface_ended();
            }
            Cmd::None
        }
        NotifMsg::ActionLost(key) => {
            m.stack.action_lost(key);
            m.sync()
        }
        NotifMsg::Laid(laid) => {
            m.laid(laid);
            m.sync()
        }
        NotifMsg::Icon(LoadedIcon {
            key,
            scale,
            image,
            late,
        }) => {
            let mut pause = None;
            // One for another output is of no use by now.
            let card = m.stack.card_mut(key.id);
            let card = card.filter(|card| card.is_up() && card.has_icon_of(key));
            if let Some(card) = card.filter(|_| scale == m.scale) {
                if late {
                    pause = card.draw_late(scale, image);
                } else {
                    card.draw(scale, image);
                }
            }
            // Between surfaces the loader answers no one: whatever is still
            // missing is asked for again.
            m.wanted.retain(|asked| *asked != (key, scale));
            match pause {
                Some(pause) => Cmd::After(pause, Rc::new(move || NotifMsg::IconRested(key))),
                None => Cmd::None,
            }
        }
        NotifMsg::IconRested(key) => {
            let card = m.stack.card_mut(key.id);
            if let Some(card) = card.filter(|card| card.has_icon_of(key)) {
                card.rested();
            }
            Cmd::None
        }
        NotifMsg::Expired { id, generation } => {
            // A stale timer: the card was hovered, replaced, or left the
            // screen since.
            if m.stack.card(id).and_then(|card| card.timer) != Some(generation) {
                return Cmd::None;
            }
            // The popup's time is up, not the notification's: it leaves the
            // stack and stays live in the daemon (and the center).
            m.stack.put_away(id);
            m.sync()
        }
        NotifMsg::Hover { id, hovered } => {
            let Some(card) = m.stack.card_mut(id).filter(|card| card.is_up()) else {
                return Cmd::None;
            };
            if hovered {
                card.hovered = true;
                card.leaving = None;
                // Pausing is forgetting the timer: when it fires, its
                // generation no longer matches.
                card.timer = None;
                return m.sync();
            }
            if !card.hovered || card.leaving.is_some() {
                return Cmd::None;
            }
            // Still hovered, hold and all, until the leave has settled.
            m.next_generation += 1;
            let generation = m.next_generation;
            card.leaving = Some(generation);
            Cmd::After(LINGER, Rc::new(move || NotifMsg::Left { id, generation }))
        }
        NotifMsg::Left { id, generation } => {
            // The pointer came back, or the card went, in the meantime.
            if m.stack.card(id).and_then(|card| card.leaving) != Some(generation) {
                return Cmd::None;
            }
            m.stack.pointer_left(id);
            m.sync()
        }
        NotifMsg::Dismiss(key) | NotifMsg::Activate(key, _) | NotifMsg::Action(key, _)
            if m.stack.find(key).is_none_or(|card| !card.is_live()) =>
        {
            // No longer live: the click only puts it away, if it is there.
            if m.stack.find(key).is_some() {
                m.stack.put_away(key.id);
            }
            m.sync()
        }
        // Nobody to tell; see the table in the module's own doc.
        NotifMsg::Activate(..) | NotifMsg::Action(..) if m.daemon == Daemon::Away => Cmd::None,
        NotifMsg::Dismiss(key) => {
            if m.daemon == Daemon::Here {
                m.cmds.dismiss(key);
            }
            // The daemon confirms with a close; dropping the card now keeps
            // a click from feeling ignored while that round trip runs.
            m.stack.dismiss(key);
            m.sync()
        }
        NotifMsg::Activate(key, _) => {
            let (default, resident) = m.stack.find(key).map_or((None, false), |card| {
                (default_action(&card.n).cloned(), card.n.resident)
            });
            if let Some(action) = default {
                apply(m, NotifMsg::Action(key, action))
            } else if resident {
                // A resident card stays until its app removes it: a click
                // with nothing to invoke only puts its popup away.
                m.stack.put_away(key.id);
                m.sync()
            } else {
                apply(m, NotifMsg::Dismiss(key))
            }
        }
        NotifMsg::Action(key, action) => {
            let resident = m.stack.find(key).is_some_and(|card| card.n.resident);
            m.cmds.invoke_action(key, &action);
            // The daemon closes a non-resident card itself after its action
            // (reason: dismissed); drop it here without waiting for that.
            if !resident {
                m.stack.acted(key);
            }
            m.sync()
        }
    }
}

/// What a click on the card's body does, if the app has a say in it.
fn default_action(n: &Notification) -> Option<&NotificationAction> {
    n.actions.iter().find(|action| action.key == DEFAULT_ACTION)
}

/// Whether `msg` still counts, if it is a click, by the rule for a press in the
/// module's own doc. The card's nodes see to that rule while the button is down;
/// this is for an update that is dealt with in one go with the release, so
/// before there is a view of it.
fn counts(m: &mut NotifView, msg: &NotifMsg) -> bool {
    let (NotifMsg::Activate(key, _) | NotifMsg::Action(key, _)) = msg else {
        return true;
    };
    let Some(n) = m.stack.find(*key).map(|card| &card.n) else {
        return true;
    };
    n.key == *key
        || match msg {
            NotifMsg::Activate(_, action) => default_action(n) == action.as_ref(),
            NotifMsg::Action(_, action) => n.actions.contains(action),
            _ => true,
        }
}

#[must_use]
pub fn view(m: &NotifView) -> View<NotifMsg> {
    let answered = m.daemon != Daemon::Away;
    let cards = m.stack.up().take(m.fitting());
    let colours = m.text_palette();
    let stack = box_(
        Orientation::Vertical,
        cards
            .map(|up| card(up, answered, &colours))
            .collect::<Vec<_>>(),
    )
    .id("notifications")
    .class("notifications")
    // The gap between cards is the box's spacing, one value in code (a CSS
    // margin on `.notification` would add to it, and to the stack's edges);
    // the input region leaves it out, so a click there reaches whatever is
    // beneath.
    .spacing(i64::from(CARD_GAP))
    .halign(Align::Fill);
    // A box centres its children on its main axis (GTK's rule), so the stack
    // alone would float mid-surface. The filler below takes the rest of the
    // height and pins the stack to the top edge. It paints nothing and,
    // being outside `#notifications`, is outside the input region.
    let filler = box_(Orientation::Vertical, Vec::<View<NotifMsg>>::new()).vexpand(true);
    box_(Orientation::Vertical, [stack, filler])
        .halign(Align::Fill)
        .valign(Align::Fill)
        .vexpand(true)
}

/// One card: the icon and app name with a close button, the summary and body
/// (a click activates the card), and a row of its non-default actions. These
/// are insensitive when they reach no one: the notification is closed, or its
/// daemon is not there (`answered`), and then the text is too.
fn card(up: &Card, answered: bool, colours: &Palette) -> View<NotifMsg> {
    let (n, key) = (&up.n, up.n.key);
    let id = key.id;
    // A press ends with its node, so what a part's key is made of is what has
    // to stay for a press on it to count: see "Presses" in the module's doc.
    // The card itself keeps its node, and the pointer's hold on it, whatever
    // is shown there.
    let row = |name: &str| format!("{name} {} {:?}", key.instance, n.app_name);
    let default = default_action(n);
    let header = box_(
        Orientation::Horizontal,
        [
            card_icon(n, up.image.as_ref(), colours),
            label(&clamp_line(&n.app_name))
                .class("app-name")
                .xalign(0.0)
                .ellipsize(Ellipsize::End)
                .hexpand(true),
            button("×")
                .id(&format!("notif_close_{id}"))
                .class("close")
                .class("flat")
                .on_click(NotifMsg::Dismiss(key)),
        ],
    )
    .key(row("header"))
    .halign(Align::Fill);
    let mut text = vec![
        label(&clamp_line(&n.summary))
            .class("summary")
            .xalign(0.0)
            .wrap_mode(WrapMode::WordChar)
            .lines(SUMMARY_LINES)
            .ellipsize(Ellipsize::End)
            .halign(Align::Fill),
    ];
    let (body, looks) = read_body(&n.body, MAX_BODY_CHARS);
    if !body.is_empty() {
        text.push(
            label(&body)
                .id(&format!("notif_text_{id}"))
                .class("body")
                .xalign(0.0)
                .wrap_mode(WrapMode::WordChar)
                .lines(BODY_LINES)
                .ellipsize(Ellipsize::End)
                .spans(looks)
                .halign(Align::Fill)
                // A link takes its own click (the label handles it before the
                // card's button sees it): make it the card's click too, so
                // markup can never make the body unclickable.
                .on_activate_link({
                    let default = default.cloned();
                    move |_| NotifMsg::Activate(key, default.clone())
                }),
        );
    }
    // Every row and every text stretches across the card (`Align::Fill`): a
    // box centres a child that asks for nothing at the child's own width,
    // and a text's own width is its whole length on one line, so anything
    // left centred would wrap nowhere and push the card past the surface. In a
    // button, a row, it is `hexpand` that stretches: without it, the text is as
    // wide as its longest line, in the middle of the card.
    let content = button_from(box_(Orientation::Vertical, text).hexpand(true))
        .key(row(&format!("content {default:?}")))
        .halign(Align::Fill)
        .id(&format!("notif_body_{id}"))
        .class("notification-content")
        .class("flat")
        .sensitive(answered)
        .on_click(NotifMsg::Activate(key, default.cloned()));
    let mut rows = vec![header, content];
    // At most MAX_ACTIONS (the app chooses how many it sends; a row of
    // dozens would run past the card, out of reach of the pointer).
    let buttons: Vec<_> = n
        .actions
        .iter()
        .filter(|action| action.key != DEFAULT_ACTION)
        .take(MAX_ACTIONS)
        .collect();
    if !buttons.is_empty() {
        rows.push(
            box_(
                Orientation::Horizontal,
                buttons
                    .iter()
                    .enumerate()
                    .map(|(index, &action)| {
                        // An app may send the same one twice.
                        let before = buttons[..index].iter().filter(|b| **b == action);
                        // Ellipsized: an unwrapped label is as wide as its
                        // text, and a long one would push the card past the
                        // surface.
                        button_from(label(&clamp_line(&action.label)).ellipsize(Ellipsize::End))
                            .key(format!("{} {action:?}", before.count()))
                            .id(&format!("notif_action_{id}_{index}"))
                            .hexpand(true)
                            // On each: a disabled row would not show in them.
                            .sensitive(answered && !up.is_closed())
                            .on_click(NotifMsg::Action(key, action.clone()))
                    })
                    .collect::<Vec<_>>(),
            )
            .key(row("actions"))
            .class("actions")
            .halign(Align::Fill),
        );
    }
    let mut card = box_(Orientation::Vertical, rows)
        .key(u64::from(id))
        .id(&format!("notif_{id}"))
        .class("notification")
        .halign(Align::Fill)
        .on_hover(move |hovered| NotifMsg::Hover { id, hovered });
    if n.urgency == Urgency::Critical {
        card = card.class("critical");
    }
    card
}

/// The card's icon: its decoded image, or its app name's first letter.
fn card_icon(
    n: &Notification,
    image: Option<&DecodedPicture>,
    colours: &Palette,
) -> View<NotifMsg> {
    let id = n.key.id;
    if let Some(image) = image {
        let side = ICON_SIZE as i32;
        // One that was drawn while the mode changed still has the old colour.
        return picture_sized(&image.in_colours(colours), side, side)
            .id(&format!("notif_icon_{id}"))
            .class("icon");
    }
    let initial = n
        .app_name
        .chars()
        .find(|c| !c.is_control() && !c.is_whitespace())
        .map(|c| c.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "•".to_string());
    crate::app_icon::badge(&initial)
        .id(&format!("notif_glyph_{id}"))
        .class("icon")
}

/// A one-line string from another process, bounded, each control character
/// (newlines included: a summary is one line) a space, so the words either
/// side of it stay apart.
fn clamp_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_LINE_CHARS)
        .collect()
}

/// What a body from another process shows: up to `chars` characters, with an
/// ellipsis if there is more to see, and how the runs of them look. Empty if
/// there is nothing to see in it.
///
/// Apps send plain text as well as markup, and markup the toolkit does not
/// have. So only what is a tag of the spec's is one ([`tag_at`]); any other
/// `<` is the character. A line break is a new line, a paragraph has lines of
/// its own, and an image is its description. A control character is a space, written out or
/// as an entity, but for a line break.
///
/// Only the text counts for `chars`: a long link address does not use up what
/// is behind it, and an entity is the one character it stands for.
fn read_body(body: &str, chars: usize) -> (String, Vec<MarkupSpan>) {
    let mut runs = MarkupRuns::default();
    let mut left = Some(chars);
    let mut rest = body;
    while left.is_some() && !rest.is_empty() {
        let Some((tag, len)) = tag_at(rest) else {
            show_one(&mut runs, &mut left, &mut rest);
            continue;
        };
        rest = &rest[len..];
        match tag {
            Tag::Open(name, attributes) => {
                runs.open(name, attributes);
            }
            Tag::Close(name) => {
                runs.close(name);
            }
            Tag::Break => show_one(&mut runs, &mut left, &mut "\n"),
            // One that ends the paragraph before has seen to it already.
            Tag::Paragraph if runs.text().ends_with('\n') => {}
            Tag::Paragraph => show_one(&mut runs, &mut left, &mut "\n"),
            Tag::Image(mut description) => {
                while left.is_some() && !description.is_empty() {
                    show_one(&mut runs, &mut left, &mut description);
                }
            }
            Tag::Nothing => {}
        }
    }
    let (mut text, mut looks) = runs.finish();
    text.truncate(text.trim_end().len());
    looks.retain(|look| look.range.start < text.len());
    looks.truncate(MAX_RUNS);
    if let Some(last) = looks.last_mut() {
        last.range.end = last.range.end.min(text.len());
    }
    if left.is_none() {
        text.push('…');
    }
    (text, looks)
}

/// Move the character, or entity, that `rest` starts with to `runs`, if there
/// is one `left`; `left` is `None` once something to see did not fit.
fn show_one(runs: &mut MarkupRuns, left: &mut Option<usize>, rest: &mut &str) {
    let Some(first) = rest.chars().next() else {
        return;
    };
    let (shown, len) = decode_entity(rest).unwrap_or((first, first.len_utf8()));
    *rest = &rest[len..];
    if first == '\r' && rest.starts_with('\n') {
        return;
    }
    let shown = match shown {
        '\n' => '\n',
        c if c.is_control() => ' ',
        c => c,
    };
    // Nothing leads the text but text, and nothing ends it but text.
    let blank = shown.is_whitespace();
    match *left {
        Some(0) if !blank => *left = None,
        Some(n) if n > 0 && !(blank && runs.text().is_empty()) => {
            runs.push(shown);
            *left = Some(n - 1);
        }
        _ => {}
    }
}

/// A tag a body may have, by what it does there.
enum Tag<'a> {
    /// Text that looks different: the toolkit's own tags, with attributes.
    Open(&'static str, &'a str),
    Close(&'static str),
    Break,
    /// The start of a paragraph.
    Paragraph,
    /// `<img alt="…">`.
    Image(&'a str),
    Nothing,
}

/// The names of the tags [`tag_at`] knows.
const TAG_NAMES: [&str; 8] = ["b", "i", "u", "a", "span", "p", "br", "img"];

/// The tag of a body that `s` starts with, and its length. `None` for any
/// other ([`read_tag`]: `Vec<String>`) and where prose only looks like one:
/// `if a <b and c> d`.
fn tag_at(s: &str) -> Option<(Tag<'_>, usize)> {
    let (tag, len) = read_tag(s)?;
    let (closing, attributes) = (tag.closing, tag.attributes);
    let name = TAG_NAMES
        .iter()
        .find(|n| n.eq_ignore_ascii_case(tag.name))?;
    let bare = attributes.trim_end_matches('/').trim().is_empty();
    // A tag's attributes have values; prose rarely does.
    let fits = bare || (!closing && attributes.contains('='));
    let tag = match (*name, closing) {
        ("b" | "i" | "u" | "a" | "span" | "p", false) if fits && tag.empty => Tag::Nothing,
        ("b" | "i" | "u", false) if bare => Tag::Open(name, ""),
        ("a" | "span", false) if fits => Tag::Open(name, attributes),
        ("b" | "i" | "u" | "a" | "span", true) if bare => Tag::Close(name),
        ("br", _) | ("p", true) if bare => Tag::Break,
        ("p", false) if fits => Tag::Paragraph,
        ("img", false) if fits => Tag::Image(
            markup_attributes(attributes)
                .find(|(name, _)| name.eq_ignore_ascii_case("alt"))
                .map_or("", |(_, description)| description),
        ),
        _ => return None,
    };
    Some((tag, len))
}

/// The most runs of a body that have a look of their own: each is laid out by
/// itself. The text after them is plain.
const MAX_RUNS: usize = 64;

/// The surface's input region for a laid-out stack: each card's own border
/// box, so the gaps between cards (the stack's spacing, and any CSS margin
/// a card has) pass clicks through as the rest of the surface does; nothing
/// when there are no cards. `None` while
/// the stack has not been laid out, which leaves the region as it was.
#[must_use]
pub fn input_region(stack: Option<Rect>, cards: &[Rect]) -> Option<Vec<Rect>> {
    stack?;
    Some(
        cards
            .iter()
            .copied()
            .filter(|card| card.width > 0.0 && card.height > 0.0)
            .collect(),
    )
}

/// The card that `id` names (`notif_7`); `None` for one of its parts
/// (`notif_body_7`, `notif_close_7`, …).
#[must_use]
pub fn card_id(id: &str) -> Option<u32> {
    let id = id.strip_prefix("notif_")?;
    id.parse().ok().filter(|_| !id.starts_with('+'))
}

/// The border box of every card the window has laid out, in stack order.
#[must_use]
pub fn card_boxes(w: &Window) -> Vec<(u32, Rect)> {
    w.allocations()
        .into_iter()
        .filter_map(|(id, alloc)| Some((card_id(&id)?, alloc.border_box)))
        .collect()
}

/// The once-a-frame hook: keep the input region on the cards, so the
/// transparent rest of the surface passes clicks through. It only sends a
/// region when a card's box changed. `on_laid` hears how a frame came out
/// when that differs from the one before.
pub fn frame_hook(mut on_laid: impl FnMut(Laid) + 'static) -> impl FnMut(&Window) + 'static {
    // The pixels of the last region sent, so a settled stack sends none.
    let mut last: Option<Vec<(i32, i32, i32, i32)>> = None;
    let mut last_laid = None;
    move |w: &Window| {
        let stack = w.allocation("notifications").map(|a| a.border_box);
        let (ids, boxes): (Vec<u32>, Vec<Rect>) = card_boxes(w).into_iter().unzip();
        let Some(region) = input_region(stack, &boxes) else {
            return;
        };
        let laid = Laid {
            scale: w.exact_scale(),
            room: w.size().1 as f32,
            cards: ids
                .into_iter()
                .zip(boxes.iter().map(|b| b.height))
                .collect(),
        };
        if last_laid.as_ref() != Some(&laid) {
            on_laid(laid.clone());
            last_laid = Some(laid);
        }
        let pixels = region_pixels(&region);
        if last.as_ref() == Some(&pixels) {
            return;
        }
        w.set_input_region(Some(&region));
        last = Some(pixels);
    }
}

/// `region` in the whole pixels the compositor is sent (each rect rounded
/// outwards, as [`Window::set_input_region`] rounds it): the key that
/// decides whether a changed layout needs a new region.
fn region_pixels(region: &[Rect]) -> Vec<(i32, i32, i32, i32)> {
    region.iter().map(icedtea_ui::window::region_rect).collect()
}

/// The stack's `App`, as both the shell and the integration harness run it:
/// one factory, so the two cannot drift apart. `on_laid` is
/// [`frame_hook`]'s.
#[must_use]
pub fn build_app(
    model: NotifView,
    inbox: Inbox<NotifMsg>,
    on_laid: impl FnMut(Laid) + 'static,
) -> App<NotifView, NotifMsg> {
    // Cards must fit the stack's width: a long summary ellipsizes and a
    // long body wraps inside it rather than widening the layout.
    App::new(model, update, view)
        .with_root_width_capped(true)
        .with_inbox(inbox)
        .on_frame(frame_hook(on_laid))
}

/// What the stack's surfaces and the [`Forwarder`] that feeds them share:
/// which surface is live, the model between surfaces, and the daemon.
///
/// Nothing here is ever held for longer than it takes to read or swap it: a
/// stalled daemon or file holds up the forwarder, never a surface opening.
#[derive(Clone)]
pub struct Bridge {
    /// The live surface's inbox, by the surface's number; `None` while no
    /// surface is open.
    live: Live,
    /// The model between surfaces.
    kept: Kept,
    /// The daemon: the forwarder's reads and the surfaces' commands
    /// (dismiss, invoke) go one way, and its reads wait for the commands
    /// issued before them, so a seed never shows a card the user has just
    /// dismissed.
    cmds: Arc<dyn NotifierCommands + Send + Sync>,
    /// To the forwarder's own queue.
    updates: Sender<NotifUpdate>,
    /// The one loader for every surface there will be, so its limits hold
    /// across them.
    icons: Arc<IconLoader>,
}

/// The number of the last surface, and its inbox while it is open.
type Live = Arc<Mutex<(u64, Option<InboxSender<NotifMsg>>)>>;

/// The stack's model between two surfaces the [`Bridge`] feeds: a surface
/// takes it when it opens and puts it back when it ends
/// ([`NotifView::with_kept`]). While a surface is open the model is its own,
/// and this is empty.
pub type Kept = Arc<Mutex<NotifModel>>;

impl Bridge {
    /// `updates` leads to the queue that [`Forwarder::run`] works off.
    #[must_use]
    pub fn new(
        cmds: Arc<dyn NotifierCommands + Send + Sync>,
        updates: Sender<NotifUpdate>,
    ) -> Self {
        let live: Live = Arc::default();
        Bridge {
            icons: Arc::new(Self::loader(&live, Helper::default())),
            live,
            kept: Kept::default(),
            cmds,
            updates,
        }
    }

    /// Have icons decoded by `helper`, not by this program itself: a test is
    /// no shell.
    #[must_use]
    pub fn with_helper(mut self, helper: Helper) -> Self {
        self.icons = Arc::new(Self::loader(&self.live, helper));
        self
    }

    /// A loader that answers whichever surface is live.
    fn loader(live: &Live, helper: Helper) -> IconLoader {
        let live = Arc::clone(live);
        IconLoader::new(helper, move |icon| {
            let inbox = live.lock().ok().and_then(|live| live.1.clone());
            if let Some(inbox) = inbox {
                let _ = inbox.send(NotifMsg::Icon(icon));
            }
        })
    }

    /// Where a surface asks for its icons ([`NotifView::with_icons`]).
    #[must_use]
    pub fn icons(&self) -> WantIcons {
        let icons = Arc::clone(&self.icons);
        Rc::new(move |jobs| icons.want(jobs))
    }

    /// The daemon, for a surface's own commands (see the field's doc).
    #[must_use]
    pub fn commands(&self) -> Arc<dyn NotifierCommands + Send + Sync> {
        Arc::clone(&self.cmds)
    }

    /// The live surface's number and inbox.
    fn live(&self) -> Option<(u64, InboxSender<NotifMsg>)> {
        let live = self.live.lock().ok()?;
        Some((live.0, live.1.clone()?))
    }

    /// Make `sender` the live surface's inbox, and have the forwarder seed
    /// it. Returns the surface's number, for detaching it when it ends;
    /// `None` when the lock is poisoned.
    pub fn attach(&self, sender: InboxSender<NotifMsg>) -> Option<u64> {
        let surface = {
            let mut live = self.live.lock().ok()?;
            live.0 += 1;
            live.1 = Some(sender);
            live.0
        };
        let _ = self.updates.send(NotifUpdate::Stale);
        Some(surface)
    }

    /// Where the model waits between surfaces.
    #[must_use]
    pub fn kept(&self) -> Kept {
        Arc::clone(&self.kept)
    }

    /// The surface numbered `surface` has ended.
    fn detach(&self, surface: u64) {
        if let Ok(mut live) = self.live.lock()
            && live.0 == surface
        {
            live.1 = None;
        }
    }
}

/// How many updates may wait for the forwarder before it skips them all: more
/// than a stack ever shows, and fewer reads than it takes to fall further
/// behind.
const MAX_WAITING: usize = 32;

/// What to deliver of `waiting`, which has come in the meantime. Of too many,
/// only what became of clicks (no snapshot tells), whether there is a daemon,
/// and that something was missed, which an `Up` says as it is.
fn catch_up(waiting: Vec<NotifUpdate>) -> Vec<NotifUpdate> {
    if waiting.len() <= MAX_WAITING {
        return waiting;
    }
    let last = waiting
        .iter()
        .rfind(|update| matches!(update, NotifUpdate::Up | NotifUpdate::Down))
        .cloned();
    let answer =
        |update: &NotifUpdate| matches!(update, NotifUpdate::ActionLost(_) | NotifUpdate::Ended(_));
    let mut kept: Vec<_> = waiting.into_iter().filter(answer).collect();
    let seeds = last == Some(NotifUpdate::Up);
    kept.extend(last);
    if !seeds {
        kept.push(NotifUpdate::Stale);
    }
    kept
}

/// Keeps the live surface true to the daemon; the module's own doc has its
/// states.
///
/// Everything that is read of the daemon is read here, on one thread, never on
/// the stack's own. One thing at a time, in the order the updates came, so what
/// reaches the surface is in the order it was read.
pub struct Forwarder {
    bridge: Bridge,
    cmds: Arc<dyn NotifierCommands + Send + Sync>,
    /// Whether there is a daemon that can be read. Not one that cannot answer
    /// ([`ReadError::Unsupported`]): that is found out once for each `Up`.
    up: bool,
    /// The surface that is up to date, if one is; any other has yet to be
    /// seeded.
    seeded: Option<u64>,
    /// The pause before the next try at a seed; zero when none has failed.
    pause: Duration,
    /// When the daemon was lost whose cards may still be on screen: it has not
    /// been read since.
    lost: Option<Instant>,
}

impl Forwarder {
    #[must_use]
    pub fn new(bridge: Bridge) -> Self {
        Forwarder {
            cmds: bridge.commands(),
            bridge,
            up: false,
            seeded: None,
            pause: Duration::ZERO,
            lost: None,
        }
    }

    /// Work off `updates` until nothing can send any more.
    fn run(mut self, updates: &Receiver<NotifUpdate>) {
        loop {
            let next = match self.retry_after() {
                Some(pause) => updates.recv_timeout(pause),
                None => updates.recv().map_err(RecvTimeoutError::from),
            };
            match next {
                Ok(update) => {
                    let waiting = std::iter::once(update).chain(updates.try_iter());
                    for update in catch_up(waiting.collect()) {
                        self.deliver(update);
                    }
                }
                Err(RecvTimeoutError::Timeout) => self.deliver(NotifUpdate::Stale),
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// How long to wait for an update before trying again to seed the live
    /// surface, or before the daemon it shows the cards of has been gone for
    /// too long; `None` when there is nothing to do until something changes.
    fn retry_after(&self) -> Option<Duration> {
        let (surface, _) = self.bridge.live()?;
        let seed = (self.up && self.seeded != Some(surface)).then_some(self.pause);
        let gone = self
            .lost
            .map(|since| GONE_AFTER.saturating_sub(since.elapsed()));
        seed.into_iter().chain(gone).min()
    }

    /// Take in one update.
    pub fn deliver(&mut self, update: NotifUpdate) {
        match update {
            NotifUpdate::Up => {
                self.up = true;
                self.seeded = None;
            }
            NotifUpdate::Down => {
                self.up = false;
                self.lost.get_or_insert_with(Instant::now);
            }
            NotifUpdate::Stale => self.seeded = None,
            _ => {}
        }
        // Without a surface there is no one to tell; the next one is seeded.
        let Some((surface, inbox)) = self.bridge.live() else {
            return;
        };
        // A failed send: the surface is closing.
        let tell = |msg| drop(inbox.send(msg));
        match update {
            // Its card is the surface's own affair, daemon or no daemon.
            NotifUpdate::ActionLost(key) => return tell(NotifMsg::ActionLost(key)),
            // Surface or snapshot, only this says what became of a click.
            NotifUpdate::Ended(key) => return tell(NotifMsg::Closed(key)),
            NotifUpdate::Down => tell(NotifMsg::Offline),
            _ => {}
        }
        if self.lost.is_some_and(|since| since.elapsed() >= GONE_AFTER) {
            self.lost = None;
            tell(NotifMsg::Gone);
        }
        if !self.up {
            return;
        }
        if self.seeded == Some(surface) {
            match self.resolve(update) {
                Ok(msg) => return msg.into_iter().for_each(tell),
                // The card could not be read, which does not mean it is gone:
                // passing over it would lose its popup.
                Err(_) => self.seeded = None,
            }
        }
        match self.seed() {
            Ok(seed) => {
                self.pause = Duration::ZERO;
                self.lost = None;
                self.seeded = Some(surface);
                tell(NotifMsg::Seed(Arc::new(seed)));
            }
            Err(ReadError::Unsupported) => {
                self.up = false;
                self.lost = None;
                tell(NotifMsg::Gone);
                tracing::warn!("another notification daemon is running; it shows its own popups");
            }
            Err(ReadError::Unreachable) => {
                self.pause = next_pause(self.pause);
                tracing::warn!(pause = ?self.pause, "the notification stack is not seeded; retrying");
            }
        }
    }

    /// The message for one signal; `Err` when the card it names could not be
    /// read.
    fn resolve(&self, update: NotifUpdate) -> Result<Option<NotifMsg>, ReadError> {
        Ok(match update {
            // The signal carries the key only. A card that is already gone
            // again (closed between the signal and this read) is not shown.
            NotifUpdate::Added(key) => self
                .cmds
                .get_notification(key)?
                .map(|card| NotifMsg::Arrived(Arc::new(ready(card)))),
            NotifUpdate::Removed(key) => Some(NotifMsg::Closed(key)),
            NotifUpdate::Expired(key) => Some(NotifMsg::DaemonExpired(key)),
            NotifUpdate::Suppressed(key) => Some(NotifMsg::Suppressed(key)),
            NotifUpdate::DndChanged(on) => Some(NotifMsg::Dnd(on)),
            // Not from the daemon; `deliver` has seen to them.
            NotifUpdate::Up
            | NotifUpdate::Down
            | NotifUpdate::Stale
            | NotifUpdate::Ended(_)
            | NotifUpdate::ActionLost(_) => None,
        })
    }

    /// The daemon's state, as the stack takes it: no more cards than it holds,
    /// the newest. (They come in the order their ids were first given out.)
    fn seed(&self) -> Result<Snapshot, ReadError> {
        let mut state = self.cmds.get_state()?;
        state.active.sort_by_key(|card| card.key);
        let past = state.active.len().saturating_sub(MAX_NOTIFICATIONS);
        state.active = state.active.drain(past..).map(ready).collect();
        Ok(state)
    }
}

/// `card` within the contract's limits ([`Notification::bound`]), and its
/// pixels within what a card can show of them: each one up keeps its own.
fn ready(mut card: Notification) -> Notification {
    card.bound();
    let pixels = card.icon.pixels.take();
    card.icon.pixels = pixels.and_then(|pixels| pixels.fit(ICON_SIZE * MAX_SCALE));
    card
}

/// Start a named thread (the production spawner for [`start`]).
///
/// # Errors
/// When the thread cannot be created (a thread or memory limit).
pub fn spawn_named(name: &'static str, body: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(body)
        .map(drop)
}

/// Start the stack's two threads, the [`Forwarder`] and the surface
/// (`supervise`), all or nothing: `true` when both run, and then the caller
/// starts the link that feeds `updates`.
///
/// The forwarder starts first but waits for word that the surface started
/// too. If that spawn fails it is told to stop, so no thread is left running
/// half a pipeline: a surface fed by no one would keep a critical card up
/// forever, and a forwarder with no surface has nothing to do.
pub fn start(
    bridge: Bridge,
    updates: Receiver<NotifUpdate>,
    spawn: &dyn Fn(&'static str, Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
) -> bool {
    let (go_tx, go_rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let forwarder = Forwarder::new(bridge.clone());
    let forwarding = spawn(
        "notif-forward",
        Box::new(move || {
            if go_rx.recv() == Ok(true) {
                forwarder.run(&updates);
            }
        }),
    );
    if let Err(err) = forwarding {
        tracing::error!(%err, "the notification forwarder could not start; popups disabled");
        return false;
    }
    let surface = spawn("notifications", Box::new(move || supervise(&bridge)));
    match surface {
        Ok(()) => {
            let _ = go_tx.send(true);
            true
        }
        Err(err) => {
            let _ = go_tx.send(false);
            tracing::error!(%err, "the notification surface could not start; popups disabled");
            false
        }
    }
}

/// Keep a stack surface open for the life of the shell (blocking; run it on
/// its own thread).
///
/// The compositor may close a layer surface at any time (its output went
/// away, say), and a stack that stayed closed would silently end every popup
/// for the session. So each surface that ends is replaced, after a pause that
/// grows when one fails at once (a compositor refusing the surface must not
/// make this spin). No `unwrap`/`expect` here: it runs on a foreign thread.
pub fn supervise(bridge: &Bridge) {
    let mut pause = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        run_surface(bridge);
        if started.elapsed() >= Duration::from_secs(30) {
            pause = Duration::from_secs(1);
        } else {
            pause = (pause * 2).min(Duration::from_secs(30));
        }
        std::thread::sleep(pause);
    }
}

/// The sheet of a surface: that of the look its view has.
fn sheet_of() -> impl Fn(&NotifView) -> Rc<icedtea_ui::css::cascade::CompiledSheet> {
    crate::style::following_that_of(crate::style::For::Notifications, |m: &NotifView| {
        m.look.clone()
    })
}

/// One stack surface, from opening to its end.
fn run_surface(bridge: &Bridge) {
    // The stack's own commands (dismiss, invoke) are sent without waiting,
    // on the bridge's connection, so its reads are ordered after them.
    let cmds: Rc<dyn NotifierCommands> = Rc::new(bridge.commands());
    let (inbox, sender) = match Inbox::<NotifMsg>::new() {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!(%err, "the notification inbox failed");
            return;
        }
    };
    // The forwarder reads the seed while this thread opens the window.
    let to_self = sender.clone();
    let look_tx = sender.clone();
    let Some(surface) = bridge.attach(sender) else {
        return;
    };
    let window = match icedtea_ui::window::Window::open(
        spec(),
        crate::style::sheet_in(&crate::style::look(), crate::style::For::Notifications),
        icedtea_ui::text::FontDatabase::new(),
    ) {
        Ok(window) => window,
        Err(err) => {
            crate::note_end("opening the notification stack", &err.into());
            bridge.detach(surface);
            return;
        }
    };
    // First, or the view may miss a change.
    let _listening = crate::style::on_change(move || drop(look_tx.send(NotifMsg::LookChanged)));
    let view = NotifView::new(cmds)
        .with_kept(bridge.kept())
        .with_icons(bridge.icons());
    let mut app = build_app(view, inbox, move |laid| {
        let _ = to_self.send(NotifMsg::Laid(laid));
    })
    .with_sheet_from(sheet_of());
    // The stack's probe lines, beside `$ICEDTEA_PROBE_REPORT` (the panel's
    // own pattern in `main.rs`). Only a harness sets the env var.
    if let Some(value) = std::env::var_os("ICEDTEA_PROBE_REPORT") {
        let mut path = PathBuf::from(value);
        path.set_extension("notifications");
        app = app.with_probe_report(path);
    }
    if let Err(err) = app.run(window) {
        crate::note_end("the notification stack", &err);
    }
    bridge.detach(surface);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the session daemon warns of is read in full: each title fits on a line, and
    /// each text leaves one of its lines for a font that is wider than ours.
    // Mutation check: make one of them longer by a line.
    #[test]
    fn the_warnings_of_the_session_fit_on_a_card() {
        use icedtea_session::notice::{Locks, Trouble};
        use icedtea_ui::anim::ManualClock;
        let heights = |title: &str, text: &str| {
            let mut n = mk("icedtea", 1);
            (n.summary, n.body, n.actions) = (title.into(), text.into(), Vec::new());
            n.urgency = Urgency::Critical;
            let key = n.key;
            let (mut model, mock) = view_with(vec![n]);
            let _ = feed(&mut model, &mock, NotifUpdate::Added(key));
            let probe = App::new(model, update, view)
                .with_root_width_capped(true)
                .probe(
                    SURFACE_SIZE,
                    crate::style::notif_sheet_for(icedtea_ui::gallery::Theme::Dark),
                    icedtea_ui::text::FontDatabase::new(),
                    icedtea_ui::icons::IconTheme::with_name_and_roots("hicolor", vec![]),
                    Rc::new(ManualClock::new()),
                )
                .expect("it lays out");
            let height = |of: &dyn Fn(&icedtea_ui::css::node::Node) -> bool| {
                let node = probe.root().descendants().find(|node| of(node));
                let node = node.expect("a label");
                probe.allocation(&node).expect("laid out").border_box.height
            };
            (
                height(&|node| {
                    node.classes()
                        .iter()
                        .any(|class| class.as_str() == "summary")
                }),
                height(&|node| node.id().is_some_and(|id| id.as_str() == "notif_text_1")),
            )
        };
        let (line, _) = heights("word", "word");
        let (_, lines) = heights("word", &"word ".repeat(200));
        for trouble in Trouble::ALL {
            for locks in Locks::ALL {
                let said = trouble.text(locks);
                let (title, text) = heights(trouble.title(), &said);
                assert_eq!(title, line, "{trouble:?}: {}", trouble.title());
                assert!(text < lines, "{trouble:?}: {said}");
            }
        }
    }
    use crate::notif_client::{MockNotifier, mk_test_notification, test_key as k};
    use crate::notif_icons::LATE_PAUSES;
    use icedtea_contract::{Icon, Pixels};
    use icedtea_ui::widgets::picture::DecodedPicture;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    fn mk(app: &str, id: u32) -> Notification {
        mk_test_notification(app, id)
    }

    fn action(key: &str) -> NotificationAction {
        NotificationAction {
            key: key.into(),
            label: key.to_uppercase(),
        }
    }

    fn view_with(active: Vec<Notification>) -> (NotifView, Arc<MockNotifier>) {
        let mock = Arc::new(MockNotifier::with_active(active));
        (seeded_view(&mock, Kept::default()), mock)
    }

    /// A surface over `kept` that has had its first seed, as if that held no
    /// card.
    fn seeded_view(mock: &Arc<MockNotifier>, kept: Kept) -> NotifView {
        let mut m = NotifView::new(Rc::new(mock.clone())).with_kept(kept);
        m.daemon = Daemon::Here;
        m
    }

    /// Mutation check: leave the colours of `button` out of `controls.css`.
    #[test]
    fn the_cards_can_be_read_in_both_modes() {
        let cards = [Urgency::Normal, Urgency::Critical].into_iter().zip(1..);
        let cards: Vec<_> = cards
            .map(|(urgency, id)| {
                let mut n = mk("app", id);
                (n.urgency, n.body) = (urgency, "and <b>more</b>".into());
                n.actions = vec![action("reply")];
                n
            })
            .collect();
        let (mut m, mock) = view_with(cards.clone());
        for n in cards {
            let _ = feed(&mut m, &mock, NotifUpdate::Added(n.key));
        }
        assert_eq!(m.shown().len(), 2);
        crate::style::looks::assert_legible(crate::style::For::Notifications, None, || view(&m));
    }

    /// Mutation check: leave out `Animations::sheet_changed`, and start transitions of no length.
    #[test]
    fn the_cards_change_mode_in_one_frame() {
        let _alone = crate::style::tests::alone();
        let mut n = mk("app", 1);
        n.actions = vec![action("reply")];
        let key = n.key;
        let (mut m, mock) = view_with(vec![n]);
        // They would be gone before all is still.
        m.timeout = |_| None;
        let _ = feed(&mut m, &mock, NotifUpdate::Added(key));
        let app = App::new(
            m,
            |m: &mut NotifView, msg| {
                if matches!(msg, NotifMsg::LookChanged) {
                    crate::style::looks::to_light();
                }
                update(m, msg)
            },
            view,
        )
        .with_sheet_from(sheet_of());
        let size = (SURFACE_SIZE.0, 90);
        crate::style::looks::assert_one_frame(app, size, Vec::new(), NotifMsg::LookChanged);
    }

    /// A symbolic icon on a card is in the colour of its text, also when that changes while the
    /// card is up; and in every frame, also in one that was begun just before.
    // Mutation checks: have neither `recolour` nor `card_icon` change its colour; have
    // `text_palette` go by the look there is, and not by the view's; have a picture equal only its
    // clones.
    #[test]
    fn a_symbolic_icon_has_the_colour_of_the_cards_text() {
        use icedtea_registry_schema::ColorScheme;
        use icedtea_ui::view::app::ScriptStep;
        let _alone = crate::style::tests::alone();
        // A square that is all there, in the first of the palette's colours.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><path fill="#222" d="M0 0h16v16H0z"/></svg>"##;
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("square-symbolic.svg");
        std::fs::write(&path, svg).expect("the icon");
        let mut drawn = None;
        let job = icedtea_ui::icons::helper::Job {
            icon: path.into(),
            symbolic: true,
            sizes: vec![(40, 1)],
            known: Vec::new(),
        };
        icedtea_ui::icons::helper::draw(&job, &mut |piece| {
            if let icedtea_ui::icons::helper::Piece::Picture { picture, .. } = piece {
                drawn = Some(picture);
            }
        });
        let picture = drawn.expect("it is drawn");
        let black = Palette::for_color(icedtea_ui::css::value::Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        let image = DecodedPicture::from_icon(&picture, &black);
        // In the same colours it is the same one, however often it is asked for them.
        let white = icedtea_ui::css::value::Rgba {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 1.0,
        };
        let in_white = || {
            let image = image.as_ref().expect("a picture");
            Some(image.in_colours(&Palette::for_color(white)))
        };
        assert_eq!(in_white(), in_white());
        assert_ne!(in_white(), image);

        let n = mk("app", 1);
        let key = n.key;
        let (mut m, mock) = view_with(vec![n]);
        let _ = feed(&mut m, &mock, NotifUpdate::Added(key));
        m.stack.card_mut(1).expect("up").draw(Scale::ONE, image);
        let (sheet, asked) = (sheet_of(), std::cell::Cell::new(0));
        let frames = App::new(m, update, |m| {
            card_icon(
                m.shown()[0],
                m.stack.card(1).and_then(|card| card.image.as_ref()),
                &m.text_palette(),
            )
        })
        .with_sheet_from(move |m| {
            let sheet = sheet(m);
            // The mode changes between the sheet and the view of the second frame.
            if asked.replace(asked.get() + 1) == 1 {
                crate::style::looks::to_light();
            }
            sheet
        })
        .run_offscreen(
            (60, 60),
            Rc::new(icedtea_ui::anim::ManualClock::ticking()),
            vec![
                ScriptStep::Capture,
                ScriptStep::CaptureOf(NotifMsg::Dnd(false)),
                ScriptStep::CaptureOf(NotifMsg::LookChanged),
            ],
        )
        .expect("it runs");
        assert_eq!(crate::style::look().scheme, ColorScheme::Light);
        for (frame, scheme) in [ColorScheme::Dark, ColorScheme::Dark, ColorScheme::Light]
            .into_iter()
            .enumerate()
        {
            let [r, g, b] =
                icedtea_registry_schema::theme::channels(scheme.token("text")).expect("a colour");
            let all = (0..3600).filter_map(|i| frames.pixel(frame, i % 60, i / 60));
            let inked = all.filter(|px| *px == (r, g, b, 255)).count();
            assert!(inked > 200, "{scheme:?}: {inked}");
        }
    }

    /// A forwarder that nothing has told of a daemon, for what it reads.
    fn reader(cmds: Arc<dyn NotifierCommands + Send + Sync>) -> Forwarder {
        Forwarder::new(Bridge::new(cmds, std::sync::mpsc::channel().0))
    }

    /// `pixels` of one level each, as an app may send them.
    fn pixels(width: u32, height: u32, level: u8) -> Icon {
        let rgba = vec![level; (width * height * 4) as usize];
        Icon {
            names: Vec::new(),
            pixels: Some(Pixels::new(width, height, rgba).expect("whole")),
        }
    }

    /// Whatever has the key's id by now: in the daemon, or on the stack.
    fn current(m: &NotifView, mock: &MockNotifier, key: NotificationKey) -> NotificationKey {
        let active = mock.active();
        let sent = active.iter().map(|n| n.key).find(|k| k.id == key.id);
        sent.or_else(|| m.stack.card(key.id).map(|card| card.n.key))
            .unwrap_or(key)
    }

    /// One signal, resolved as the forwarder does it, into the stack: what the two threads do, inline. Its key is the current one of its id.
    fn feed(m: &mut NotifView, mock: &Arc<MockNotifier>, signal: NotifUpdate) -> Cmd<NotifMsg> {
        let signal = match signal {
            NotifUpdate::Added(key) => NotifUpdate::Added(current(m, mock, key)),
            NotifUpdate::Suppressed(key) => NotifUpdate::Suppressed(current(m, mock, key)),
            other => other,
        };
        let msg = reader(mock.clone()).resolve(signal);
        match msg.expect("the mock answers every read") {
            Some(msg) => update(m, msg),
            None => Cmd::None,
        }
    }

    /// The daemon lists `active` now, and the stack is seeded from it.
    fn reseed(
        m: &mut NotifView,
        mock: &Arc<MockNotifier>,
        active: Vec<Notification>,
    ) -> Cmd<NotifMsg> {
        mock.set_active(active);
        let seed = reader(mock.clone()).seed();
        let seed = seed.expect("the mock answers every read");
        update(m, NotifMsg::Seed(Arc::new(seed)))
    }

    /// A frame in a surface `room` px high with `cards` on it.
    fn laid(scale: i32, room: f32, cards: &[(u32, f32)]) -> NotifMsg {
        let cards = cards.to_vec();
        let scale = Scale::whole(scale);
        NotifMsg::Laid(Laid { scale, room, cards })
    }

    fn at_scale(scale: i32) -> NotifMsg {
        laid(scale, 640.0, &[])
    }

    fn image_of(m: &NotifView, id: u32) -> Option<&DecodedPicture> {
        m.stack.card(id)?.image.as_ref()
    }

    /// The timers `cmd` arms, as `(id, generation, after)`.
    fn armed(cmd: &Cmd<NotifMsg>) -> Vec<(u32, u64, Duration)> {
        match cmd {
            Cmd::After(after, f) => match f() {
                NotifMsg::Expired { id, generation } => vec![(id, generation, *after)],
                _ => Vec::new(),
            },
            Cmd::Batch(cmds) => cmds.iter().flat_map(armed).collect(),
            _ => Vec::new(),
        }
    }

    /// The pointer leaves `id` for good: what follows once that has settled.
    fn leave(m: &mut NotifView, id: u32) -> Cmd<NotifMsg> {
        let Cmd::After(after, left) = update(m, hover(id, false)) else {
            panic!("a leave settles before it counts");
        };
        assert_eq!(after, LINGER);
        update(m, left())
    }

    #[test]
    fn timeouts_scale_with_urgency() {
        assert_eq!(timeout_for(Urgency::Low), Some(Duration::from_secs(5)));
        assert_eq!(timeout_for(Urgency::Normal), Some(Duration::from_secs(8)));
        assert_eq!(timeout_for(Urgency::Critical), None);
        // The daemon's own default: were it shorter, it would close a normal
        // card before its popup's time is up.
        assert_eq!(
            timeout_for(Urgency::Normal),
            Some(Duration::from_millis(
                icedtea_notifications::store::SERVER_DEFAULT_EXPIRE_MS
            ))
        );
    }

    #[test]
    fn a_critical_card_is_never_timed() {
        let mut card = mk("power", 7);
        card.urgency = Urgency::Critical;
        let (mut m, mock) = view_with(vec![card]);
        assert!(armed(&feed(&mut m, &mock, NotifUpdate::Added(k(7)))).is_empty());
        assert!(
            armed(&update(
                &mut m,
                NotifMsg::Hover {
                    id: 7,
                    hovered: false
                }
            ))
            .is_empty()
        );
        assert_eq!(m.stack.visible().len(), 1);
    }

    #[test]
    fn an_added_card_is_fetched_shown_and_timed() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let cmd = feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        assert_eq!(m.stack.visible().len(), 1);
        let timers = armed(&cmd);
        assert_eq!(timers.len(), 1);
        assert_eq!((timers[0].0, timers[0].2), (7, Duration::from_secs(8)));
    }

    #[test]
    fn an_added_card_the_daemon_no_longer_has_is_not_shown() {
        let (mut m, mock) = view_with(Vec::new());
        let cmd = feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        assert!(m.stack.visible().is_empty());
        assert!(armed(&cmd).is_empty());
    }

    #[test]
    fn an_expired_popup_leaves_the_stack_but_not_the_daemon() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (id, generation, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(k(7))))[0];
        update(&mut m, NotifMsg::Expired { id, generation });
        // Only the popup's time is up: nothing is closed or dismissed, and
        // the notification stays live for the center.
        assert!(mock.dismissed().is_empty());
        assert!(m.stack.visible().is_empty());
        assert_eq!(m.stack.history().len(), 1);
        // A replace (new content) pops it again.
        let mut replaced = mk("mail", 7);
        replaced.body = "an update".into();
        replaced.key.seq += 1;
        mock.set_active(vec![replaced]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        assert_eq!(m.stack.visible().len(), 1);
    }

    #[test]
    fn hovering_pauses_the_timer_and_leaving_restarts_it() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (id, first, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(k(7))))[0];
        assert!(armed(&update(&mut m, NotifMsg::Hover { id, hovered: true })).is_empty());
        // The timer armed before the hover fires and is ignored.
        update(
            &mut m,
            NotifMsg::Expired {
                id,
                generation: first,
            },
        );
        assert_eq!(m.stack.visible().len(), 1, "a stale timer retires nothing");
        let rearmed = armed(&leave(&mut m, id));
        assert_eq!(rearmed.len(), 1);
        let (_, second, after) = rearmed[0];
        assert_ne!(second, first);
        assert_eq!(after, Duration::from_secs(8));
        update(
            &mut m,
            NotifMsg::Expired {
                id,
                generation: second,
            },
        );
        assert!(m.stack.visible().is_empty());
    }

    #[test]
    fn a_hovered_card_is_not_rearmed_by_other_updates() {
        let (mut m, mock) = view_with(vec![mk("mail", 7), mk("chat", 8)]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        update(
            &mut m,
            NotifMsg::Hover {
                id: 7,
                hovered: true,
            },
        );
        let timers = armed(&feed(&mut m, &mock, NotifUpdate::Added(k(8))));
        assert_eq!(timers.iter().map(|t| t.0).collect::<Vec<_>>(), vec![8]);
    }

    #[test]
    fn dismissing_dismisses_and_drops_the_card_at_once() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        update(&mut m, NotifMsg::Dismiss(k(7)));
        assert_eq!(mock.dismissed(), vec![7]);
        assert!(m.stack.visible().is_empty());
    }

    #[test]
    fn an_action_is_invoked_and_the_card_dropped() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        update(&mut m, NotifMsg::Action(k(7), action("default")));
        assert_eq!(mock.invoked(), vec![(7, "default".to_string())]);
        // The daemon closes a non-resident card itself after its action.
        assert!(mock.dismissed().is_empty());
        assert!(m.stack.visible().is_empty());
    }

    #[test]
    fn a_body_click_invokes_the_default_action_or_dismisses() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        update(&mut m, NotifMsg::Activate(k(7), None));
        assert_eq!(mock.invoked(), vec![(7, "default".to_string())]);
        assert!(mock.dismissed().is_empty());

        let mut plain = mk("chat", 8);
        plain.actions.clear();
        let (mut m, mock) = view_with(vec![plain]);
        feed(&mut m, &mock, NotifUpdate::Added(k(8)));
        update(&mut m, NotifMsg::Activate(k(8), None));
        assert!(mock.invoked().is_empty());
        assert_eq!(mock.dismissed(), vec![8]);
        assert!(m.stack.visible().is_empty());
    }

    #[test]
    fn a_resident_card_stays_after_its_action() {
        let mut card = mk("player", 7);
        card.resident = true;
        let (mut m, mock) = view_with(vec![card]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        update(&mut m, NotifMsg::Action(k(7), action("pause")));
        assert_eq!(mock.invoked(), vec![(7, "pause".to_string())]);
        assert_eq!(m.stack.visible().len(), 1);
    }

    #[test]
    fn a_replaced_card_restarts_its_clock() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (_, first, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(k(7))))[0];
        let mut sent_again = mk("mail", 7);
        sent_again.key.seq += 1;
        mock.set_active(vec![sent_again]);
        let again = armed(&feed(&mut m, &mock, NotifUpdate::Added(k(7))));
        assert_eq!(again.len(), 1);
        update(
            &mut m,
            NotifMsg::Expired {
                id: 7,
                generation: first,
            },
        );
        assert_eq!(m.stack.visible().len(), 1, "the old timer must be stale");
    }

    #[test]
    fn a_snapshot_times_every_card_it_shows() {
        let (mut m, mock) = view_with(Vec::new());
        let cmd = reseed(&mut m, &mock, vec![mk("a", 1), mk("b", 2)]);
        let mut ids: Vec<u32> = armed(&cmd).iter().map(|t| t.0).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2]);
    }

    /// Icons as [`IconLoader::want`] is asked for them.
    type Asked = Rc<std::cell::RefCell<Vec<Vec<(u32, u32)>>>>;

    fn with_asked(m: NotifView) -> (NotifView, Asked) {
        let asked = Asked::default();
        let log = Rc::clone(&asked);
        let m = m.with_icons(Rc::new(move |jobs| {
            let jobs = jobs.iter().map(|job| (job.key.id, job.scale.ceil()));
            log.borrow_mut().push(jobs.collect());
        }));
        (m, asked)
    }

    /// The loader's answer: a picture as wide as `width`, or none.
    fn loaded(key: NotificationKey, scale: u32, width: u32) -> NotifMsg {
        NotifMsg::Icon(icon(key, scale, width, false))
    }

    /// The same, when a name was late.
    fn late(key: NotificationKey, scale: u32, width: u32) -> NotifMsg {
        NotifMsg::Icon(icon(key, scale, width, true))
    }

    fn icon(key: NotificationKey, scale: u32, width: u32, late: bool) -> LoadedIcon {
        let icon = pixels(width.max(1), 1, 0x40).pixels;
        let image = icon.filter(|_| width > 0);
        let image = image.and_then(|image| DecodedPicture::from_pixels(image, width));
        LoadedIcon {
            key,
            scale: Scale::from_120ths(120 * scale),
            image,
            late,
        }
    }

    fn icon_width(m: &NotifView, id: u32) -> Option<i32> {
        image_of(m, id).map(DecodedPicture::width)
    }

    /// Pixels are scaled for the output, and again when that changes; what is
    /// kept of them is no more than a card can show.
    ///
    /// Mutation check: have `ready` pass them on as they are, or `wants_icon`
    /// ignore the scale.
    #[test]
    fn pixels_an_app_sent_are_drawn_for_the_outputs_scale() {
        let mut card = mk("chat", 7);
        card.icon = pixels(1500, 1000, 0x50);
        let (mut m, mock) = view_with(vec![card]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        let kept = m.stack.card(7).expect("up").n.icon.pixels.clone();
        assert_eq!(kept.map(|pixels| pixels.width()), Some(80));
        let mut widths = vec![icon_width(&m, 7)];
        for scale in [1, 2, 2, 100, 0] {
            update(&mut m, at_scale(scale));
            widths.push(icon_width(&m, 7));
        }
        assert_eq!(widths, [20, 20, 40, 40, 80, 20].map(Some));
        // A popup the user is done with keeps neither.
        let generation = m.stack.card(7).and_then(|card| card.timer).expect("armed");
        update(&mut m, NotifMsg::Expired { id: 7, generation });
        assert!(image_of(&m, 7).is_none());
        assert_eq!(m.stack.history()[0].icon, Icon::default());
    }

    /// Mutation check: ask for every card there is, or anew with every update;
    /// or take whatever comes for the card's own.
    #[test]
    fn only_cards_on_screen_ask_for_their_icons_and_once() {
        let named = |id: u32| {
            let mut card = mk(&format!("app{id}"), id);
            card.icon = Icon::named("/icon.png");
            card
        };
        let (m, mock) = view_with(Vec::new());
        let (mut m, asked) = with_asked(m);
        reseed(&mut m, &mock, (1..=5).map(named).collect());
        assert!(by_id(&view(&m), "notif_glyph_5").is_some(), "up at once");
        update(&mut m, hover(5, true));
        assert_eq!(asked.take(), [[(5, 1), (4, 1), (3, 1), (2, 1)]]);
        update(&mut m, loaded(k(5), 1, 3));
        assert!(by_id(&view(&m), "notif_icon_5").is_some());
        update(&mut m, loaded(k(4), 1, 0));
        assert!(by_id(&view(&m), "notif_glyph_4").is_some());
        assert!(asked.take().is_empty(), "the other two are on their way");
        // One goes: the next on screen has its turn.
        update(&mut m, NotifMsg::Dismiss(k(5)));
        assert_eq!(asked.take(), [[(3, 1), (2, 1), (1, 1)]]);
        // Another output. What was made for the first is of no use.
        update(&mut m, at_scale(2));
        update(&mut m, loaded(k(3), 1, 9));
        assert_eq!(asked.take(), [[(4, 2), (3, 2), (2, 2), (1, 2)]]);
        assert_eq!(icon_width(&m, 3), None);
        drop(m);
        assert_eq!(asked.take(), [Vec::new()], "nothing more is wanted");
    }

    /// The pause `cmd` is, before a card asks for its icon again.
    fn rests(cmd: Cmd<NotifMsg>) -> Option<(Duration, NotifMsg)> {
        match cmd {
            Cmd::After(pause, then) => Some((pause, then())),
            _ => None,
        }
    }

    /// Mutation check: take a late icon for one that cannot be drawn; ask again
    /// at once, or for ever; or let what came instead replace a picture before
    /// asking is over.
    #[test]
    fn a_late_icon_is_asked_for_again_a_few_times() {
        let named = |update: u64| {
            let mut card = mk("player", 7);
            card.icon = Icon::named("/cover.png");
            card.key.seq += update;
            card
        };
        let (m, mock) = view_with(Vec::new());
        let (mut m, asked) = with_asked(m);
        reseed(&mut m, &mock, vec![named(0)]);
        asked.take();
        // Late once, with nothing in its stead, and then there.
        let (pause, again) = rests(update(&mut m, late(k(7), 1, 0))).expect("a pause");
        assert_eq!(pause, LATE_PAUSES[0]);
        reseed(&mut m, &mock, vec![named(0)]);
        update(&mut m, hover(7, true));
        assert!(asked.take().is_empty(), "not before the pause is over");
        update(&mut m, again);
        assert_eq!(asked.take(), [[(7, 1)]]);
        assert!(rests(update(&mut m, loaded(k(7), 1, 3))).is_none());
        assert_eq!(icon_width(&m, 7), Some(3));
        // An update whose icon is never in time keeps that picture, whatever
        // else there is of it, until there is no more asking. (It is asked for
        // by the first version that had it.)
        let key = k(7);
        reseed(&mut m, &mock, vec![named(1)]);
        for pause in LATE_PAUSES {
            assert_eq!(asked.take(), [[(7, 1)]]);
            let (waits, again) = rests(update(&mut m, late(key, 1, 9))).expect("a pause");
            assert_eq!((waits, icon_width(&m, 7)), (pause, Some(3)));
            update(&mut m, again);
        }
        assert_eq!(asked.take(), [[(7, 1)]]);
        assert!(rests(update(&mut m, late(key, 1, 9))).is_none());
        assert_eq!(icon_width(&m, 7), Some(9));
        reseed(&mut m, &mock, vec![named(1)]);
        assert!(asked.take().is_empty(), "that was the last time");
        // And with nothing else, the old one goes too: it may be Alice's, and
        // the text Bob's by now.
        reseed(&mut m, &mock, vec![named(2)]);
        for _ in 0..=LATE_PAUSES.len() {
            if let Some((_, again)) = rests(update(&mut m, late(key, 1, 0))) {
                assert_eq!(icon_width(&m, 7), Some(9), "until then");
                update(&mut m, again);
            }
        }
        assert_eq!(icon_width(&m, 7), None);
    }

    /// Mutation check: have `sync_icons` ask a loader that is not there.
    #[test]
    fn without_a_loader_a_card_shows_the_pixels_behind_its_names() {
        let mut card = mk("chat", 7);
        card.icon = pixels(40, 40, 0x50);
        card.icon.names = vec!["mail".into()];
        let (mut m, mock) = view_with(Vec::new());
        reseed(&mut m, &mock, vec![card]);
        assert_eq!(icon_width(&m, 7), Some(20));
    }

    /// Mutation check: have `Card::succeed` start without a picture, or keep
    /// one that is another app's, another daemon's or of another icon; or go by
    /// the file's name alone, or never by a theme's; or have `draw` keep it when
    /// the update has none.
    #[test]
    fn an_updated_card_shows_its_old_icon_until_its_own_is_there() {
        let named = |update: u64| {
            let mut card = mk("player", 7);
            card.icon = Icon::named("/cover.png");
            card.key.seq += update;
            card
        };
        let (m, mock) = view_with(Vec::new());
        let (mut m, asked) = with_asked(m);
        reseed(&mut m, &mock, vec![named(0)]);
        update(&mut m, loaded(k(7), 1, 3));
        asked.take();
        // The same one again: nothing to do.
        reseed(&mut m, &mock, vec![named(0)]);
        assert_eq!((asked.take(), icon_width(&m, 7)), (vec![], Some(3)));
        reseed(&mut m, &mock, vec![named(1)]);
        assert_eq!(asked.take(), [[(7, 1)]]);
        assert_eq!(icon_width(&m, 7), Some(3), "until then");
        let key = named(1).key;
        update(&mut m, loaded(key, 1, 5));
        assert_eq!(icon_width(&m, 7), Some(5));
        // The file is gone when the output changes, and then for an update.
        update(&mut m, at_scale(2));
        update(&mut m, loaded(key, 2, 0));
        assert_eq!(icon_width(&m, 7), Some(5));
        reseed(&mut m, &mock, vec![named(2)]);
        update(&mut m, loaded(named(2).key, 2, 0));
        assert_eq!(icon_width(&m, 7), None);
        // Another app's card, or another daemon's.
        for (app, instance) in [("mail", 0), ("player", 1)] {
            reseed(&mut m, &mock, Vec::new());
            reseed(&mut m, &mock, vec![named(0)]);
            update(&mut m, loaded(k(7), 2, 3));
            assert_eq!(icon_width(&m, 7), Some(3));
            let mut other = named(1);
            other.app_name = app.into();
            other.key.instance += instance;
            reseed(&mut m, &mock, vec![other]);
            assert_eq!(icon_width(&m, 7), None, "{app} {instance}");
        }
        // Another picture, or the same file for another summary, may be of
        // somebody else. A theme's icon is the same whatever is said beside it.
        for (before, after, summary, kept) in [
            ("/alice.png", "/bob.png", "the same", false),
            ("/avatar.png", "/avatar.png", "Bob", false),
            ("/avatar.png", "/avatar.png", "the same", true),
            ("audio-volume-high", "audio-volume-high", "Volume 40%", true),
            ("audio-volume-high", "audio-volume-low", "the same", false),
        ] {
            let with = |update: u64, icon: &str, summary: &str| {
                let mut card = named(update);
                card.icon = Icon::named(icon);
                card.summary = summary.into();
                card
            };
            reseed(&mut m, &mock, Vec::new());
            reseed(&mut m, &mock, vec![with(0, before, "the same")]);
            update(&mut m, loaded(k(7), 2, 3));
            reseed(&mut m, &mock, vec![with(1, after, summary)]);
            let shown = icon_width(&m, 7).is_some();
            assert_eq!(shown, kept, "{before} {after} {summary}");
        }
    }

    #[test]
    fn only_the_newest_cards_show_and_only_they_are_timed() {
        let apps = ["a", "b", "c", "d", "e", "f"];
        let cards: Vec<Notification> = (1u32..=6).map(|id| mk(apps[id as usize - 1], id)).collect();
        let (mut m, mock) = view_with(Vec::new());
        let cmd = reseed(&mut m, &mock, cards);
        assert_eq!(m.stack.visible().len(), 6);
        assert_eq!(m.shown().len(), MAX_SHOWN);
        let mut timed: Vec<u32> = armed(&cmd).iter().map(|t| t.0).collect();
        timed.sort_unstable();
        let mut shown: Vec<u32> = m.shown().iter().map(|n| n.key.id).collect();
        shown.sort_unstable();
        assert_eq!(timed, shown, "a card off screen must not time out unseen");
        // When a shown card leaves, the next one moves up and starts its clock.
        let gone = m.shown()[0].key.id;
        let cmd = feed(&mut m, &mock, NotifUpdate::Removed(k(gone)));
        assert_eq!(armed(&cmd).len(), 1);
    }

    /// The ids of the cards on screen, newest first.
    fn on_screen(m: &NotifView) -> Vec<u32> {
        m.shown().iter().map(|n| n.key.id).collect()
    }

    /// Cards with room for fewer than four: the rest wait, unseen, untimed and
    /// held, until there is room.
    ///
    /// Mutation check: have `fitting` count to `MAX_SHOWN`, leave the gap or
    /// the first card's exception out of it, or forget in `laid` how tall a
    /// card that waits is.
    #[test]
    fn a_card_that_does_not_fit_waits_like_a_fifth() {
        let cards: Vec<Notification> = (1u32..=4).map(|id| mk(&format!("app{id}"), id)).collect();
        let (mut m, mock) = view_with(Vec::new());
        reseed(&mut m, &mock, cards.clone());
        assert_eq!(
            on_screen(&m),
            [4, 3, 2, 1],
            "a frame says how tall they are"
        );
        let four = [(4, 100.0), (3, 100.0), (2, 100.0), (1, 100.0)];
        // Three and the gaps between them need 316 px.
        let cmd = update(&mut m, laid(1, 316.0, &four));
        assert_eq!(on_screen(&m), [4, 3, 2]);
        assert!(armed(&cmd).is_empty());
        assert_eq!(m.stack.card(1).expect("up").timer, None);
        assert_eq!(mock.holds(), [(1, true)]);
        assert!(by_id(&view(&m), "notif_1").is_none());
        // The frame without it does not bring it back.
        update(&mut m, laid(1, 316.0, &four[..3]));
        assert_eq!(on_screen(&m), [4, 3, 2]);
        // Another output, or a bar that comes: less room, and then more.
        update(&mut m, laid(1, 315.0, &four[..3]));
        assert_eq!(on_screen(&m), [4, 3]);
        update(&mut m, laid(1, 99.0, &four[..2]));
        assert_eq!(on_screen(&m), [4], "one, however tall");
        let cmd = update(&mut m, laid(1, 424.0, &four[..1]));
        assert_eq!(on_screen(&m), [4, 3, 2, 1]);
        let mut timed: Vec<u32> = armed(&cmd).iter().map(|t| t.0).collect();
        timed.sort_unstable();
        assert_eq!(timed, [1, 2, 3], "their clocks start as they appear");
        assert!(
            mock.holds()
                .ends_with(&[(1, false), (2, false), (3, false)])
        );
        // One grows as its app updates it.
        let mut grown = cards[2].clone();
        grown.key.seq = 9;
        mock.set_active(vec![grown]);
        feed(&mut m, &mock, NotifUpdate::Added(k(3)));
        assert_eq!(on_screen(&m), [3, 4, 2, 1], "as tall as it was, so far");
        let grown = [(3, 101.0), (4, 100.0), (2, 100.0), (1, 100.0)];
        update(&mut m, laid(1, 424.0, &grown));
        assert_eq!(on_screen(&m), [3, 4, 2]);
        // One goes, and there is room again.
        update(&mut m, NotifMsg::Dismiss(k(4)));
        assert_eq!(on_screen(&m), [3, 2, 1]);
    }

    #[test]
    fn a_card_pushed_off_screen_loses_its_timer_and_hover() {
        let apps = ["a", "b", "c", "d", "e"];
        let cards: Vec<Notification> = (1u32..=5).map(|id| mk(apps[id as usize - 1], id)).collect();
        let (mut m, mock) = view_with(cards.clone());
        // Four on screen, the oldest hovered.
        let oldest = cards[0].key.id;
        let (_, first, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(k(oldest))))[0];
        for card in &cards[1..MAX_SHOWN] {
            feed(&mut m, &mock, NotifUpdate::Added(k(card.key.id)));
        }
        update(
            &mut m,
            NotifMsg::Hover {
                id: oldest,
                hovered: true,
            },
        );
        // A fifth pushes the hovered one off screen: no pointer-leave will
        // ever arrive for it, so it must not stay "hovered".
        feed(
            &mut m,
            &mock,
            NotifUpdate::Added(k(cards[MAX_SHOWN].key.id)),
        );
        assert!(!m.shown().iter().any(|n| n.key.id == oldest));
        let pushed = m.stack.card(oldest).expect("still up");
        assert!(!pushed.hovered && pushed.timer.is_none());
        // A shown card leaves; the pushed card returns and gets a fresh clock.
        let leaving = m.shown()[0].key.id;
        let cmd = feed(&mut m, &mock, NotifUpdate::Removed(k(leaving)));
        let rearmed: Vec<(u32, u64)> = armed(&cmd).iter().map(|t| (t.0, t.1)).collect();
        assert_eq!(rearmed.len(), 1);
        assert_eq!(rearmed[0].0, oldest);
        assert_ne!(rearmed[0].1, first);
    }

    #[test]
    fn an_off_screen_card_does_not_expire_unseen() {
        let apps = ["a", "b", "c", "d", "e"];
        let cards: Vec<Notification> = (1u32..=5).map(|id| mk(apps[id as usize - 1], id)).collect();
        let (mut m, mock) = view_with(cards.clone());
        let (id, generation, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(k(1))))[0];
        for card in &cards[1..] {
            feed(&mut m, &mock, NotifUpdate::Added(k(card.key.id)));
        }
        assert!(
            !m.shown().iter().any(|n| n.key.id == 1),
            "pushed off screen"
        );
        update(&mut m, NotifMsg::Expired { id, generation });
        assert!(
            m.stack.visible().iter().any(|n| n.key.id == 1),
            "its old timer is stale: it waits its turn"
        );
    }

    /// The text a body shows.
    fn shown_text(body: &str) -> String {
        read_body(body, MAX_BODY_CHARS).0
    }

    /// Each run of a body that has a look: its text, and whether that is
    /// bold, italic and underlined.
    fn shown_looks(body: &str) -> Vec<(String, [bool; 3])> {
        let (text, looks) = read_body(body, MAX_BODY_CHARS);
        looks
            .iter()
            .map(|l| {
                let flags = [l.weight == Some(700.0), l.italic, l.underline];
                (text[l.range.clone()].to_string(), flags)
            })
            .collect()
    }

    #[test]
    fn a_cut_body_never_ends_inside_markup() {
        // A tag shows nothing, so it is never what the cut falls in.
        let pad = "x".repeat(MAX_BODY_CHARS - 2);
        let body = format!("{pad}<i>long</i>");
        assert_eq!(shown_text(&body), format!("{pad}lo…"));
        assert_eq!(
            shown_looks(&body),
            [("lo".to_string(), [false, true, false])]
        );
        // An entity is one character: whole, or not there.
        assert_eq!(shown_text(&format!("{pad}a&amp;b")), format!("{pad}a&…"));
        assert_eq!(shown_text(&format!("{pad}ab&amp;c")), format!("{pad}ab…"));
    }

    /// Mutation check: go by `left` being used up, or stop reading there.
    #[test]
    fn a_cut_body_says_that_there_is_more() {
        for (body, shown) in [
            ("abc", "abc"),
            ("<b>abc</b><br> \n&#32;<img alt=''>", "abc"),
            ("abcd", "abc…"),
            ("abc   \n<i>d</i>", "abc…"),
            ("ab cd", "ab…"),
            ("ab<img alt='cd'>", "abc…"),
            ("abc<img alt='d'>", "abc…"),
        ] {
            assert_eq!(read_body(body, 3).0, shown, "{body:?}");
        }
    }

    /// What does not show is bounded too: tags without end, tags of any
    /// length, and what only looks like an entity.
    ///
    /// Mutation check: drop the `truncate(MAX_RUNS)`.
    #[test]
    fn hidden_markup_cannot_grow_a_body() {
        let tags = format!("{}text", "<b>".repeat(100_000));
        assert_eq!(
            shown_looks(&tags),
            [("text".to_string(), [true, false, false])]
        );
        let long = format!("<span x='{}'>text</span>", "x".repeat(100_000));
        assert_eq!(
            read_body(&long, MAX_BODY_CHARS),
            ("text".to_string(), Vec::new())
        );
        // No more runs are styled, and none runs on for that.
        let looks = shown_looks(&"<b>w</b> ".repeat(2 * MAX_RUNS));
        assert_eq!(looks.len(), MAX_RUNS);
        assert!(looks.iter().all(|(text, _)| text == "w"));
        let fake = "&bogus1;".repeat(1000);
        assert_eq!(shown_text(&fake), format!("{}…", &fake[..MAX_BODY_CHARS]));
        assert_eq!(
            shown_text(&"<".repeat(100_000)),
            format!("{}…", "<".repeat(MAX_BODY_CHARS))
        );
    }

    /// Mutation check: have `MarkupRuns::close` take the innermost tag
    /// whatever its name.
    #[test]
    fn a_closing_tag_ends_the_tag_of_its_name() {
        assert_eq!(
            shown_looks("<b>x<i>y</b>z</i>w"),
            [
                ("x".to_string(), [true, false, false]),
                ("y".to_string(), [true, true, false]),
                ("z".to_string(), [false, true, false]),
            ]
        );
    }

    /// Mutation check: push `decoded` as it is in `show_one`.
    #[test]
    fn an_entity_cannot_bring_in_a_control_character() {
        assert_eq!(shown_text("a&#0;b&#27;c&#x9;d&#133;e"), "a b c d e");
        assert_eq!(shown_text("a&#10;b"), "a\nb");
        assert_eq!(shown_text("<img alt='a&#7;b'>"), "a b");
    }

    /// Mutation check: have `markup_attributes` end at a value without
    /// quotes, or `tag_end` at any `>`.
    #[test]
    fn an_images_description_is_found_among_its_attributes() {
        for image in [
            r#"<img src=cat.png alt="A cat">"#,
            r#"<img src=x?a=b width = 3 ALT = 'A cat' />"#,
            r#"<img hidden alt="A cat">"#,
            "<img\tsrc=x\nalt='A cat'>",
        ] {
            assert_eq!(shown_text(image), "A cat", "{image}");
        }
        assert_eq!(shown_text("<img alt=cat src=x>s"), "cats");
        assert_eq!(shown_text(r#"<img alt="a > b">, c"#), "a > b, c");
        // A quote without an end takes nothing with it.
        assert_eq!(
            shown_text(r#"<a href="x>one</a> "two""#),
            r#"<a href="x>one "two""#
        );
    }

    /// Mutation check: drop the `trim_end`, or let `show_one` start with a
    /// space.
    #[test]
    fn a_body_with_nothing_to_see_has_no_label() {
        for body in [
            "",
            "  ",
            "<b></b>",
            "<i> </i>",
            "<br>&#10;<p> </p>",
            "<img src='x'>",
        ] {
            let mut card = mk("mail", 7);
            card.body = body.into();
            let (mut m, mock) = view_with(vec![card]);
            feed(&mut m, &mock, NotifUpdate::Added(k(7)));
            assert!(by_id(&view(&m), "notif_text_7").is_none(), "{body:?}");
        }
        assert_eq!(
            shown_looks(" <b> x </b> "),
            [("x".to_string(), [true, false, false])]
        );
    }

    /// Bodies put together at random from text, tags, and what is nearly
    /// either, against a plain count of the tags open at each character.
    #[test]
    fn any_body_shows_its_text_in_its_looks() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut pick = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        const TEXT: [(&str, &str); 15] = [
            ("word", "word"),
            ("\u{e9}\u{1f600}", "\u{e9}\u{1f600}"),
            ("&amp;", "&"),
            ("&lt;b&gt;", "<b>"),
            ("&#27;.", " ."),
            ("&#99999999;", "&#99999999;"),
            ("&#+65;", "&#+65;"),
            ("&nbsp", "&nbsp"),
            ("a < 5", "a < 5"),
            ("<ann@x.org>", "<ann@x.org>"),
            ("\u{0}.", " ."),
            ("\r\n.", "\n."),
            ("<br/>.", "\n."),
            ("<img src=x alt='a > b'>", "a > b"),
            ("<b", "<b"),
        ];
        const OPEN: [&str; 4] = ["b", "i", "u", "a"];
        for _ in 0..5_000 {
            // A first character, so that nothing is trimmed off the front.
            let mut body = "|".to_string();
            let mut expected = vec![('|', [false; 3])];
            let mut open = [0usize; 4];
            for _ in 0..pick(60) {
                match pick(3) {
                    0 => {
                        let (source, text) = TEXT[pick(TEXT.len())];
                        body.push_str(source);
                        // So that what comes next is no part of it.
                        body.push('|');
                        let look = [open[0] > 0, open[1] > 0, open[2] + open[3] > 0];
                        expected.extend(text.chars().chain(['|']).map(|c| (c, look)));
                    }
                    1 if open.iter().sum::<usize>() < 64 => {
                        let tag = pick(OPEN.len());
                        open[tag] += 1;
                        body.push_str(&format!("<{}>", OPEN[tag]));
                    }
                    _ => {
                        let tag = pick(OPEN.len());
                        open[tag] = open[tag].saturating_sub(1);
                        body.push_str(&format!("</{}>", OPEN[tag].to_uppercase()));
                    }
                }
            }
            let behind = expected.split_off(expected.len().min(MAX_BODY_CHARS));
            while expected.last().is_some_and(|(c, _)| c.is_whitespace()) {
                expected.pop();
            }
            if behind.iter().any(|(c, _)| !c.is_whitespace()) {
                expected.push(('…', [false; 3]));
            }
            let (text, looks) = read_body(&body, MAX_BODY_CHARS);
            let mut plain_from = 0;
            let mut got: Vec<(char, [bool; 3])> = Vec::new();
            for look in &looks {
                assert!(plain_from <= look.range.start && !look.range.is_empty());
                got.extend(
                    text[plain_from..look.range.start]
                        .chars()
                        .map(|c| (c, [false; 3])),
                );
                let flags = [look.weight.is_some(), look.italic, look.underline];
                got.extend(text[look.range.clone()].chars().map(|c| (c, flags)));
                plain_from = look.range.end;
            }
            got.extend(text[plain_from..].chars().map(|c| (c, [false; 3])));
            assert!(looks.len() < MAX_RUNS, "the count below is of every run");
            assert_eq!(got, expected, "{body}");
        }
    }

    /// Bytes at random, mostly of the kind markup is made of; and long runs of
    /// one thing, which take minutes if any of it is read again and again.
    ///
    /// Mutation check: have `tag_end` read on past a `<`.
    #[test]
    fn no_body_breaks_or_stalls_the_reader() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        const PARTS: [&str; 24] = [
            "<", ">", "/", "&", "#", ";", "x", "=", "'", "\"", " ", "\n", "\r", "\t", "\u{0}",
            "\u{20ac}", "b", "a", "img", "alt", "span", "size", "27", "\u{3000}",
        ];
        for _ in 0..50_000 {
            let mut body = String::new();
            for _ in 0..24 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                body.push_str(PARTS[(state % PARTS.len() as u64) as usize]);
            }
            let (text, looks) = read_body(&body, 12);
            assert!(text.trim_end_matches('…').chars().count() <= 12);
            assert!(
                !text.chars().any(|c| c != '\n' && c.is_control()),
                "{body:?}"
            );
            assert_eq!(text, text.trim());
            for look in looks {
                assert!(!text[look.range].is_empty(), "{body:?}");
            }
        }
        let started = Instant::now();
        for part in [
            "<",
            "&",
            "<b>",
            "</b>",
            "<b></b>",
            "<a x='",
            "<p x='>'>",
            " ",
            "&#32;",
            "\r",
        ] {
            read_body(&part.repeat((1 << 20) / part.len()), usize::MAX);
        }
        read_body(&format!("<a {}>", "x=y ".repeat(1 << 18)), usize::MAX);
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    /// The keys of the parts of `n`'s card: ×'s row, the body and each button.
    fn part_keys(n: &Notification) -> Vec<String> {
        let (mut m, mock) = view_with(vec![n.clone()]);
        feed(&mut m, &mock, NotifUpdate::Added(n.key));
        let v = view(&m);
        let card = by_id(&v, "notif_7").expect("shown");
        assert_eq!(card.key, Some(7u64.into()), "the hover stays");
        // A button goes with its row, so that one's key counts too.
        let of = |part: &View<NotifMsg>| format!("{:?}", part.key.as_ref().expect("keyed"));
        let mut keys: Vec<_> = card.children.iter().take(2).map(of).collect();
        for row in card.children.iter().skip(2) {
            let buttons = row.children.iter();
            keys.extend(buttons.map(|button| of(row) + &of(button)));
        }
        let distinct: std::collections::BTreeSet<_> = keys.iter().collect();
        assert_eq!(distinct.len(), keys.len(), "{keys:?}");
        keys
    }

    /// The table under "Presses" in the module's own doc: a part of a card
    /// keeps its node, and with that a press on it, exactly as long as it says
    /// the same and the card is the same app's.
    ///
    /// Mutation check: make any part's key of more (`key.seq`) or of less (no
    /// app name, no instance, no action, no label).
    #[test]
    fn a_part_of_an_updated_card_is_the_same_while_it_says_the_same() {
        let mut card = mk("mail", 7);
        card.body = "<a href='x'>link</a>".into();
        let reply = |label: &str| NotificationAction {
            key: "reply".into(),
            label: label.into(),
        };
        card.actions.extend([reply("Reply"), action("mute")]);
        let before = part_keys(&card);
        let after = |change: &dyn Fn(&mut Notification)| {
            let mut next = card.clone();
            next.key.seq += 1;
            next.summary = "another".into();
            next.body = "text".into();
            change(&mut next);
            let keys = part_keys(&next);
            before
                .iter()
                .map(|key| keys.contains(key))
                .collect::<Vec<_>>()
        };
        assert_eq!(after(&|_| ()), [true; 4]);
        assert_eq!(after(&|n| n.app_name = "bank".into()), [false; 4]);
        assert_eq!(after(&|n| n.key.instance += 1), [false; 4]);
        // The default action: its label, its key, and whether there is one.
        let other = |n: &mut Notification| n.actions[0].label = "Delete".into();
        assert_eq!(after(&other), [true, false, true, true]);
        let without = |n: &mut Notification| drop(n.actions.remove(0));
        assert_eq!(after(&without), [true, false, true, true]);
        // The buttons, wherever they are in the row.
        assert_eq!(after(&|n| n.actions.swap(1, 2)), [true; 4]);
        let relabelled = |n: &mut Notification| n.actions[1] = reply("Delete");
        assert_eq!(after(&relabelled), [true, true, false, true]);
        let rekeyed = |n: &mut Notification| n.actions[1].key = "delete".into();
        assert_eq!(after(&rekeyed), [true, true, false, true]);
        // The same one twice is two buttons.
        assert_eq!(after(&|n| n.actions.push(reply("Reply"))), [true; 4]);
    }

    #[test]
    fn untrusted_text_is_bounded_and_stripped() {
        let long = "x".repeat(10_000);
        assert_eq!(clamp_line(&long).chars().count(), MAX_LINE_CHARS);
        assert_eq!(clamp_line("a\nb\u{7}c"), "a b c");
        assert_eq!(shown_text(&long).chars().count(), MAX_BODY_CHARS + 1);
        assert_eq!(shown_text("  one\ntwo\u{7}  "), "one\ntwo");
    }

    #[test]
    fn the_input_region_is_the_cards_and_never_their_gaps() {
        assert_eq!(input_region(None, &[]), None);
        let stack = Rect::new(0.0, 0.0, 380.0, 216.0);
        assert_eq!(input_region(Some(stack), &[]), Some(Vec::new()));
        let cards = [
            Rect::new(0.0, 0.0, 380.0, 100.0),
            Rect::new(0.0, 108.0, 380.0, 100.0),
        ];
        assert_eq!(input_region(Some(stack), &cards), Some(cards.to_vec()));
        let empty = [Rect::new(0.0, 0.0, 380.0, 0.0)];
        assert_eq!(input_region(Some(stack), &empty), Some(Vec::new()));
        assert_eq!(card_id("notif_7"), Some(7));
        assert_eq!(card_id("notif_4294967295"), Some(u32::MAX));
        for part in [
            "notif_body_7",
            "notif_close_7",
            "notif_",
            "notifications",
            "notif_7x",
        ] {
            assert_eq!(card_id(part), None, "{part}");
        }
    }

    #[test]
    fn the_surface_is_a_keyboardless_top_right_overlay() {
        let SurfaceSpec { role, size, .. } = spec();
        let Role::Layer(layer) = role else {
            panic!("the stack must be a layer surface");
        };
        assert_eq!(size, SURFACE_SIZE);
        assert_eq!(layer.exclusive_zone, 0);
        assert_eq!(
            layer.keyboard,
            zwlr_layer_surface_v1::KeyboardInteractivity::None
        );
        assert_eq!(
            layer.anchor,
            zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Right
        );
    }

    fn by_id<'a>(v: &'a View<NotifMsg>, id: &str) -> Option<&'a View<NotifMsg>> {
        if v.props.str(icedtea_ui::view::PropName::Id) == Some(id) {
            return Some(v);
        }
        v.children.iter().find_map(|c| by_id(c, id))
    }

    #[test]
    fn a_retired_popup_stays_retired_through_a_reseed() {
        let (mut m, mock) = view_with(vec![mk("mail", 7), mk("chat", 8)]);
        let (_, generation, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(k(7))))[0];
        feed(&mut m, &mock, NotifUpdate::Added(k(8)));
        update(&mut m, NotifMsg::Expired { id: 7, generation });
        // A reconnect or a reopened surface seeds the same set again.
        let active = mock.active();
        let cmd = reseed(&mut m, &mock, active);
        let shown: Vec<u32> = m.shown().iter().map(|n| n.key.id).collect();
        assert_eq!(shown, vec![8], "a timed-out popup must not pop up again");
        assert!(
            armed(&cmd).is_empty(),
            "the card still up keeps its running clock"
        );
        assert_eq!(m.stack.history().len(), 2, "both stay live");
    }

    #[test]
    fn a_reused_id_is_a_new_notification() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (_, generation, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(k(7))))[0];
        update(&mut m, NotifMsg::Expired { id: 7, generation });
        // The daemon restarted and counts from 1 again: id 7 is someone else.
        let mut other = mk("chat", 7);
        other.key.seq += 1;
        let cmd = reseed(&mut m, &mock, vec![other]);
        assert_eq!(m.shown().len(), 1);
        assert_eq!(armed(&cmd).len(), 1, "it starts its own clock");
    }

    #[test]
    fn a_replaced_card_pops_up_again() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (_, generation, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(k(7))))[0];
        update(&mut m, NotifMsg::Expired { id: 7, generation });
        assert!(m.shown().is_empty());
        let mut replaced = mk("mail", 7);
        replaced.summary = "3 new messages".into();
        replaced.key.seq += 1;
        mock.set_active(vec![replaced.clone()]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        assert_eq!(m.shown().len(), 1);
        reseed(&mut m, &mock, vec![replaced]);
        assert_eq!(m.shown().len(), 1, "the replacement was never retired");
    }

    #[test]
    fn plain_ampersands_and_angles_survive_the_clamp() {
        let tail = "y".repeat(MAX_BODY_CHARS);
        let clamped = shown_text(&format!("Q&A: a < b {tail}"));
        assert_eq!(clamped.chars().count(), MAX_BODY_CHARS + 1);
        assert!(clamped.starts_with("Q&A: a < b "), "{clamped}");
        assert!(shown_text(&format!("Q&amp;A {tail}")).starts_with("Q&A "));
    }

    #[test]
    fn a_card_shows_at_most_three_action_buttons() {
        let mut card = mk("chat", 7);
        card.actions = (0..10)
            .map(|i| icedtea_contract::NotificationAction {
                key: format!("k{i}"),
                label: format!("Action {i}"),
            })
            .collect();
        let (mut m, mock) = view_with(vec![card]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        let v = view(&m);
        for index in 0..MAX_ACTIONS {
            assert!(by_id(&v, &format!("notif_action_7_{index}")).is_some());
        }
        assert!(by_id(&v, &format!("notif_action_7_{MAX_ACTIONS}")).is_none());
    }

    /// A forwarder over `cmds` with the daemon up, and the queue it would work
    /// off.
    fn forwarder(
        cmds: Arc<dyn NotifierCommands + Send + Sync>,
    ) -> (Forwarder, Receiver<NotifUpdate>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut forwarder = Forwarder::new(Bridge::new(cmds, tx));
        forwarder.deliver(NotifUpdate::Up);
        (forwarder, rx)
    }

    /// Open a surface: its number and inbox.
    fn open(forwarder: &Forwarder) -> (u64, Inbox<NotifMsg>) {
        let (inbox, sender) = Inbox::<NotifMsg>::new().expect("inbox");
        let surface = forwarder.bridge.attach(sender).expect("attached");
        (surface, inbox)
    }

    /// What has reached a surface: `seed` with its cards, or the message.
    fn received(inbox: &Inbox<NotifMsg>) -> Vec<String> {
        std::iter::from_fn(|| inbox.try_recv())
            .map(|msg| match msg {
                NotifMsg::Seed(seed) => {
                    let ids: Vec<u32> = seed.active.iter().map(|n| n.key.id).collect();
                    format!("seed {ids:?}")
                }
                NotifMsg::Arrived(card) => format!("arrived {}", card.key.id),
                NotifMsg::Closed(key) => format!("closed {}", key.id),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn updates_reach_the_live_surface_only_and_after_its_seed() {
        let mock = Arc::new(MockNotifier::with_active(vec![mk("mail", 7)]));
        let (mut f, queue) = forwarder(mock);
        // No surface: dropped, never queued.
        f.deliver(NotifUpdate::Added(k(7)));
        let (first, inbox) = open(&f);
        assert_eq!(
            queue.try_recv(),
            Ok(NotifUpdate::Stale),
            "asks for its seed"
        );
        f.deliver(NotifUpdate::Added(k(7)));
        assert_eq!(received(&inbox), ["seed [7]"], "which has 7 in it already");
        f.deliver(NotifUpdate::Added(k(7)));
        f.deliver(NotifUpdate::Removed(k(7)));
        assert_eq!(received(&inbox), ["arrived 7", "closed 7"]);
        // A newer surface: the old one ending does not take it down.
        let (second, newer) = open(&f);
        f.bridge.detach(first);
        f.deliver(NotifUpdate::Removed(k(7)));
        assert_eq!(received(&newer), ["seed [7]"]);
        f.bridge.detach(second);
        f.deliver(NotifUpdate::Removed(k(7)));
        assert!(received(&newer).is_empty() && received(&inbox).is_empty());
    }

    #[test]
    fn a_reseed_rereads_do_not_disturb() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        update(&mut m, NotifMsg::Dnd(true));
        // The daemon restarted with DND off.
        let active = mock.active();
        reseed(&mut m, &mock, active);
        assert_eq!(m.shown().len(), 1, "a stale DND flag must not hide it");
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        assert_eq!(m.shown().len(), 1);
    }

    #[test]
    fn a_reopened_surface_remembers_retired_popups() {
        let mock = Arc::new(MockNotifier::with_active(vec![mk("mail", 7)]));
        let kept = Kept::default();
        let mut first = seeded_view(&mock, kept.clone());
        let (_, generation, _) = armed(&feed(&mut first, &mock, NotifUpdate::Added(k(7))))[0];
        update(&mut first, NotifMsg::Expired { id: 7, generation });
        drop(first);
        // The compositor closed the surface; its successor seeds afresh.
        let mut second = seeded_view(&mock, kept);
        let active = mock.active();
        reseed(&mut second, &mock, active);
        assert!(second.shown().is_empty(), "its popup was already seen");
        assert_eq!(second.stack.history().len(), 1);
    }

    #[test]
    fn a_seen_card_announced_again_after_dnd_stays_retired() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (_, generation, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(k(7))))[0];
        update(&mut m, NotifMsg::Expired { id: 7, generation });
        feed(&mut m, &mock, NotifUpdate::DndChanged(true));
        feed(&mut m, &mock, NotifUpdate::Suppressed(k(7)));
        feed(&mut m, &mock, NotifUpdate::DndChanged(false));
        // DND lifts: the daemon re-announces the card as it was.
        let again = mk("mail", 7);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        assert!(m.shown().is_empty(), "its popup was already seen");
        // And a later reseed keeps it retired.
        reseed(&mut m, &mock, vec![again.clone()]);
        assert!(m.shown().is_empty());
        // A real replacement (new content) does pop up.
        let mut replaced = again;
        replaced.body = "new text".into();
        replaced.key.seq += 1;
        mock.set_active(vec![replaced]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        assert_eq!(m.shown().len(), 1);
    }

    /// The ids on screen, newest first.
    fn shown_ids(m: &NotifView) -> Vec<u32> {
        m.shown().iter().map(|n| n.key.id).collect()
    }

    /// Show `id` from `mock`'s active set and let its popup time out.
    fn expire(m: &mut NotifView, mock: &Arc<MockNotifier>, id: u32) {
        feed(m, mock, NotifUpdate::Added(k(id)));
        let generation = m.stack.card(id).and_then(|card| card.timer);
        let generation = generation.expect("armed");
        update(m, NotifMsg::Expired { id, generation });
    }

    #[test]
    fn an_unchanged_retired_card_leaves_the_other_popups_alone() {
        let cards: Vec<Notification> = (3..=6).map(|id| mk("mail", id)).collect();
        let (mut m, mock) = view_with(cards.clone());
        expire(&mut m, &mock, 3);
        for id in 4..=6 {
            feed(&mut m, &mock, NotifUpdate::Added(k(id)));
        }
        assert_eq!(shown_ids(&m), vec![6, 5, 4]);
        // DND goes on and off: the daemon re-announces 3 unchanged. It stays
        // put away, and the per-app cap must not take 4's popup on its way
        // through.
        feed(&mut m, &mock, NotifUpdate::Suppressed(k(3)));
        feed(&mut m, &mock, NotifUpdate::Added(k(3)));
        assert_eq!(shown_ids(&m), vec![6, 5, 4]);
        assert!(
            m.stack.history().iter().any(|n| n.key.id == 3),
            "still in the center"
        );

        // A reseed the same: a card put away takes no slot. (7's own popup
        // pushed 4 off, which stays off.)
        let mut newest = mk("mail", 7);
        newest.key.seq = 10;
        expire(&mut m, &mock_with(&mock, newest.clone()), 7);
        assert_eq!(shown_ids(&m), vec![6, 5]);
        let mut seed = cards[1..].to_vec();
        seed.push(newest);
        reseed(&mut m, &mock, seed);
        assert_eq!(shown_ids(&m), vec![6, 5]);
    }

    /// `mock` with `card` added to its active set.
    fn mock_with(mock: &Arc<MockNotifier>, card: Notification) -> Arc<MockNotifier> {
        let mut active = mock.active();
        active.push(card);
        mock.set_active(active);
        Arc::clone(mock)
    }

    #[test]
    fn clicking_a_resident_card_without_a_default_action_keeps_it() {
        let mut card = mk("player", 8);
        card.resident = true;
        card.actions = vec![icedtea_contract::NotificationAction {
            key: "next".into(),
            label: "Next".into(),
        }];
        let (mut m, mock) = view_with(vec![card.clone()]);
        feed(&mut m, &mock, NotifUpdate::Added(k(8)));
        update(&mut m, NotifMsg::Activate(k(8), None));
        assert!(
            mock.dismissed().is_empty(),
            "a resident card is not dismissed"
        );
        assert!(mock.invoked().is_empty());
        assert!(m.shown().is_empty(), "its popup is put away");
        assert!(m.stack.history().iter().any(|n| n.key.id == 8));
        // And it stays put away through a reseed.
        reseed(&mut m, &mock, vec![card]);
        assert!(m.shown().is_empty());
    }

    #[test]
    fn a_reseed_during_dnd_keeps_a_seen_popup_retired() {
        let (mut m, mock) = view_with(vec![mk("mail", 9)]);
        expire(&mut m, &mock, 9);
        mock.set_dnd(true);
        feed(&mut m, &mock, NotifUpdate::DndChanged(true));
        feed(&mut m, &mock, NotifUpdate::Suppressed(k(9)));
        // A reconnect while DND is on: the active set leaves 9 out.
        reseed(&mut m, &mock, Vec::new());
        mock.set_dnd(false);
        feed(&mut m, &mock, NotifUpdate::DndChanged(false));
        feed(&mut m, &mock, NotifUpdate::Added(k(9)));
        assert!(m.shown().is_empty(), "already seen before DND");
    }

    /// Mutation check: drop the `key.seq` test from `Card::succeed`.
    #[test]
    fn a_card_sent_again_during_dnd_pops_up_when_it_lifts() {
        let (mut m, mock) = view_with(vec![mk("timer", 9)]);
        expire(&mut m, &mock, 9);
        feed(&mut m, &mock, NotifUpdate::DndChanged(true));
        feed(&mut m, &mock, NotifUpdate::Suppressed(k(9)));
        // The app sends the very same again; the daemon says nothing of it
        // until DND lifts, and then announces it, sent at a later time.
        let mut again = mk("timer", 9);
        again.key.seq += 5_000;
        mock.set_active(vec![again]);
        feed(&mut m, &mock, NotifUpdate::DndChanged(false));
        feed(&mut m, &mock, NotifUpdate::Added(k(9)));
        assert_eq!(shown_ids(&m), vec![9]);
    }

    /// An update can reach the stack after a seed that holds it already.
    #[test]
    fn a_card_announced_after_the_seed_that_holds_it_is_not_news() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let seeded = reseed(&mut m, &mock, vec![mk("mail", 7)]);
        assert_eq!(armed(&seeded).len(), 1);
        let cmd = feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        assert!(armed(&cmd).is_empty(), "its clock is running");
        let (id, generation, _) = armed(&seeded)[0];
        update(&mut m, NotifMsg::Expired { id, generation });
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        assert!(m.shown().is_empty(), "seen, and nothing new since");
    }

    /// Mutation check: drop either sort, in `apply_snapshot` or in `Forwarder::seed`.
    #[test]
    fn a_card_updated_in_place_is_as_new_as_its_update() {
        let at = |id: u32, ms: u64| {
            let mut card = mk("chat", id);
            card.key.seq = ms;
            card
        };
        // 1 was updated last, at its old place in the daemon's list.
        let active = vec![at(1, 50), at(2, 20), at(3, 30), at(4, 40)];
        let (mut m, mock) = view_with(Vec::new());
        reseed(&mut m, &mock, active.clone());
        assert_eq!(shown_ids(&m), vec![1, 4, 3]);
        // One announced on its own takes its place by time as well.
        let mut late = at(5, 45);
        late.app_name = "mail".into();
        mock.set_active(vec![late]);
        feed(&mut m, &mock, NotifUpdate::Added(k(5)));
        assert_eq!(shown_ids(&m), vec![1, 5, 4, 3]);

        // Nor is it dropped with the oldest of a set too long to keep.
        let mut many: Vec<Notification> = (1..=MAX_NOTIFICATIONS as u32 + 1)
            .map(|id| at(id, u64::from(id)))
            .collect();
        many[0].key.seq = 1_000_000;
        let (mut m, mock) = view_with(Vec::new());
        reseed(&mut m, &mock, many);
        assert_eq!(shown_ids(&m)[0], 1);
        assert_eq!(m.stack.history().len(), MAX_NOTIFICATIONS);
        assert!(m.stack.card(2).is_none(), "the oldest went instead");
    }

    #[test]
    fn a_sub_pixel_move_that_changes_the_sent_region_is_resent() {
        let at = |x: f32| region_pixels(&[Rect::new(x, 0.0, 100.0, 10.0)]);
        assert_ne!(at(9.6), at(10.4), "9..110 then 10..111");
        assert_eq!(at(10.2), at(10.4), "the same whole pixels");
    }

    /// Mutation check: deliver whatever is waiting, or forget the last `Down`,
    /// or what became of a click.
    #[test]
    fn a_forwarder_far_behind_skips_to_the_daemons_state() {
        let added = |n: usize| vec![NotifUpdate::Added(k(1)); n];
        assert_eq!(catch_up(added(MAX_WAITING)).len(), MAX_WAITING);
        assert_eq!(catch_up(added(MAX_WAITING + 1)), [NotifUpdate::Stale]);
        let mut waiting = added(MAX_WAITING);
        waiting.extend([NotifUpdate::Up, NotifUpdate::Down]);
        waiting.push(NotifUpdate::ActionLost(k(7)));
        waiting.push(NotifUpdate::Ended(k(8)));
        waiting.extend(added(2));
        assert_eq!(
            catch_up(waiting),
            [
                NotifUpdate::ActionLost(k(7)),
                NotifUpdate::Ended(k(8)),
                NotifUpdate::Down,
                NotifUpdate::Stale
            ]
        );
        // `Up` has the state read as it is, and once is enough.
        let mut waiting = added(MAX_WAITING);
        waiting.extend([NotifUpdate::Down, NotifUpdate::Up]);
        waiting.extend(added(2));
        assert_eq!(catch_up(waiting), [NotifUpdate::Up]);
    }

    /// A daemon whose reads fail a set number of times and whose
    /// `GetNotification` can be held until a test lets it go, around a
    /// [`MockNotifier`] for everything else.
    #[derive(Default)]
    struct Scripted {
        inner: MockNotifier,
        failing_seeds: AtomicUsize,
        failing_cards: AtomicUsize,
        /// Another daemon, without our interface.
        foreign: std::sync::atomic::AtomicBool,
        hold: Mutex<Option<Receiver<()>>>,
        holding: Mutex<Option<Sender<()>>>,
    }

    /// Whether one of the `left` failures is due.
    fn fails(left: &AtomicUsize) -> bool {
        left.try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }

    impl NotifierCommands for Scripted {
        fn get_state(&self) -> Result<Snapshot, ReadError> {
            if self.foreign.load(SeqCst) {
                return Err(ReadError::Unsupported);
            }
            if fails(&self.failing_seeds) {
                return Err(ReadError::Unreachable);
            }
            self.inner.get_state()
        }
        fn get_history(&self) -> Option<Vec<Notification>> {
            self.inner.get_history()
        }
        fn invoke_action(&self, key: NotificationKey, action: &NotificationAction) {
            self.inner.invoke_action(key, action);
        }
        fn dismiss(&self, key: NotificationKey) {
            self.inner.dismiss(key);
        }
        fn hold_expiry(&self, key: NotificationKey, hold: bool) {
            self.inner.hold_expiry(key, hold);
        }
        fn get_notification(
            &self,
            key: NotificationKey,
        ) -> Result<Option<Notification>, ReadError> {
            if fails(&self.failing_cards) {
                return Err(ReadError::Unreachable);
            }
            if let Some(holding) = self.holding.lock().ok().and_then(|mut h| h.take()) {
                let _ = holding.send(());
                if let Some(hold) = self.hold.lock().ok().and_then(|mut h| h.take()) {
                    let _ = hold.recv();
                }
            }
            self.inner.get_notification(key)
        }
        fn set_dnd(&self, on: bool) {
            self.inner.set_dnd(on);
        }
    }

    /// Mutation check: have `retry_after` give `None` after a failure, or
    /// `deliver` leave `seeded` alone when a card could not be read, and the
    /// last card never shows.
    #[test]
    fn a_failed_read_is_made_up_for_without_another_signal() {
        let scripted = Arc::new(Scripted {
            inner: MockNotifier::with_active(vec![mk("mail", 7)]),
            ..Scripted::default()
        });
        let (mut f, _queue) = forwarder(scripted.clone());
        let (_, inbox) = open(&f);
        assert_eq!(f.retry_after(), Some(Duration::ZERO), "unseeded");
        scripted.failing_seeds.store(2, SeqCst);
        f.deliver(NotifUpdate::Stale);
        assert_eq!(f.retry_after(), Some(Duration::from_millis(250)));
        f.deliver(NotifUpdate::Stale);
        assert_eq!(f.retry_after(), Some(Duration::from_millis(500)));
        assert!(received(&inbox).is_empty());
        f.deliver(NotifUpdate::Stale);
        assert_eq!(received(&inbox), ["seed [7]"]);
        assert_eq!(f.retry_after(), None, "nothing left to do");

        // A card, announced once, that cannot be read, nor the whole set.
        scripted
            .inner
            .set_active(vec![mk("mail", 7), mk("power", 8)]);
        scripted.failing_cards.store(1, SeqCst);
        scripted.failing_seeds.store(1, SeqCst);
        f.deliver(NotifUpdate::Added(k(8)));
        assert!(received(&inbox).is_empty());
        assert_eq!(f.retry_after(), Some(Duration::from_millis(250)), "afresh");
        f.deliver(NotifUpdate::Stale);
        assert_eq!(received(&inbox), ["seed [7, 8]"]);
        // The set can be read when the card cannot: at once, then.
        scripted.failing_cards.store(1, SeqCst);
        f.deliver(NotifUpdate::Added(k(8)));
        assert_eq!(received(&inbox), ["seed [7, 8]"]);
        // A card that is simply gone is not a failure.
        f.deliver(NotifUpdate::Added(k(99)));
        assert!(received(&inbox).is_empty());
        assert_eq!(f.retry_after(), None);
    }

    /// Mutation check: leave `up` as it is on `Down`, and it polls a daemon
    /// that is not there; or never say `Gone`, or with each update.
    #[test]
    fn without_a_daemon_it_waits_to_be_told_of_one() {
        let mock = Arc::new(MockNotifier::with_active(vec![mk("mail", 7)]));
        let (mut f, _queue) = forwarder(mock.clone());
        let (_, inbox) = open(&f);
        f.deliver(NotifUpdate::Stale);
        assert_eq!(received(&inbox), ["seed [7]"]);
        f.deliver(NotifUpdate::Down);
        assert_eq!(received(&inbox), ["Offline"]);
        let left = f.retry_after().expect("until its cards go");
        assert!(left > GONE_AFTER / 2 && left <= GONE_AFTER);
        // A command that failed: nothing to read. An action: its card's affair.
        f.deliver(NotifUpdate::Stale);
        assert!(received(&inbox).is_empty());
        f.deliver(NotifUpdate::ActionLost(k(7)));
        let lost = format!("{:?}", NotifMsg::ActionLost(k(7)));
        assert_eq!(received(&inbox), [lost]);
        f.deliver(NotifUpdate::Ended(k(7)));
        assert_eq!(received(&inbox), ["closed 7"]);
        // One that comes and goes again has not been back until it is read.
        let long_ago = Instant::now().checked_sub(GONE_AFTER);
        f.lost = long_ago;
        f.deliver(NotifUpdate::Down);
        assert_eq!(received(&inbox), ["Offline", "Gone"]);
        assert_eq!(f.retry_after(), None);
        f.deliver(NotifUpdate::Stale);
        let (_, inbox) = open(&f);
        f.deliver(NotifUpdate::Stale);
        assert_eq!(f.retry_after(), None);
        assert!(received(&inbox).is_empty());
        mock.set_active(vec![mk("mail", 1)]);
        f.lost = Some(Instant::now());
        f.deliver(NotifUpdate::Up);
        assert_eq!(received(&inbox), ["seed [1]"], "another daemon");
        assert_eq!(f.retry_after(), None);
    }

    /// An app that updates its card several times a second, and an icon that
    /// takes longer than that: one job, and its picture is there for whatever
    /// the card says by then. A late one counts its tries across them, too.
    ///
    /// Mutation check: have `icon_key` be the card's own key, or `has_icon_of`
    /// ask for that; or start `late` and `resting` over with each update.
    #[test]
    fn updates_faster_than_an_icon_neither_restart_nor_lose_it() {
        let named = |seq: u64, icon: &str, summary: &str| {
            let mut card = mk("files", 7);
            card.icon = Icon::named(icon);
            card.summary = summary.into();
            card.key.seq = seq;
            card
        };
        let (m, mock) = view_with(Vec::new());
        let (mut m, asked) = with_asked(m);
        for seq in 1..=5 {
            reseed(&mut m, &mock, vec![named(seq, "/a.png", "copying")]);
        }
        let first = named(1, "", "").key;
        assert_eq!(asked.take(), [[(7, 1)]], "once");
        update(&mut m, loaded(first, 1, 3));
        assert_eq!(icon_width(&m, 7), Some(3));
        // Late, and the card is updated while it waits to ask again.
        reseed(&mut m, &mock, vec![named(6, "/a.png", "copying")]);
        assert_eq!(asked.take(), [[(7, 1)]], "the file may be another by now");
        for pause in LATE_PAUSES {
            let (waits, again) = rests(update(&mut m, late(first, 1, 0))).expect("a pause");
            assert_eq!(waits, pause);
            let seq = m.stack.card(7).expect("up").n.key.seq + 1;
            reseed(&mut m, &mock, vec![named(seq, "/a.png", "copying")]);
            assert!(asked.take().is_empty(), "it rests");
            update(&mut m, again);
            assert_eq!(asked.take(), [[(7, 1)]]);
        }
        assert!(rests(update(&mut m, late(first, 1, 0))).is_none());
        // What was asked for before the picture changed is not this card's.
        reseed(&mut m, &mock, vec![named(20, "/a.png", "copying")]);
        reseed(&mut m, &mock, vec![named(21, "/b.png", "copying")]);
        reseed(&mut m, &mock, vec![named(22, "/b.png", "done")]);
        reseed(&mut m, &mock, vec![named(23, "/b.png", "done")]);
        assert_eq!(asked.take().len(), 3);
        for (seq, width) in [(20, None), (21, None), (24, None), (22, Some(9))] {
            update(&mut m, loaded(named(seq, "", "").key, 1, 9));
            assert_eq!(icon_width(&m, 7), width, "{seq}");
        }
    }

    /// The pause of a late icon ends with the surface that waits it out.
    ///
    /// Mutation check: have `surface_ended` leave the cards resting.
    #[test]
    fn a_card_that_comes_back_on_another_surface_asks_for_its_icon() {
        let named = |seq: u64| {
            let mut card = mk("files", 7);
            card.icon = Icon::named("folder");
            card.key.seq = seq;
            card
        };
        let mock = Arc::new(MockNotifier::default());
        let kept = Kept::default();
        let (mut m, _) = with_asked(seeded_view(&mock, kept.clone()));
        reseed(&mut m, &mock, vec![named(5)]);
        update(&mut m, late(named(5).key, 1, 0));
        update(&mut m, NotifMsg::Dismiss(named(5).key));
        drop(m);
        let (mut m, asked) = with_asked(seeded_view(&mock, kept));
        reseed(&mut m, &mock, vec![named(7)]);
        assert!(shown_ids(&m).is_empty() && asked.take().is_empty());
        update(&mut m, NotifMsg::Closed(named(6).key));
        assert_eq!(asked.take(), [[(7, 1)]]);
    }

    /// A card off the stack has let go of its icon, so its next version, even
    /// one without any, has none in common with it.
    ///
    /// Mutation check: drop `has_icon` from `Card::succeed`.
    #[test]
    fn an_icon_that_comes_after_its_popup_went_is_no_later_cards() {
        let mut card = mk("mail", 7);
        card.icon = Icon::named("/alice.png");
        let (m, mock) = view_with(Vec::new());
        let (mut m, _asked) = with_asked(m);
        reseed(&mut m, &mock, vec![card.clone()]);
        let generation = m.stack.card(7).and_then(|card| card.timer).expect("armed");
        update(&mut m, NotifMsg::Expired { id: 7, generation });
        card.key.seq += 1;
        card.icon = Icon::default();
        reseed(&mut m, &mock, vec![card]);
        assert_eq!(shown_ids(&m), [7]);
        update(&mut m, loaded(k(7), 1, 9));
        assert_eq!(icon_width(&m, 7), None);
    }

    /// The rows of the B3 spec's table for a card the user closed: no update of
    /// it brings it back, however the shell hears of that, until the daemon
    /// says that it was another card.
    ///
    /// Mutation check: have `Card::succeed` carry a dismissal over to the same
    /// version only; or `seed` drop one whose version is not listed, or whose
    /// card was critical; or `dismissed` ask by the card's own key; or have
    /// `apply_closed` leave a later card closed, or take it for the one that
    /// ended.
    #[test]
    fn a_dismissed_card_stays_away_through_its_apps_updates() {
        let version = |seq: u64| {
            let mut card = mk("files", 7);
            card.key.seq = seq;
            card
        };
        let key = |seq: u64| version(seq).key;
        let seed = |dnd: bool, active: Vec<Notification>, hidden: Vec<NotificationKey>| {
            NotifMsg::Seed(Arc::new(Snapshot {
                dnd,
                active,
                hidden,
                held: Vec::new(),
            }))
        };
        let arrived = |seq| NotifMsg::Arrived(Arc::new(version(seq)));
        let closed = |urgency| {
            let (mut m, mock) = view_with(Vec::new());
            let first = Notification {
                urgency,
                ..version(5)
            };
            update(&mut m, seed(false, vec![first], vec![]));
            update(&mut m, NotifMsg::Dismiss(key(5)));
            (m, mock)
        };
        for urgency in [Urgency::Normal, Urgency::Critical] {
            let (mut m, mock) = closed(urgency);
            update(&mut m, arrived(6));
            update(&mut m, seed(false, vec![version(7)], vec![]));
            assert!(shown_ids(&m).is_empty());
            assert_eq!(mock.clicked(), [key(5), key(5)], "asked by what was closed");
            // Hidden, updated, and there again.
            update(&mut m, NotifMsg::Dnd(true));
            update(&mut m, seed(true, vec![], vec![key(8)]));
            update(&mut m, NotifMsg::Dnd(false));
            update(&mut m, arrived(8));
            assert!(shown_ids(&m).is_empty() && m.stack.history().is_empty());
            // Closed, up to there; and then the next one.
            update(&mut m, NotifMsg::Closed(key(8)));
            assert!(m.stack.card(7).is_none());
            update(&mut m, arrived(9));
            assert_eq!(shown_ids(&m), [7]);
        }
        // A critical card's update that is less urgent, so that DND hides it at
        // once: the card stays closed.
        let (mut m, mock) = closed(Urgency::Critical);
        update(&mut m, seed(true, vec![], vec![key(6)]));
        assert_eq!(mock.clicked(), [key(5), key(5)]);
        update(&mut m, NotifMsg::Dnd(false));
        update(&mut m, arrived(6));
        assert!(shown_ids(&m).is_empty());
        // The card had ended with 6, and no one heard: 7 is news.
        let (mut m, _) = closed(Urgency::Normal);
        update(&mut m, seed(false, vec![version(7)], vec![]));
        let cmd = update(&mut m, NotifMsg::Closed(key(6)));
        assert_eq!((shown_ids(&m), armed(&cmd).len()), (vec![7], 1));
        // An earlier answer is not about a later click.
        update(&mut m, NotifMsg::Dismiss(key(7)));
        update(&mut m, arrived(8));
        update(&mut m, NotifMsg::Closed(key(6)));
        assert!(shown_ids(&m).is_empty());
        // Nor is a click from before that on the card there is now.
        let (mut m, mock) = closed(Urgency::Normal);
        update(&mut m, arrived(7));
        update(&mut m, NotifMsg::Closed(key(6)));
        update(&mut m, NotifMsg::Dismiss(key(5)));
        assert_eq!((shown_ids(&m), mock.clicked().len()), (vec![7], 1));
    }

    /// An action the daemon did not find on the card comes back with what the
    /// card says now.
    ///
    /// Mutation check: have `action_lost` go by the card's own version, or the
    /// card of an action pop up with an update; or never set `outdated`.
    #[test]
    fn an_action_lost_on_an_updated_card_brings_that_back() {
        let (mut m, mock) = view_with(Vec::new());
        let mut card = mk("files", 7);
        reseed(&mut m, &mock, vec![card.clone()]);
        update(&mut m, NotifMsg::Activate(k(7), None));
        card.key.seq += 1;
        card.actions[0].label = "Delete".into();
        reseed(&mut m, &mock, vec![card.clone()]);
        assert!(shown_ids(&m).is_empty(), "not known yet");
        update(&mut m, NotifMsg::ActionLost(k(7)));
        assert_eq!(m.shown(), [&card]);
        assert!(mock.dismissed().is_empty());

        // What it says now is hidden by DND, and it was critical: it is not back
        // as it was, but once DND lifts.
        for by_signal in [true, false] {
            let (mut m, mock) = view_with(Vec::new());
            let mut card = mk("power", 7);
            card.urgency = Urgency::Critical;
            reseed(&mut m, &mock, vec![card.clone()]);
            update(&mut m, NotifMsg::Activate(k(7), None));
            card.key.seq += 1;
            card.urgency = Urgency::Normal;
            update(&mut m, NotifMsg::Dnd(true));
            if by_signal {
                update(&mut m, NotifMsg::Suppressed(k(7)));
            } else {
                let hidden = Snapshot {
                    dnd: true,
                    hidden: vec![card.key],
                    ..Snapshot::default()
                };
                update(&mut m, NotifMsg::Seed(Arc::new(hidden)));
            }
            update(&mut m, NotifMsg::ActionLost(k(7)));
            assert!(shown_ids(&m).is_empty());
            update(&mut m, NotifMsg::Dnd(false));
            update(&mut m, NotifMsg::Arrived(Arc::new(card)));
            assert_eq!(shown_ids(&m), [7]);
        }
    }

    /// What was read before the daemon heard of a dismissal, in whatever order
    /// it comes, brings no card back; the daemon is told again until it says,
    /// one way or the other, that it is closed.
    ///
    /// Mutation checks: have a second click take the card for closed; have
    /// `apply_suppressed` hide it like any other; in `seed`, forget it when it
    /// is hidden, or never.
    #[test]
    fn a_dismissed_card_stays_away_until_the_daemon_knows() {
        let mock = Arc::new(MockNotifier::default());
        let mut m = NotifView::new(Rc::new(mock.clone()));
        let seed = |dnd: bool, cards: &[u32], hidden: &[u32]| {
            NotifMsg::Seed(Arc::new(Snapshot {
                dnd,
                active: cards.iter().map(|id| mk("mail", *id)).collect(),
                hidden: hidden.iter().map(|id| k(*id)).collect(),
                held: Vec::new(),
            }))
        };
        let arrived = || NotifMsg::Arrived(Arc::new(mk("mail", 7)));
        update(&mut m, seed(false, &[7, 8], &[]));
        // Clicked twice before it was drawn again.
        update(&mut m, NotifMsg::Dismiss(k(7)));
        update(&mut m, NotifMsg::Dismiss(k(7)));
        assert_eq!(mock.dismissed(), [7]);
        update(&mut m, seed(false, &[7, 8], &[]));
        assert_eq!(shown_ids(&m), [8]);
        assert_eq!(mock.dismissed(), [7, 7], "told again");
        // DND comes and goes in what is still on its way.
        update(&mut m, NotifMsg::Dnd(true));
        update(&mut m, NotifMsg::Suppressed(k(7)));
        update(&mut m, seed(true, &[], &[7, 8]));
        update(&mut m, NotifMsg::Dnd(false));
        update(&mut m, arrived());
        assert!(shown_ids(&m).is_empty());
        assert_eq!(m.stack.dismissed(), [k(7)]);
        assert_eq!(m.stack.history().len(), 1, "8 alone, hidden");
        // The daemon no longer has it.
        update(&mut m, seed(true, &[], &[8]));
        assert_eq!(m.stack.dismissed(), []);
        // Or says so.
        update(&mut m, seed(false, &[7], &[]));
        update(&mut m, NotifMsg::Dismiss(k(7)));
        update(&mut m, NotifMsg::Closed(k(7)));
        assert_eq!(m.stack.dismissed(), []);
    }

    /// The whole table in the module's own doc, but for the bus's part in it.
    ///
    /// Mutation checks: have `NotifModel::action_lost` do nothing, or bring
    /// back a card that was dismissed; have `dismissed` list those acted on;
    /// drop the arm of `apply` for a daemon that is away, or `answered` from
    /// `card`; have `Offline`, `Gone` or a seed leave `daemon` as it is.
    #[test]
    fn a_click_is_carried_out_or_the_card_is_there_to_click_again() {
        let act = |id: u32| NotifMsg::Activate(k(id), None);
        let sensitive = |m: &NotifView, id: &str| {
            let v = view(m);
            let part = by_id(&v, id).expect("on the card");
            part.props.bool(icedtea_ui::view::PropName::Sensitive, true)
        };
        let mut alert = mk("power", 9);
        alert.urgency = Urgency::Critical;
        let cards = vec![mk("mail", 7), mk("chat", 8), alert];
        let (mut m, mock) = view_with(Vec::new());
        reseed(&mut m, &mock, cards.clone());

        // Not carried out, for all the shell can tell. A seed that was read
        // before that brings no card back, and dismisses none.
        update(&mut m, act(7));
        update(&mut m, NotifMsg::Dismiss(k(8)));
        reseed(&mut m, &mock, cards.clone());
        assert_eq!(shown_ids(&m), [9]);
        assert_eq!(mock.dismissed(), [8, 8], "never 7");
        let cmd = update(&mut m, NotifMsg::ActionLost(k(7)));
        assert_eq!(shown_ids(&m), [9, 7]);
        assert_eq!(armed(&cmd).len(), 1, "with time to choose again");
        update(&mut m, NotifMsg::ActionLost(k(8)));
        assert_eq!(shown_ids(&m), [9, 7], "closed for good");
        update(&mut m, act(7));
        assert_eq!(mock.invoked().len(), 2);
        // While DND is on it comes back to where that has put the others.
        update(&mut m, NotifMsg::Dnd(true));
        update(&mut m, NotifMsg::ActionLost(k(7)));
        assert_eq!(shown_ids(&m), [9]);
        update(&mut m, NotifMsg::Dnd(false));
        reseed(&mut m, &mock, cards.clone());
        assert_eq!(shown_ids(&m), [9, 7]);

        // Known to be away: only × does anything, and no one is told yet.
        update(&mut m, NotifMsg::Offline);
        assert!(!sensitive(&m, "notif_body_9") && sensitive(&m, "notif_close_9"));
        update(&mut m, act(9));
        update(&mut m, hover(9, true));
        update(&mut m, NotifMsg::Dismiss(k(7)));
        assert_eq!(shown_ids(&m), [9]);
        assert_eq!(mock.invoked().len(), 2);
        assert_eq!(mock.dismissed(), [8, 8, 8]);
        assert!(mock.holds().is_empty());
        // Back, the same one: told now.
        reseed(&mut m, &mock, cards.clone());
        assert!(sensitive(&m, "notif_body_9"));
        assert_eq!(mock.dismissed()[3..], [7, 8]);
        assert_eq!(mock.holds(), [(9, true)]);
        // Gone for good: so is its critical card.
        update(&mut m, NotifMsg::Offline);
        update(&mut m, NotifMsg::Gone);
        assert!(shown_ids(&m).is_empty());
        reseed(&mut m, &mock, cards);
        assert_eq!(shown_ids(&m), [9], "or not, after all");
    }

    /// Mutation check: have `surface_ended` keep the cards acted on.
    #[test]
    fn a_lost_action_is_made_good_by_the_next_surface() {
        let mock = Arc::new(MockNotifier::default());
        let kept = Kept::default();
        let mut m = seeded_view(&mock, kept.clone());
        reseed(&mut m, &mock, vec![mk("mail", 7), mk("chat", 8)]);
        update(&mut m, NotifMsg::Activate(k(7), None));
        update(&mut m, NotifMsg::Dismiss(k(8)));
        drop(m);
        let mut m = seeded_view(&mock, kept);
        reseed(&mut m, &mock, vec![mk("mail", 7), mk("chat", 8)]);
        assert_eq!(shown_ids(&m), [7]);
    }

    /// Mutation check: take `Unsupported` for `Unreachable` in `deliver`, and
    /// it asks another daemon again every five seconds; or do not say `Gone`.
    #[test]
    fn another_daemon_is_asked_once() {
        let scripted = Arc::new(Scripted {
            inner: MockNotifier::with_active(vec![mk("mail", 7)]),
            foreign: true.into(),
            ..Scripted::default()
        });
        let (mut f, _queue) = forwarder(scripted.clone());
        let (_, inbox) = open(&f);
        f.deliver(NotifUpdate::Down);
        f.deliver(NotifUpdate::Up);
        assert_eq!(received(&inbox), ["Offline", "Gone"]);
        assert_eq!(f.retry_after(), None);
        // Nor on behalf of a new surface, though it has yet to be seeded.
        scripted.foreign.store(false, SeqCst);
        let (_, inbox2) = open(&f);
        f.deliver(NotifUpdate::Stale);
        assert_eq!(f.retry_after(), None);
        assert!(received(&inbox).is_empty() && received(&inbox2).is_empty());
        // The next owner is.
        f.deliver(NotifUpdate::Up);
        assert_eq!(received(&inbox2), ["seed [7]"]);
    }

    /// The loop itself: a surface opens on a daemon that fails at first, and
    /// is seeded with no update but the one it opened with.
    #[test]
    fn the_loop_retries_by_itself() {
        let scripted = Arc::new(Scripted {
            inner: MockNotifier::with_active(vec![mk("mail", 7)]),
            failing_seeds: 1.into(),
            ..Scripted::default()
        });
        let (f, queue) = forwarder(scripted);
        let (_, inbox) = open(&f);
        std::thread::spawn(move || f.run(&queue));
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut got = Vec::new();
        while got.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            got = received(&inbox);
        }
        assert_eq!(got, ["seed [7]"]);
    }

    #[test]
    fn a_stalled_resolve_does_not_hold_up_a_surface_opening() {
        let (release, hold) = std::sync::mpsc::channel();
        let (holding, held) = std::sync::mpsc::channel();
        let scripted = Arc::new(Scripted {
            inner: MockNotifier::with_active(vec![mk("mail", 7)]),
            hold: Mutex::new(Some(hold)),
            holding: Mutex::new(Some(holding)),
            ..Scripted::default()
        });
        let (mut f, _queue) = forwarder(scripted);
        let (_, _first) = open(&f);
        f.deliver(NotifUpdate::Stale);
        let bridge = f.bridge.clone();
        let stalled = std::thread::spawn(move || f.deliver(NotifUpdate::Added(k(7))));
        held.recv_timeout(Duration::from_secs(5))
            .expect("the resolve is stalled in GetNotification");

        // The compositor recycled the surface meanwhile.
        let (second, sender) = Inbox::<NotifMsg>::new().expect("inbox");
        let (opened_tx, opened) = std::sync::mpsc::channel();
        let opening = bridge.clone();
        std::thread::spawn(move || {
            let generation = opening.attach(sender);
            let _ = opening.kept();
            let _ = opened_tx.send(generation);
        });
        let opened = opened.recv_timeout(Duration::from_secs(2));
        let _ = release.send(());
        stalled.join().expect("the forward thread finishes");
        assert!(
            matches!(opened, Ok(Some(_))),
            "attach and kept() must not wait for a stalled resolve"
        );
        assert!(
            second.try_recv().is_none(),
            "a card resolved for the old surface is not sent to its successor"
        );
    }

    #[test]
    fn control_characters_keep_words_apart() {
        assert_eq!(
            clamp_line("Build failed\nproject-x"),
            "Build failed project-x"
        );
        assert_eq!(clamp_line("a\tb"), "a b");
        assert_eq!(shown_text("Name:\tValue"), "Name: Value");
        assert_eq!(shown_text("one\r\ntwo\rthree"), "one\ntwo three");
    }

    #[test]
    fn a_reseed_keeps_the_hover_of_a_replaced_card() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        update(
            &mut m,
            NotifMsg::Hover {
                id: 7,
                hovered: true,
            },
        );
        // Replaced in the meantime: a new timestamp, the pointer still on it.
        let mut replaced = mk("mail", 7);
        replaced.key.seq += 1;
        let cmd = reseed(&mut m, &mock, vec![replaced]);
        assert!(
            armed(&cmd).is_empty(),
            "a card under the pointer is never timed"
        );
        assert!(m.stack.card(7).expect("live").hovered);
    }

    #[test]
    fn text_that_only_looks_like_markup_is_kept() {
        for tail in [
            "if a <b then",
            "x <y",
            "Q&A",
            "&nbsp",
            "a & b",
            "<z",
            "&#12",
        ] {
            let pad = "x".repeat(MAX_BODY_CHARS - tail.chars().count());
            let body = format!("{pad}{tail} and more text past the cut");
            let shown = shown_text(&body);
            assert_eq!(shown, format!("{pad}{tail}…"), "{tail:?}");
        }
    }

    /// What a body shows, down to the last character.
    ///
    /// Mutation check: have `tag_at` take any name, or not look at the
    /// attributes; or drop any of its arms.
    #[test]
    fn a_body_shows_all_of_its_text() {
        for (body, text) in [
            ("From Ann <ann@example.org>", "From Ann <ann@example.org>"),
            ("x < 5 and y > 3", "x < 5 and y > 3"),
            ("if a <b and c> d", "if a <b and c> d"),
            ("Vec<String> or <T>", "Vec<String> or <T>"),
            ("</unknown> <!-- no --> <>", "</unknown> <!-- no --> <>"),
            ("a <<b>b</b>>", "a <b>"),
            ("one<br>two<br/>three<BR />four", "one\ntwo\nthree\nfour"),
            ("<p>one</p><p align='x'>two</p>", "one\ntwo"),
            (
                "Download complete<p>3 files saved",
                "Download complete\n3 files saved",
            ),
            ("<p>one<p>two<br><p/>three", "one\ntwo\nthree"),
            (
                "see <img src='/x.png' alt='a &lt;cat&gt;'/>.",
                "see a <cat>.",
            ),
            ("see <img src='/x.png'/>.", "see ."),
            ("<b/>plain", "plain"),
            ("5 &lt; 6 &amp;&amp; <i>7</i>", "5 < 6 && 7"),
        ] {
            let shown = shown_text(body);
            assert_eq!(shown, text, "{body}");
        }
        // What a tag that is empty opens is closed again.
        for empty in [
            "<b/>",
            "<b />",
            "<a href='x'/>",
            "<a href=\"x\" />",
            "<a href=x />",
            "<span foreground=\"red\"/>",
        ] {
            let looks = shown_looks(&format!("{empty}plain"));
            assert!(looks.is_empty(), "{empty}: {looks:?}");
        }
        let address = shown_looks("<a href=http://x/>link</a>");
        assert_eq!(address.len(), 1, "the slash is the address's");
        let looks =
            shown_looks("<B>b</B><i>i</i><u>u</u> <a href='x'>a</a><span weight='bold'>s</span>");
        assert_eq!(looks.len(), 5, "what is markup still is");
    }

    #[test]
    fn the_same_notification_sent_again_pops_up_again() {
        let (mut m, mock) = view_with(vec![mk("timer", 7)]);
        expire(&mut m, &mock, 7);
        assert!(m.shown().is_empty());
        // The app notifies again with the same text; DND was never on.
        let mut again = mk("timer", 7);
        again.key.seq += 60_000;
        mock.set_active(vec![again]);
        let cmd = feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        assert_eq!(shown_ids(&m), vec![7]);
        assert_eq!(armed(&cmd).len(), 1);
        feed(&mut m, &mock, NotifUpdate::DndChanged(true));
        feed(&mut m, &mock, NotifUpdate::Suppressed(k(7)));
        feed(&mut m, &mock, NotifUpdate::DndChanged(false));
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        assert_eq!(shown_ids(&m), vec![7], "it was still up when DND hid it");
    }

    /// Mutation check: drop the `bound` from `ready`.
    #[test]
    fn a_kept_card_is_within_the_contracts_limits_whatever_owns_the_name() {
        let mut card = mk("chat", 7);
        card.body = "x".repeat(1_000_000);
        let (mut m, mock) = view_with(vec![card]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        let body = m.stack.history()[0].body.len();
        assert_eq!(body, icedtea_contract::notifications::MAX_BODY);
    }

    fn hover(id: u32, hovered: bool) -> NotifMsg {
        NotifMsg::Hover { id, hovered }
    }

    /// Mutation check: have `apply_expired` close at once and the card goes
    /// from under the pointer.
    #[test]
    fn a_card_expired_under_the_pointer_stays_until_the_pointer_leaves() {
        let (mut m, mock) = view_with(vec![mk("mail", 7), mk("chat", 8)]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        feed(&mut m, &mock, NotifUpdate::Added(k(8)));
        update(&mut m, hover(7, true));
        for id in [7, 8] {
            assert!(armed(&feed(&mut m, &mock, NotifUpdate::Expired(k(id)))).is_empty());
        }
        assert_eq!(shown_ids(&m), vec![7], "8 was not hovered");
        assert!(m.stack.history().is_empty(), "7 is no longer live");
        // The center's own reseed does not take it either.
        mock.set_active(Vec::new());
        reseed(&mut m, &mock, Vec::new());
        assert_eq!(shown_ids(&m), vec![7]);

        // From the body to the close button: a leave and an enter.
        let Cmd::After(_, left) = update(&mut m, hover(7, false)) else {
            panic!("a leave settles before it counts");
        };
        update(&mut m, hover(7, true));
        update(&mut m, left());
        assert_eq!(shown_ids(&m), vec![7], "still under the pointer");

        leave(&mut m, 7);
        assert!(m.shown().is_empty(), "the pointer left: it goes");
        assert!(m.stack.card(7).is_none());
    }

    #[test]
    fn a_lingering_card_goes_when_closed_or_pushed_off_screen() {
        let linger = || {
            let (mut m, mock) = view_with(vec![mk("mail", 7)]);
            feed(&mut m, &mock, NotifUpdate::Added(k(7)));
            update(&mut m, hover(7, true));
            feed(&mut m, &mock, NotifUpdate::Expired(k(7)));
            (m, mock)
        };
        let (mut m, _) = linger();
        update(&mut m, NotifMsg::Dismiss(k(7)));
        assert!(m.shown().is_empty());
        let (mut m, mock) = linger();
        let newer: Vec<Notification> = (10..14).map(|id| mk(&format!("app{id}"), id)).collect();
        mock.set_active(newer);
        for id in 10..14 {
            feed(&mut m, &mock, NotifUpdate::Added(k(id)));
        }
        assert!(m.stack.card(7).is_none(), "no leave will come for it");
    }

    /// Mutation check: take each tag's length from `left` in `read_body` and the
    /// text behind the address is lost.
    #[test]
    fn a_long_link_address_does_not_use_up_the_text() {
        // Past what a body shows, and past the longest tag kept.
        for len in [100, 600, 10_000] {
            let address = format!("https://example.com/{}", "a".repeat(len));
            for quote in ['"', '\''] {
                let mut card = mk("ci", 7);
                card.body = format!("<a href={quote}{address}{quote}>The build</a> failed");
                let (shown, looks) = read_body(&card.body, MAX_BODY_CHARS);
                assert_eq!(shown, "The build failed", "{len}");
                assert!(looks[0].link.is_some(), "still a link");
            }
        }
        // Plain text after a `<` is still text.
        let text = format!("x <b and {}", "y = z ".repeat(100));
        let shown = shown_text(&text);
        assert!(shown.starts_with("x <b and y = z"));
    }

    /// Mutation check: have `holds` want only hovered cards and 1 is never
    /// held.
    #[test]
    fn a_card_waiting_off_screen_is_held_until_it_shows() {
        let apps = ["a", "b", "c", "d", "e"];
        let cards: Vec<Notification> = (1u32..=5).map(|id| mk(apps[id as usize - 1], id)).collect();
        let (mut m, mock) = view_with(cards.clone());
        for id in 1..=4 {
            feed(&mut m, &mock, NotifUpdate::Added(k(id)));
        }
        assert!(mock.holds().is_empty(), "all on screen, all timed");
        feed(&mut m, &mock, NotifUpdate::Added(k(5)));
        assert_eq!(mock.holds(), vec![(1, true)]);
        // A reconnect: the daemon may be a new one that knows of no hold.
        mock.forget_holds();
        reseed(&mut m, &mock, cards);
        assert_eq!(mock.holds(), vec![(1, true), (1, true)]);
        update(&mut m, NotifMsg::Dismiss(k(5)));
        assert_eq!(shown_ids(&m), vec![4, 3, 2, 1]);
        assert_eq!(mock.holds().last(), Some(&(1, false)), "its turn now");
    }

    #[test]
    fn a_hovered_card_is_held_until_the_pointer_leaves_or_it_goes() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        update(&mut m, hover(7, true));
        update(&mut m, hover(7, true));
        leave(&mut m, 7);
        assert_eq!(mock.holds(), vec![(7, true), (7, false)]);
        update(&mut m, hover(7, true));
        feed(&mut m, &mock, NotifUpdate::Suppressed(k(7)));
        assert_eq!(mock.holds()[2..], [(7, true), (7, false)], "DND hid it");
    }

    /// Mutation check: have a leave clear `hovered` at once, or an enter
    /// leave `leaving` as it is.
    #[test]
    fn crossing_a_card_neither_releases_it_nor_starts_its_clock() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        update(&mut m, hover(7, true));
        let mut settling = Vec::new();
        for _ in 0..5 {
            let cmd = update(&mut m, hover(7, false));
            assert!(armed(&cmd).is_empty());
            let Cmd::After(_, left) = cmd else {
                panic!("a leave settles before it counts");
            };
            settling.push(left);
            // Whatever else happens in between, the card is still held.
            assert!(armed(&update(&mut m, NotifMsg::Dnd(false))).is_empty());
            assert!(matches!(update(&mut m, hover(7, false)), Cmd::None));
            assert!(armed(&update(&mut m, hover(7, true))).is_empty());
        }
        // Earlier leaves come to nothing, a later one settling or not.
        let Cmd::After(_, last) = update(&mut m, hover(7, false)) else {
            panic!("a leave settles before it counts");
        };
        for left in settling {
            assert!(armed(&update(&mut m, left())).is_empty());
        }
        assert_eq!(mock.holds(), vec![(7, true)], "one hold, still standing");
        assert_eq!(armed(&update(&mut m, last())).len(), 1);
        assert_eq!(mock.holds(), vec![(7, true), (7, false)]);
    }

    /// Whatever happens to a card while a leave settles, its hold ends.
    ///
    /// Mutation check: have `Card::succeed` forget `leaving`, or `Drop` leave
    /// the holds alone.
    #[test]
    fn a_settling_leave_never_leaves_a_hold_behind() {
        type Then = fn(NotifView, &Arc<MockNotifier>);
        let cases: [(&str, Then); 7] = [
            ("closed", |mut m, mock| {
                feed(&mut m, mock, NotifUpdate::Removed(k(7)));
            }),
            ("dismissed", |mut m, _| {
                update(&mut m, NotifMsg::Dismiss(k(7)));
            }),
            ("expired", |mut m, mock| {
                feed(&mut m, mock, NotifUpdate::Expired(k(7)));
            }),
            ("hidden", |mut m, mock| {
                feed(&mut m, mock, NotifUpdate::Suppressed(k(7)));
            }),
            ("the surface ended", |m, _| drop(m)),
            ("seeded anew", |mut m, mock| {
                reseed(&mut m, mock, vec![mk("mail", 7)]);
                settle_then_forget(m);
            }),
            ("sent again", |mut m, mock| {
                let mut again = mk("mail", 7);
                again.key.seq += 1;
                mock.set_active(vec![again]);
                feed(&mut m, mock, NotifUpdate::Added(k(7)));
                settle_then_forget(m);
            }),
        ];
        /// The leave settles, and the view goes without its `Drop` running.
        fn settle_then_forget(mut m: NotifView) {
            let generation = m.stack.card(7).and_then(|card| card.leaving);
            let generation = generation.expect("the leave is still settling");
            update(&mut m, NotifMsg::Left { id: 7, generation });
            std::mem::forget(m);
        }
        for (what, then) in cases {
            let kept = Kept::default();
            let mock = Arc::new(MockNotifier::with_active(vec![mk("mail", 7)]));
            let mut m = seeded_view(&mock, kept);
            feed(&mut m, &mock, NotifUpdate::Added(k(7)));
            update(&mut m, hover(7, true));
            update(&mut m, hover(7, false));
            then(m, &mock);
            assert_eq!(mock.holds().last(), Some(&(7, false)), "{what}");
        }
    }

    /// A surface that ends leaves its waiting cards held for the next one,
    /// which lets go of what it no longer wants. One held for the pointer is
    /// let go at once: no surface may follow.
    #[test]
    fn holds_pass_from_one_surface_to_the_next() {
        let kept = Kept::default();
        let cards: Vec<Notification> = (1..=5).map(|id| mk(&format!("app{id}"), id)).collect();
        let mock = Arc::new(MockNotifier::with_active(cards.clone()));
        let mut m = seeded_view(&mock, kept.clone());
        reseed(&mut m, &mock, cards);
        update(&mut m, hover(5, true));
        assert_eq!(mock.holds(), vec![(1, true), (5, true)]);
        drop(m);
        assert_eq!(mock.holds()[2..], [(5, false)]);
        let mut m = seeded_view(&mock, kept);
        reseed(&mut m, &mock, vec![mk("app1", 1)]);
        assert_eq!(mock.holds()[3..], [(1, false)]);
        assert_eq!(shown_ids(&m), vec![1]);
    }

    /// A click dealt with only after an update, or after another notification
    /// took the card's place: the first goes to the card as it is now, by the
    /// rule for a press, and the second nowhere.
    ///
    /// Mutation check: have `NotifModel::now` go by the id alone, or leave out
    /// the check of the actions in `current`; or have `Card::succeed` keep
    /// `since` for another app, or not for a second update.
    #[test]
    fn a_click_reaches_an_updated_card_and_never_another() {
        type Told = (Vec<(u32, String)>, Vec<u32>);
        let mut card = mk("mail", 7);
        card.resident = true;
        card.actions.push(action("reply"));
        let default = card.actions[0].clone();
        let clicks = [
            NotifMsg::Dismiss(k(7)),
            NotifMsg::Activate(k(7), Some(default)),
            NotifMsg::Action(k(7), action("reply")),
        ];
        let told = |changes: &[&dyn Fn(&mut Notification)]| {
            clicks.clone().map(|click| -> Told {
                let (mut m, mock) = view_with(Vec::new());
                let mut card = card.clone();
                reseed(&mut m, &mock, vec![card.clone()]);
                for change in changes {
                    card.key.seq += 1;
                    change(&mut card);
                    reseed(&mut m, &mock, vec![card.clone()]);
                }
                update(&mut m, click);
                // By what was pressed: the daemon sees to what that is now.
                for key in mock.clicked() {
                    assert_eq!(key, k(7));
                }
                (mock.invoked(), mock.dismissed())
            })
        };
        let closed: Told = (vec![], vec![7]);
        let invoked = |action: &str| -> Told { (vec![(7, action.to_owned())], vec![]) };
        let nothing = Told::default();
        let all = [closed.clone(), invoked("default"), invoked("reply")];
        assert_eq!(told(&[]), all);
        let step = |n: &mut Notification| n.body += ".";
        assert_eq!(told(&[&step]), all);
        assert_eq!(told(&[&step, &step]), all);
        // The action pressed is gone, or says something else.
        let relabel = |n: &mut Notification| {
            for action in &mut n.actions {
                action.label = "Delete".into();
            }
        };
        let clear = |n: &mut Notification| n.actions.clear();
        for change in [&relabel as &dyn Fn(&mut _), &clear] {
            let only_closed = [closed.clone(), nothing.clone(), nothing.clone()];
            assert_eq!(told(&[change]), only_closed);
        }
        // Somebody else's card, also when it is the first app's again.
        let other = |n: &mut Notification| n.app_name = "bank".into();
        let back = |n: &mut Notification| n.app_name = "mail".into();
        let restarted = |n: &mut Notification| n.key.instance += 1;
        let none = [nothing.clone(), nothing.clone(), nothing];
        assert_eq!(told(&[&other]), none);
        assert_eq!(told(&[&other, &back]), none);
        assert_eq!(told(&[&restarted]), none);
    }

    /// Mutation check: drop the closed arm of `update` and the daemon is
    /// asked about a card it no longer has.
    #[test]
    fn a_click_on_a_closed_card_only_puts_it_away() {
        for msg in [
            NotifMsg::Activate(k(7), None),
            NotifMsg::Dismiss(k(7)),
            NotifMsg::Action(k(7), action("default")),
        ] {
            let mut card = mk("mail", 7);
            card.resident = true;
            let (mut m, mock) = view_with(vec![card]);
            feed(&mut m, &mock, NotifUpdate::Added(k(7)));
            update(&mut m, hover(7, true));
            feed(&mut m, &mock, NotifUpdate::Expired(k(7)));
            assert!(m.stack.card(7).expect("lingers").is_closed());
            update(&mut m, msg);
            assert!(m.stack.card(7).is_none());
            assert!(mock.invoked().is_empty() && mock.dismissed().is_empty());
        }
    }

    /// The toolkit shows a widget disabled by its own state alone.
    ///
    /// Mutation check: have `card` disable the row and not each button.
    #[test]
    fn action_buttons_that_do_nothing_show_it() {
        let mut card = mk("mail", 7);
        card.actions = vec![action("reply"), action("archive")];
        let (mut m, mock) = view_with(vec![card.clone()]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        let sensitive = |m: &NotifView| {
            let v = view(m);
            [0, 1].map(|at| {
                let button = by_id(&v, &format!("notif_action_7_{at}")).expect("on the card");
                button
                    .props
                    .bool(icedtea_ui::view::PropName::Sensitive, true)
            })
        };
        assert_eq!(sensitive(&m), [true; 2]);
        update(&mut m, NotifMsg::Offline);
        assert_eq!(sensitive(&m), [false; 2]);
        reseed(&mut m, &mock, vec![card]);
        assert_eq!(sensitive(&m), [true; 2]);
        update(&mut m, hover(7, true));
        feed(&mut m, &mock, NotifUpdate::Expired(k(7)));
        assert_eq!(sensitive(&m), [false; 2], "closed, under the pointer");
    }

    /// Mutation check: drop the `key.seq` test from `reseed`.
    #[test]
    fn a_restarted_daemons_reused_id_pops_up() {
        let (mut m, mock) = view_with(vec![mk("mail", 1)]);
        expire(&mut m, &mock, 1);
        reseed(&mut m, &mock, vec![mk("mail", 1)]);
        assert!(m.shown().is_empty(), "the same one: seen");
        let mut other = mk("mail", 1);
        other.key.seq += 60_000;
        reseed(&mut m, &mock, vec![other]);
        assert_eq!(shown_ids(&m), vec![1], "same text, another notification");
    }

    /// Mutation check: have `bound` push hovered cards off, or `arm` ignore
    /// `past_cap`.
    #[test]
    fn a_hovered_card_goes_past_the_cap_only_after_the_pointer() {
        let cards: Vec<Notification> = (1..=4).map(|id| mk("chat", id)).collect();
        let (mut m, mock) = view_with(cards);
        feed(&mut m, &mock, NotifUpdate::Added(k(1)));
        update(&mut m, hover(1, true));
        for id in 2..=4 {
            feed(&mut m, &mock, NotifUpdate::Added(k(id)));
        }
        assert_eq!(shown_ids(&m), vec![4, 3, 2, 1], "being read");
        // From one part of the card to another, and then off it.
        update(&mut m, hover(1, false));
        assert_eq!(shown_ids(&m), vec![4, 3, 2, 1]);
        update(&mut m, hover(1, true));
        leave(&mut m, 1);
        assert_eq!(shown_ids(&m), vec![4, 3, 2]);
        assert!(
            m.stack.history().iter().any(|n| n.key.id == 1),
            "still live"
        );
    }

    #[test]
    fn an_off_screen_card_past_the_cap_goes_at_once() {
        let mut cards: Vec<Notification> = (1..=4).map(|id| mk("chat", id)).collect();
        cards.push(mk("mail", 5));
        let (mut m, mock) = view_with(cards);
        feed(&mut m, &mock, NotifUpdate::Added(k(1)));
        update(&mut m, hover(1, true));
        for id in 2..=5 {
            feed(&mut m, &mock, NotifUpdate::Added(k(id)));
        }
        assert_eq!(shown_ids(&m), vec![5, 4, 3, 2]);
        assert!(!m.stack.card(1).expect("live").is_up());
    }

    /// Mutation check: have the model's `seed` ignore `hidden` and 8 stays listed.
    #[test]
    fn a_seed_under_dnd_drops_the_hidden_cards_closed_meanwhile() {
        let (mut m, mock) = view_with(vec![mk("mail", 7), mk("mail", 8)]);
        feed(&mut m, &mock, NotifUpdate::Added(k(7)));
        feed(&mut m, &mock, NotifUpdate::Added(k(8)));
        mock.set_dnd(true);
        feed(&mut m, &mock, NotifUpdate::DndChanged(true));
        for id in [7, 8] {
            feed(&mut m, &mock, NotifUpdate::Suppressed(k(id)));
        }
        let listed = |m: &NotifView| {
            m.stack
                .history()
                .iter()
                .map(|n| n.key.id)
                .collect::<Vec<_>>()
        };
        mock.set_suppressed(vec![k(7), k(8)]);
        reseed(&mut m, &mock, Vec::new());
        assert_eq!(listed(&m), vec![7, 8]);
        mock.set_suppressed(vec![k(7)]);
        reseed(&mut m, &mock, Vec::new());
        assert_eq!(listed(&m), vec![7]);
    }

    /// Mutation check: have `sync_holds` or `Drop` act unseeded.
    #[test]
    fn a_surface_decides_nothing_before_its_first_seed() {
        let kept = Kept::default();
        let cards: Vec<Notification> = (1..=6).map(|id| mk(&format!("app{id}"), id)).collect();
        let mock = Arc::new(MockNotifier::with_active(Vec::new()));
        let mut first = seeded_view(&mock, kept.clone());
        reseed(&mut first, &mock, cards.clone());
        let generation = first.stack.card(6).and_then(|card| card.timer);
        let generation = generation.expect("armed");
        update(&mut first, NotifMsg::Expired { id: 6, generation });
        drop(first);
        assert_eq!(mock.holds(), [(1, true), (2, true), (2, false)]);
        // One that is never seeded lets go of nothing, whatever reaches it.
        let mut second = NotifView::new(Rc::new(mock.clone())).with_kept(kept.clone());
        assert!(armed(&update(&mut second, NotifMsg::Dnd(false))).is_empty());
        update(&mut second, NotifMsg::Closed(k(99)));
        drop(second);
        // Nor has the next one forgotten what the first knew.
        let mut third = NotifView::new(Rc::new(mock.clone())).with_kept(kept);
        reseed(&mut third, &mock, cards);
        assert_eq!(shown_ids(&third), vec![5, 4, 3, 2], "6 was seen");
        assert_eq!(mock.holds().len(), 3, "1 is held still");
    }

    /// Mutation check: have the daemon's word (`confirmed`) not count in
    /// `NotifModel::holds`.
    #[test]
    fn a_hold_or_release_that_was_lost_is_repeated() {
        let (mut m, mock) = view_with(vec![mk("mail", 7), mk("chat", 8)]);
        let both = vec![mk("mail", 7), mk("chat", 8)];
        reseed(&mut m, &mock, both.clone());
        update(&mut m, hover(7, true));
        // The daemon never heard of that one, and still has an earlier one.
        mock.forget_holds();
        mock.hold_expiry(k(8), true);
        reseed(&mut m, &mock, both);
        assert_eq!(mock.holds()[2..], [(8, false), (7, true)]);
    }

    use icedtea_contract::CloseReason;
    use icedtea_notifications::store::{Change, Request, Store};

    /// The shell's name on the bus of [`Faulty`].
    const SHELL: &str = ":1.shell";

    /// The daemon's own store behind a bus that fails: commands wait, calls get
    /// no answer, signals are lost with the connection, the daemon restarts.
    struct Faulty(Mutex<World>);

    enum Command {
        Dismiss(NotificationKey),
        Invoke(NotificationKey, NotificationAction),
        Hold(NotificationKey, bool),
    }

    /// What the table in the B3 spec goes by, kept apart from the code that is
    /// to follow it: which card each version there ever was is one of, whose it
    /// is and what icon it has.
    #[derive(Default)]
    struct Model {
        versions: BTreeMap<NotificationKey, Version>,
        cards: u64,
        /// The cards the user closed, and those with an action they chose last.
        closed: std::collections::BTreeSet<u64>,
        acted: std::collections::BTreeSet<u64>,
    }

    #[derive(Clone)]
    struct Version {
        card: u64,
        app: String,
        /// The icon's name, and what says that a file by it is the same one.
        icon: (String, String),
        action: NotificationAction,
    }

    struct World {
        store: Store,
        model: Model,
        commands: std::collections::VecDeque<Command>,
        /// To the forwarder: what the link would send.
        tx: Sender<NotifUpdate>,
        up: bool,
        /// How many of the next calls get no answer, and whether a command
        /// among them is carried out all the same.
        failing: u32,
        half_done: bool,
        /// DND is toggled right after the next snapshot is read, before
        /// anyone has heard of the snapshot.
        toggle: bool,
        now: u64,
        random: u64,
        /// The icon loader: what is being drawn, and whether it is still wanted;
        /// whose picture is as wide as its place in `drawn`; and which were late.
        drawing: Vec<(IconJob, bool)>,
        drawn: Vec<NotificationKey>,
        late: Vec<NotificationKey>,
    }

    impl World {
        fn pick(&mut self, below: u64) -> u64 {
            self.random ^= self.random << 13;
            self.random ^= self.random >> 7;
            self.random ^= self.random << 17;
            self.random % below
        }

        /// Whether the call being made is answered.
        fn answers(&mut self) -> bool {
            if self.up && self.failing == 0 {
                return true;
            }
            self.failing = self.failing.saturating_sub(1);
            false
        }

        fn signal(&mut self, update: NotifUpdate) {
            if self.up {
                let _ = self.tx.send(update);
            }
        }

        fn link(&mut self, up: bool) {
            if self.up != up {
                self.up = up;
                let word = if up {
                    NotifUpdate::Up
                } else {
                    NotifUpdate::Down
                };
                let _ = self.tx.send(word);
            }
        }

        /// What the daemon signals of `changes`.
        fn announce(&mut self, changes: impl IntoIterator<Item = Change>) {
            for change in changes {
                self.signal(match change {
                    Change::Added(key) => NotifUpdate::Added(key),
                    Change::Closed(key, CloseReason::Expired) => NotifUpdate::Expired(key),
                    Change::Closed(key, _) => NotifUpdate::Removed(key),
                    Change::Suppressed(key) => NotifUpdate::Suppressed(key),
                    Change::DndChanged(on) => NotifUpdate::DndChanged(on),
                    Change::ActionInvoked(..) => continue,
                });
            }
        }

        fn close(&mut self, key: NotificationKey, reason: CloseReason) {
            let closed = self.store.close(key, reason);
            self.announce(closed);
        }

        fn toggle_dnd(&mut self) {
            let changes = self.store.set_dnd(!self.store.dnd(), self.now);
            self.announce(changes);
        }

        /// An app notifies, in place of `replaces` if that is not 0: mostly the
        /// app whose that is.
        fn notify(&mut self, replaces: u32) {
            self.now += 1;
            let was = self.store.key_of(replaces);
            let was = was.and_then(|key| self.model.versions.get(&key).cloned());
            let was = was.filter(|_| self.pick(4) > 0);
            // An app each: the per-app cap is not the matter here.
            let app = was.as_ref().map(|was| was.app.clone());
            let app = app.unwrap_or_else(|| format!("app{}", self.now));
            let summary = ["same", "same", "other"][self.pick(3) as usize];
            let icon = ["", "/a.png", "/a.png", "mail"][self.pick(4) as usize];
            let action = NotificationAction {
                key: DEFAULT_ACTION.into(),
                label: ["Open", "Open", "Delete"][self.pick(3) as usize].into(),
            };
            let request = Request {
                app_name: app.clone(),
                summary: summary.into(),
                icon: match icon {
                    "" => Icon::default(),
                    name => Icon::named(name),
                },
                actions: vec![action.clone()],
                urgency: [Urgency::Normal, Urgency::Critical][usize::from(self.pick(4) == 0)],
                resident: self.pick(4) == 0,
                ..Request::default()
            };
            let (key, changes) = self.store.notify(request, replaces, self.now);
            self.model.cards += 1;
            let version = Version {
                card: was.map_or(self.model.cards, |was| was.card),
                app,
                icon: (
                    icon.into(),
                    summary.chars().filter(|_| icon.contains('/')).collect(),
                ),
                action,
            };
            self.model.versions.insert(key, version);
            self.announce(changes);
        }

        /// The version that `key`'s card is at in the daemon, going by the model.
        fn live(&self, key: NotificationKey) -> Option<NotificationKey> {
            let card = self.model.versions[&key].card;
            let mut live = self.store.live().into_iter();
            live.find(|key| self.model.versions[key].card == card)
        }

        /// The link's thread gets to the next command.
        fn run_command(&mut self) -> bool {
            let Some(command) = self.commands.pop_front() else {
                return false;
            };
            let answered = self.answers();
            let done = answered || (self.up && self.half_done);
            let (mut answer, mut changes) = (None, Vec::new());
            match command {
                Command::Hold(key, hold) if done => {
                    if hold {
                        self.store.hold(key, SHELL).expect("allowed");
                    } else {
                        self.store.release(key, SHELL, self.now);
                    }
                }
                Command::Dismiss(key) if done => {
                    let acted = self.model.acted.contains(&self.model.versions[&key].card);
                    assert!(!acted, "{key:?} was acted on");
                    let live = self.live(key);
                    let (last, change) = self.store.dismiss(key);
                    let closed = live.map(|now| Change::Closed(now, CloseReason::Dismissed));
                    assert_eq!(change, closed, "for {key:?}");
                    changes.extend(change);
                    answer = Some(NotifUpdate::Ended(last));
                }
                Command::Invoke(key, action) => {
                    let mut gone = None;
                    if done {
                        let live = self.live(key);
                        let live = live.filter(|now| self.model.versions[now].action == action);
                        (gone, changes) = self.store.invoke_action(key, &action);
                        let told = live.map(|now| Change::ActionInvoked(now, action.key.clone()));
                        assert_eq!(changes.first(), told.as_ref(), "for {key:?}");
                    }
                    let gone = gone.filter(|_| answered);
                    let word = gone.map_or(NotifUpdate::ActionLost(key), NotifUpdate::Ended);
                    let _ = self.tx.send(word);
                }
                Command::Hold(..) | Command::Dismiss(..) => {}
            }
            // The answer and the signals come in on threads of their own.
            let first = self.pick(2) == 0;
            for part in [first, !first] {
                if part {
                    self.announce(std::mem::take(&mut changes));
                } else if let Some(answer) = answer.take().filter(|_| answered) {
                    let _ = self.tx.send(answer);
                }
            }
            if !answered {
                let _ = self.tx.send(NotifUpdate::Stale);
            }
            true
        }

        /// [`IconLoader::want`]: none is drawn twice at a time.
        fn want(&mut self, jobs: Vec<IconJob>) {
            for (running, wanted) in &mut self.drawing {
                let same = |job: &IconJob| (job.key, job.scale) == (running.key, running.scale);
                *wanted &= jobs.iter().any(same);
            }
            for job in jobs {
                let of = |job: &IconJob| {
                    let version = &self.model.versions[&job.key];
                    (version.card, version.icon.clone(), job.scale)
                };
                // (One for a card that went in the meantime is nobody's.)
                let mut running = self.drawing.iter().filter(|(_, wanted)| *wanted);
                let same = running.find(|(running, _)| of(running) == of(&job));
                if let Some((running, _)) = same {
                    assert_eq!(running.key, job.key, "it is being drawn already");
                    continue;
                }
                let running = |(running, _): &(IconJob, bool)| {
                    (running.key, running.scale) == (job.key, job.scale)
                };
                match self.drawing.iter().position(running) {
                    Some(at) => self.drawing[at].1 = true,
                    None => self.drawing.push((job, true)),
                }
            }
        }

        /// One of the icons is there, or late.
        fn draw(&mut self) -> Option<LoadedIcon> {
            let running = self.drawing.len() as u64;
            let which = self.pick(running.max(1)) as usize;
            let late = self.pick(4) == 0;
            let (job, _) = (which < self.drawing.len()).then(|| self.drawing.remove(which))?;
            if late {
                self.late.push(job.key);
                return Some(icon(job.key, job.scale.ceil(), 0, true));
            }
            self.drawn.push(job.key);
            Some(icon(
                job.key,
                job.scale.ceil(),
                self.drawn.len() as u32,
                false,
            ))
        }
    }

    impl Faulty {
        fn world(&self) -> std::sync::MutexGuard<'_, World> {
            // (A failed test drops its stack, which has a last word.)
            let world = self.0.lock();
            world.unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        /// As the link does it: a read waits for the commands before it.
        fn read(&self) -> std::sync::MutexGuard<'_, World> {
            let mut world = self.world();
            while world.run_command() {}
            world
        }
    }

    impl NotifierCommands for Faulty {
        fn get_state(&self) -> Result<Snapshot, ReadError> {
            let mut world = self.read();
            if !world.answers() {
                return Err(ReadError::Unreachable);
            }
            let state = Snapshot {
                dnd: world.store.dnd(),
                active: world.store.active(),
                hidden: world.store.suppressed(),
                held: world.store.held_by(SHELL),
            };
            if std::mem::take(&mut world.toggle) {
                world.toggle_dnd();
            }
            Ok(state)
        }
        fn get_history(&self) -> Option<Vec<Notification>> {
            None
        }
        fn invoke_action(&self, key: NotificationKey, action: &NotificationAction) {
            let command = Command::Invoke(key, action.clone());
            self.world().commands.push_back(command);
        }
        fn dismiss(&self, key: NotificationKey) {
            self.world().commands.push_back(Command::Dismiss(key));
        }
        fn hold_expiry(&self, key: NotificationKey, hold: bool) {
            self.world().commands.push_back(Command::Hold(key, hold));
        }
        fn get_notification(
            &self,
            key: NotificationKey,
        ) -> Result<Option<Notification>, ReadError> {
            let mut world = self.read();
            if world.answers() {
                Ok(world.store.active_one(key))
            } else {
                Err(ReadError::Unreachable)
            }
        }
        fn set_dnd(&self, _: bool) {}
    }

    /// The table in the B3 spec ("A card and its versions"), whatever the apps,
    /// the bus and the daemon do, and whenever:
    ///
    /// - At no time is a card up that the user closed, in any version; nor is
    ///   one with a picture that is not its own.
    /// - A click reaches the card it was on, as it is by then, and no other; an
    ///   action only if that still has it. (`World::run_command`)
    /// - No icon is drawn twice at a time for one card. (`World::want`)
    /// - Once all works again the stack shows every live card the user has not
    ///   seen, no other, and has the daemon hold those that wait: with no signal
    ///   to help it along. So neither a click nor a new card is lost, be it one
    ///   under the id of a card that was closed.
    ///
    /// Mutation checks: ignore `Stale`, or a failed read, in `deliver`; leave
    /// `seeded` as it is on `Up`; have `holds` go by its own word alone; seed
    /// with DND as it was before; do not dismiss again what a seed still has;
    /// lose a lost action, or dismiss its card; let an update bring back a card
    /// that was closed, or never let the next one up; go by the exact version
    /// for a click or an icon.
    #[test]
    fn nothing_that_fails_on_the_way_leaves_the_stack_wrong() {
        for seed in 1..=1000u64 {
            let (tx, rx) = std::sync::mpsc::channel();
            let faulty = Arc::new(Faulty(Mutex::new(World {
                store: Store::with_instance(MAX_NOTIFICATIONS, 2),
                model: Model::default(),
                commands: Default::default(),
                tx: tx.clone(),
                up: false,
                failing: 0,
                half_done: false,
                toggle: false,
                now: 1_000,
                random: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15),
                drawing: Vec::new(),
                drawn: Vec::new(),
                late: Vec::new(),
            })));
            let mut f = Forwarder::new(Bridge::new(faulty.clone(), tx));
            let surface = |f: &Forwarder| {
                let (number, inbox) = open(f);
                let loader = faulty.clone();
                let view = NotifView::new(Rc::new(faulty.clone()))
                    .with_kept(f.bridge.kept())
                    .with_icons(Rc::new(move |jobs| loader.world().want(jobs)));
                (number, inbox, view)
            };
            // The next message, and what is to come after a pause.
            let take_in = |m: &mut NotifView, msg: NotifMsg, later: &mut Vec<NotifMsg>| {
                let paused = matches!(msg, NotifMsg::Icon(_));
                let cmd = update(m, msg);
                later.extend(rests(cmd).filter(|_| paused).map(|(_, then)| then));
            };
            let (mut number, mut inbox, mut m) = surface(&f);
            let mut later = Vec::new();
            // The popups the user is done with.
            let mut seen = std::collections::BTreeSet::new();
            let mut log = Vec::new();
            let mut instance = 2;
            for step in 0..100 {
                let dice = faulty.world().pick(34);
                let live = faulty.world().store.live();
                let which = faulty.world().pick(live.len().max(1) as u64) as usize;
                let one = live.get(which).copied();
                let shown = shown_ids(&m);
                let popup = shown.get(which % shown.len().max(1)).copied();
                log.push(format!("{step}: {dice} live {one:?} popup {popup:?}"));
                match (dice, one, popup) {
                    (0..4, ..) => faulty.world().notify(0),
                    (4 | 5 | 28 | 29, Some(key), _) => faulty.world().notify(key.id),
                    (6, Some(key), _) => {
                        let mut world = faulty.world();
                        world.close(key, CloseReason::ClosedByRequest);
                        // And, now and then, the next one under its id.
                        if world.pick(2) == 0 {
                            world.notify(key.id);
                        }
                    }
                    (7, Some(key), _) => {
                        let mut world = faulty.world();
                        let visible = world.store.active_one(key).is_some();
                        if visible && !world.store.held_by(SHELL).contains(&key) {
                            world.close(key, CloseReason::Expired);
                        }
                    }
                    (8, ..) => faulty.world().toggle_dnd(),
                    (9, ..) => faulty.world().toggle = true,
                    (10 | 11, ..) => {
                        let mut world = faulty.world();
                        world.failing = 1 + world.pick(4) as u32;
                        world.half_done = world.pick(2) == 0;
                    }
                    (12, ..) => {
                        // The connection goes, and every hold with it.
                        let mut world = faulty.world();
                        world.link(false);
                        let now = world.now;
                        world.store.release_all(SHELL, now);
                    }
                    (13 | 14, ..) => faulty.world().link(true),
                    (15, ..) => {
                        let mut world = faulty.world();
                        let up = world.up;
                        world.link(false);
                        // Another one, which gives out the same ids again.
                        instance += 1 << 32;
                        world.store = Store::with_instance(MAX_NOTIFICATIONS, instance);
                        world.now += 1_000;
                        world.link(up);
                    }
                    (16, _, Some(id)) => {
                        let card = m.stack.card(id).expect("shown");
                        if let Some(generation) = card.timer {
                            seen.insert(card.n.key);
                            update(&mut m, NotifMsg::Expired { id, generation });
                        }
                    }
                    (17, _, Some(id)) => {
                        if m.stack.card(id).expect("shown").hovered {
                            leave(&mut m, id);
                        } else {
                            update(&mut m, hover(id, true));
                        }
                    }
                    (18 | 22 | 23 | 30, _, Some(id)) => {
                        let card = m.stack.card(id).expect("shown");
                        let (now, live) = (card.n.key, card.is_live());
                        // Pressed on this version of it, or on an earlier one.
                        let (pressed, version, same) = {
                            let mut world = faulty.world();
                            let card = world.model.versions[&now].card;
                            let versions = world.model.versions.iter();
                            let of_card =
                                versions.filter(|(key, v)| v.card == card && **key <= now);
                            let keys: Vec<_> = of_card.map(|(key, _)| *key).collect();
                            let at = match world.pick(2) {
                                0 => keys.len() - 1,
                                _ => world.pick(keys.len() as u64) as usize,
                            };
                            let version = world.model.versions[&keys[at]].clone();
                            let same = version.action == world.model.versions[&now].action;
                            (keys[at], version, same)
                        };
                        log.push(format!("pressed {pressed:?}, now {now:?}"));
                        // The shell may have missed that the card was gone for a
                        // while: then a press from before is on nothing.
                        let counts = m.stack.find(pressed).is_some() && live;
                        if dice == 18 {
                            if counts {
                                let mut world = faulty.world();
                                world.model.closed.insert(version.card);
                                world.model.acted.remove(&version.card);
                            }
                            update(&mut m, NotifMsg::Dismiss(pressed));
                        } else {
                            if counts && same && m.daemon == Daemon::Here {
                                faulty.world().model.acted.insert(version.card);
                            }
                            update(&mut m, NotifMsg::Activate(pressed, Some(version.action)));
                        }
                    }
                    (24, ..) if f.lost.is_some() => {
                        f.lost = Instant::now().checked_sub(GONE_AFTER);
                    }
                    (19, ..) => {
                        f.bridge.detach(number);
                        drop(m);
                        later.clear();
                        (number, inbox, m) = surface(&f);
                    }
                    // The link, the forwarder, the icon loader, and then the
                    // stack, get to work.
                    (31, ..) => drop(faulty.world().run_command()),
                    (20 | 21, ..) => {
                        if let Ok(next) = rx.try_recv() {
                            f.deliver(next);
                        } else if f.retry_after().is_some() {
                            f.deliver(NotifUpdate::Stale);
                        }
                    }
                    (25 | 26, ..) => {
                        let drawn = faulty.world().draw();
                        if let (Some(icon), Some((_, to))) = (drawn, f.bridge.live()) {
                            let _ = to.send(NotifMsg::Icon(icon));
                        }
                    }
                    (27, ..) if !later.is_empty() => {
                        let next = later.remove(0);
                        update(&mut m, next);
                    }
                    _ => {
                        while let Some(msg) = inbox.try_recv() {
                            take_in(&mut m, msg, &mut later);
                        }
                    }
                }
                {
                    let world = faulty.world();
                    let versions = &world.model.versions;
                    for card in m.stack.up() {
                        let (key, what) = (card.n.key, format!("seed {seed}: {log:#?}"));
                        let back = world.model.closed.contains(&versions[&key].card);
                        assert!(!back, "{key:?} is back; {what}");
                        if let Some(image) = &card.image {
                            let of = &versions[&world.drawn[image.width() as usize - 1]];
                            let own = &versions[&key];
                            assert_eq!((&of.app, &of.icon), (&own.app, &own.icon), "{what}");
                        }
                    }
                }
                if step % 20 != 19 {
                    continue;
                }
                // Everything works again, and there is time enough.
                {
                    let mut world = faulty.world();
                    (world.failing, world.toggle) = (0, false);
                    world.link(true);
                }
                for round in 0.. {
                    assert!(round < 10_000, "it never settles; seed {seed}: {log:#?}");
                    if let Ok(next) = rx.try_recv() {
                        f.deliver(next);
                    } else if f.retry_after().is_some() {
                        f.deliver(NotifUpdate::Stale);
                    } else if let Some(msg) = inbox.try_recv() {
                        take_in(&mut m, msg, &mut later);
                    } else if faulty.world().run_command() {
                    } else if let Some(next) = later.pop() {
                        update(&mut m, next);
                    } else {
                        let drawn = faulty.world().draw();
                        let Some(icon) = drawn else {
                            break;
                        };
                        take_in(&mut m, NotifMsg::Icon(icon), &mut later);
                    }
                }
                let world = faulty.world();
                let what = format!("seed {seed}: {log:#?}");
                let live = world.store.active();
                let expected: std::collections::BTreeSet<NotificationKey> = live
                    .iter()
                    .map(|n| n.key)
                    .filter(|key| !seen.contains(key))
                    .collect();
                let up = m.stack.up().filter(|card| !card.is_closed());
                let up: std::collections::BTreeSet<NotificationKey> =
                    up.map(|card| card.n.key).collect();
                assert_eq!(up, expected, "{what}");
                for card in m.stack.up().take(MAX_SHOWN) {
                    let drawn = card.image.is_some() || card.n.icon.names.is_empty();
                    let late = world.late.contains(&card.icon_key());
                    assert!(drawn || late, "{:?} has no icon; {what}", card.n.key);
                }
                let hidden = world.store.suppressed();
                for card in m.stack.history() {
                    // (One replaced while DND is on may have been hidden before
                    // that, and nobody told; it shows nowhere.)
                    let known = live.iter().any(|n| n.key == card.key)
                        || hidden.iter().any(|key| key.id == card.key.id);
                    assert!(known, "{:?} is gone; {what}", card.key);
                }
                assert_eq!(m.stack.dnd(), world.store.dnd(), "{what}");
                let waiting = m.stack.up().enumerate();
                let mut wanted: Vec<NotificationKey> = waiting
                    .filter(|(at, card)| !card.is_closed() && (*at >= MAX_SHOWN || card.hovered))
                    .map(|(_, card)| card.n.key)
                    .collect();
                wanted.sort_unstable();
                let mut held = world.store.held_by(SHELL);
                held.sort_unstable();
                assert_eq!(held, wanted, "{what}");
            }
        }
    }
}
