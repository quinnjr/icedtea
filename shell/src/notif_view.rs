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
//! [`notif_client`](crate::notif_client) worker as [`NotifUpdate`]s, and the
//! daemon alone expires and closes notifications. The only thing the stack
//! decides for itself is when a *popup* has been up long enough: its timer
//! retires the popup, and the notification stays live (and in the center)
//! until the daemon expires it or the user dismisses it.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::{IconSource, Notification, Urgency};
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::text::Ellipsize;
use icedtea_ui::view::builders::{
    BoxExt as _, ImageExt as _, LabelExt as _, box_, button, button_from, image_named, label,
};
use icedtea_ui::view::{App, Cmd, Inbox, InboxSender, View};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::widgets::picture::{DecodedPicture, picture_sized, source_fits};
use icedtea_ui::window::{LayerSpec, Role, SurfaceSpec, Window};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::notif_client::{
    Card, HISTORY_MAX, NotifModel, NotifUpdate, NotifierCommands, Unreachable,
};

/// The surface's committed size. The width is the stack's; the height fits
/// [`MAX_SHOWN`] cards as tall as a card gets (`the_tallest_cards_fit_the_surface`
/// in `notif_popups.rs` measures them), and costs nothing where it is empty:
/// that part is transparent and takes no input.
pub const SURFACE_SIZE: (u32, u32) = (380, 640);

/// The most cards on screen at once, newest first. Four full cards fit the
/// surface's height; the rest wait their turn (and their timers wait with
/// them, so none expires unseen).
pub const MAX_SHOWN: usize = 4;

/// Most action buttons a card shows (GNOME shows three): the app picks how
/// many it sends, and the row has one card's width for all of them.
pub const MAX_ACTIONS: usize = 3;

/// The gap between two cards, in px.
pub const CARD_GAP: i32 = 8;

/// The action key the notification spec reserves for "the notification
/// itself was clicked": invoked by a click on the card's body, never shown as
/// a button of its own.
const DEFAULT_ACTION: &str = "default";

/// The gap between the stack and the output's top and right edges.
pub const EDGE_MARGIN: i32 = 8;

/// The longest summary or app name a card shapes. Every string on a card
/// comes from another process: unbounded and possibly hostile, as with the
/// panel's window titles (see `panel::clamp_label`).
const MAX_LINE_CHARS: usize = 256;

/// The most lines a card's summary and body take; longer text ends in an
/// ellipsis. They bound a card's height, so [`MAX_SHOWN`] cards always fit
/// the surface (gated by `notif_popups.rs`).
const SUMMARY_LINES: i32 = 2;
const BODY_LINES: i32 = 4;

/// A card icon's side, in pixels. Every icon is drawn into this box, whatever
/// its own size.
const ICON_SIZE: i32 = 20;

/// The longest body a card shapes. A card shows [`BODY_LINES`] lines of it
/// (about 200 characters at the stack's width), and wrapping re-shapes each
/// line's growing prefix, so every character past what can show is layout
/// work on the stack's thread for nothing: twice the visible amount is kept,
/// enough for the ellipsis to fall where the text really continues.
const MAX_BODY_CHARS: usize = 400;

/// The most of a card's text the shell keeps ([`slim`]): well past what a
/// popup shows, for the center to show more of it. The strings come from
/// another process, and up to [`HISTORY_MAX`] cards are kept.
const MAX_KEPT_LINE: usize = 512;
const MAX_KEPT_BODY: usize = 4096;

/// The most actions kept per card, and the longest action key. A key goes
/// back to the app verbatim, so an action with a longer one is dropped rather
/// than cut.
const MAX_KEPT_ACTIONS: usize = 16;
const MAX_ACTION_KEY: usize = 1024;

/// How long the pointer must be off a card before it counts as gone. Moving
/// from one part of a card to another is a leave and an enter, and must
/// neither let go of the card's hold for a moment, nor take away one that
/// only the pointer keeps up (the daemon expired it, or newer ones pushed it
/// past its app's cap).
const LINGER: Duration = Duration::from_millis(150);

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

/// A notification ready for the stack, prepared off its thread by the
/// [`Resolver`]: the card, and its image already decoded (`None`: it has no
/// image, or the image did not decode in time — the card shows its glyph).
/// The card itself is cut down to what the stack keeps ([`slim`]).
#[derive(Clone, Debug)]
pub struct Ready {
    pub card: Notification,
    pub image: Option<DecodedPicture>,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum NotifMsg {
    /// The daemon's whole active set: a cold start, a worker reconnect, or a
    /// surface reopening.
    Seed(Arc<Vec<Ready>>),
    /// One card, new or replaced in place.
    Arrived(Arc<Ready>),
    /// The daemon closed a card.
    Closed(u32),
    /// The daemon closed a card because its deadline passed: it goes, unless
    /// the pointer is on it, and then once the pointer has left.
    DaemonExpired(u32),
    /// DND hid a card without closing it.
    Suppressed(u32),
    /// After a seed under DND: the cards it still hides, as `(id,
    /// created_at_ms)`. Any other hidden card was closed in the meantime.
    StillHidden(Arc<Vec<(u32, u64)>>),
    /// The daemon's do-not-disturb flag.
    Dnd(bool),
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
    Dismiss(u32),
    /// The card's body (or a link in it) was clicked: its `default` action
    /// when it has one (the notification spec's "the notification was
    /// clicked"), otherwise a dismissal.
    Activate(u32),
    /// One of the card's action buttons was clicked.
    Action { id: u32, key: String },
}

/// The stack's state: the [`NotifModel`], which holds one record per card
/// (its popup's state, timer, hover and image), and what acts on it.
///
/// Nothing here blocks: cards and images arrive prepared ([`Ready`]), and
/// the commands it issues ([`NotifierCommands::dismiss`],
/// [`NotifierCommands::invoke_action`]) are sent without waiting for a
/// reply.
pub struct NotifView {
    pub stack: NotifModel,
    cmds: Rc<dyn NotifierCommands>,
    next_generation: u64,
    /// Where the model goes when this surface ends ([`Kept`]).
    kept: Option<Kept>,
    /// How long a card's popup stays up, by urgency ([`timeout_for`]).
    timeout: fn(Urgency) -> Option<Duration>,
}

impl NotifView {
    #[must_use]
    pub fn new(cmds: Rc<dyn NotifierCommands>) -> Self {
        Self {
            stack: NotifModel::default(),
            cmds,
            next_generation: 0,
            kept: None,
            timeout: timeout_for,
        }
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

    /// Replace the popup timeout policy (by default [`timeout_for`]). A
    /// harness that drives cards by hand turns timeouts off, so a slow run
    /// never loses a card to its clock mid-test.
    #[must_use]
    pub fn with_timeouts(mut self, timeout: fn(Urgency) -> Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// The cards on screen: the newest [`MAX_SHOWN`] of the visible stack.
    #[must_use]
    pub fn shown(&self) -> Vec<&Notification> {
        self.stack
            .up()
            .take(MAX_SHOWN)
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
        self.sync_holds(false)
    }

    /// [`NotifView::sync`]; `afresh` asks for every hold again (see
    /// [`NotifModel::holds`]).
    fn sync_holds(&mut self, afresh: bool) -> Cmd<NotifMsg> {
        self.stack.settle(MAX_SHOWN);
        for (id, hold) in self.stack.holds(MAX_SHOWN, afresh) {
            self.cmds.hold_expiry(id, hold);
        }
        let due: Vec<u32> = self
            .stack
            .up()
            .take(MAX_SHOWN)
            .filter(|card| card.timer.is_none() && !card.hovered)
            .map(|card| card.n.id)
            .collect();
        Cmd::Batch(due.into_iter().map(|id| self.arm(id)).collect())
    }

    /// Whether a card is resident: the daemon keeps it after an action, so
    /// the stack must not drop it either.
    fn resident(&self, id: u32) -> bool {
        self.stack.card(id).is_some_and(|card| card.n.resident)
    }

    /// Whether `id` is on screen but no longer live: no command about it
    /// means anything to the daemon, and a click only puts it away.
    fn closed(&self, id: u32) -> bool {
        self.stack.card(id).is_some_and(Card::is_closed)
    }
}

impl Drop for NotifView {
    fn drop(&mut self) {
        let Some(mut kept) = self.kept.as_ref().and_then(|kept| kept.lock().ok()) else {
            return;
        };
        // No leave will come for a card under the pointer: let go of it now,
        // as there may be no next surface to do it.
        self.stack.pointer_gone();
        for (id, hold) in self.stack.holds(MAX_SHOWN, false) {
            self.cmds.hold_expiry(id, hold);
        }
        self.stack.surface_ended();
        *kept = std::mem::take(&mut self.stack);
    }
}

pub fn update(m: &mut NotifView, msg: NotifMsg) -> Cmd<NotifMsg> {
    match msg {
        NotifMsg::Seed(ready) => {
            m.stack.reseed(
                ready
                    .iter()
                    .map(|r| (r.card.clone(), r.image.clone()))
                    .collect(),
            );
            m.sync_holds(true)
        }
        NotifMsg::StillHidden(hidden) => {
            m.stack.still_hidden(&hidden);
            m.sync()
        }
        NotifMsg::Arrived(ready) => {
            m.stack.arrive(ready.card.clone(), ready.image.clone());
            m.sync()
        }
        NotifMsg::Closed(id) => {
            m.stack.apply_closed(id);
            m.sync()
        }
        NotifMsg::DaemonExpired(id) => {
            m.stack.apply_expired(id);
            m.sync()
        }
        NotifMsg::Suppressed(id) => {
            m.stack.apply_suppressed(id);
            m.sync()
        }
        NotifMsg::Dnd(on) => {
            m.stack.set_dnd(on);
            m.sync()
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
        NotifMsg::Dismiss(id) | NotifMsg::Activate(id) | NotifMsg::Action { id, .. }
            if m.closed(id) =>
        {
            m.stack.apply_closed(id);
            m.sync()
        }
        NotifMsg::Dismiss(id) => {
            m.cmds.dismiss(id);
            // The daemon confirms with a close; dropping the card now keeps
            // a click from feeling ignored while that round trip runs.
            m.stack.apply_closed(id);
            m.sync()
        }
        NotifMsg::Activate(id) => {
            let has_default = m
                .stack
                .card(id)
                .is_some_and(|card| card.n.actions.iter().any(|a| a.key == DEFAULT_ACTION));
            if has_default {
                update(
                    m,
                    NotifMsg::Action {
                        id,
                        key: DEFAULT_ACTION.to_string(),
                    },
                )
            } else if m.resident(id) {
                // A resident card stays until its app removes it: a click
                // with nothing to invoke only puts its popup away.
                m.stack.put_away(id);
                m.sync()
            } else {
                update(m, NotifMsg::Dismiss(id))
            }
        }
        NotifMsg::Action { id, key } => {
            let resident = m.resident(id);
            m.cmds.invoke_action(id, &key);
            // The daemon closes a non-resident card itself after its action
            // (reason: dismissed); drop it here without waiting for that.
            if !resident {
                m.stack.apply_closed(id);
            }
            m.sync()
        }
    }
}

#[must_use]
pub fn view(m: &NotifView) -> View<NotifMsg> {
    let stack = box_(
        Orientation::Vertical,
        m.stack.up().take(MAX_SHOWN).map(card).collect::<Vec<_>>(),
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
/// (a click activates the card), and a row of its non-default actions
/// (insensitive once the notification is closed: they reach no one).
fn card(up: &Card) -> View<NotifMsg> {
    let (n, image) = (&up.n, up.image.as_ref());
    let id = n.id;
    let header = box_(
        Orientation::Horizontal,
        [
            card_icon(n, image),
            label(&clamp_line(&n.app_name))
                .class("app-name")
                .xalign(0.0)
                .ellipsize(Ellipsize::End)
                .hexpand(true),
            button("×")
                .id(&format!("notif_close_{id}"))
                .class("close")
                .class("flat")
                .on_click(NotifMsg::Dismiss(id)),
        ],
    )
    .halign(Align::Fill);
    let mut text = vec![
        label(&clamp_line(&n.summary))
            .class("summary")
            .xalign(0.0)
            .wrap(true)
            .lines(SUMMARY_LINES)
            .ellipsize(Ellipsize::End)
            .halign(Align::Fill),
    ];
    let body = clamp_body(&n.body);
    if !body.is_empty() {
        text.push(
            label(&body)
                .id(&format!("notif_text_{id}"))
                .class("body")
                .xalign(0.0)
                .wrap(true)
                .lines(BODY_LINES)
                .ellipsize(Ellipsize::End)
                .markup(true)
                .halign(Align::Fill)
                // A link takes its own click (the label handles it before the
                // card's button sees it): make it the card's click too, so
                // markup can never make the body unclickable.
                .on_activate_link(move |_| NotifMsg::Activate(id)),
        );
    }
    // Every row and every text stretches across the card (`Align::Fill`): a
    // box centres a child that asks for nothing at the child's own width,
    // and a text's own width is its whole length on one line, so anything
    // left centred would wrap nowhere and push the card past the surface.
    let content = button_from(box_(Orientation::Vertical, text).halign(Align::Fill))
        .halign(Align::Fill)
        .id(&format!("notif_body_{id}"))
        .class("notification-content")
        .class("flat")
        .on_click(NotifMsg::Activate(id));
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
                    .into_iter()
                    .enumerate()
                    .map(|(index, action)| {
                        // Ellipsized: an unwrapped label is as wide as its
                        // text, and a long one would push the card past the
                        // surface.
                        button_from(label(&clamp_line(&action.label)).ellipsize(Ellipsize::End))
                            .id(&format!("notif_action_{id}_{index}"))
                            .hexpand(true)
                            .on_click(NotifMsg::Action {
                                id,
                                key: action.key.clone(),
                            })
                    })
                    .collect::<Vec<_>>(),
            )
            .class("actions")
            .sensitive(!up.is_closed())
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

/// The card's icon: its decoded image, a themed icon by name, or the app
/// name's first letter when there is neither (or the image did not decode).
fn card_icon(n: &Notification, image: Option<&DecodedPicture>) -> View<NotifMsg> {
    let id = n.id;
    if let Some(image) = image {
        return picture_sized(image, ICON_SIZE, ICON_SIZE)
            .id(&format!("notif_icon_{id}"))
            .class("icon");
    }
    if let IconSource::Named(name) = &n.icon
        && !has_image(&n.icon)
        && !name.is_empty()
        && !name.contains('/')
    {
        return image_named(name)
            .pixel_size(ICON_SIZE)
            .id(&format!("notif_icon_{id}"))
            .class("icon");
    }
    glyph(n)
}

/// Whether `icon` is an image to decode (a file or raw pixels) rather than a
/// themed icon's name.
fn has_image(icon: &IconSource) -> bool {
    match icon {
        IconSource::Named(name) => icon_path(name).is_some(),
        IconSource::Pixels { .. } => true,
        _ => false,
    }
}

/// The file an `app_icon`/`image-path` names: an absolute path or a local
/// `file://` URI (`file:///p` or `file://localhost/p`, percent-escapes
/// decoded). `None` for a themed icon's name, or another host's file.
fn icon_path(name: &str) -> Option<PathBuf> {
    let path = match name.strip_prefix("file://") {
        Some(uri) => percent_decode(uri.strip_prefix("localhost").unwrap_or(uri))?,
        None => name.to_string(),
    };
    path.starts_with('/').then(|| PathBuf::from(path))
}

/// `%XX` escapes decoded; `None` for a malformed escape or non-UTF-8 result.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Decode raw `image-data` pixels (in memory: no deadline needed).
fn decode_pixels(icon: &IconSource) -> Option<DecodedPicture> {
    let IconSource::Pixels {
        width,
        height,
        rowstride,
        has_alpha,
        bits_per_sample,
        channels,
        data,
    } = icon
    else {
        return None;
    };
    let (width, height) = (u32::try_from(*width).ok()?, u32::try_from(*height).ok()?);
    let rgba = image_data_to_rgba(
        width,
        height,
        usize::try_from(*rowstride).ok()?,
        *has_alpha,
        *bits_per_sample,
        *channels,
        data,
    )?;
    DecodedPicture::from_rgba(width, height, &rgba)
}

/// The notification spec's `image-data` (`(iiibiiay)`) as tightly packed
/// RGBA: 8 bits per sample, 3 channels (RGB) or 4 (RGBA, when `has_alpha`),
/// rows `rowstride` bytes apart. Every field comes from another process, so
/// anything inconsistent, or larger than the toolkit decodes
/// ([`source_fits`]; a larger image than it keeps is scaled down after), is
/// `None`.
fn image_data_to_rgba(
    width: u32,
    height: u32,
    rowstride: usize,
    has_alpha: bool,
    bits_per_sample: i32,
    channels: i32,
    data: &[u8],
) -> Option<Vec<u8>> {
    let expected_channels = if has_alpha { 4 } else { 3 };
    if bits_per_sample != 8 || channels != expected_channels {
        return None;
    }
    if !source_fits(width, height) {
        return None;
    }
    let (w, h, c) = (width as usize, height as usize, expected_channels as usize);
    let row = w * c;
    if rowstride < row || data.len() < rowstride * (h - 1) + row {
        return None;
    }
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let line = &data[y * rowstride..y * rowstride + row];
        for px in line.chunks_exact(c) {
            rgba.extend_from_slice(&px[..3]);
            rgba.push(if has_alpha { px[3] } else { 0xff });
        }
    }
    Some(rgba)
}

fn glyph(n: &Notification) -> View<NotifMsg> {
    let initial = n
        .app_name
        .chars()
        .find(|c| !c.is_control() && !c.is_whitespace())
        .map(|c| c.to_uppercase().collect::<String>())
        .unwrap_or_else(|| "•".to_string());
    label(&initial)
        .id(&format!("notif_glyph_{}", n.id))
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

/// A body from another process, bounded, keeping its line breaks.
fn clamp_body(s: &str) -> String {
    // Line breaks stay (a CRLF one too); any other control character, a tab
    // say, is a space.
    let filtered: String = s
        .replace("\r\n", "\n")
        .chars()
        .map(|c| if c != '\n' && c.is_control() { ' ' } else { c })
        .collect();
    cut_body(&filtered, MAX_BODY_CHARS).trim().to_string()
}

/// The start of a markup `body`, up to `chars` characters of the text it
/// shows. Tags count for nothing (a long link address must not use up the
/// text behind it) and an entity counts as the one character it is, both told
/// apart as the toolkit's parser does: any `<` with a `>` after it opens a
/// tag. So a cut never lands inside either.
///
/// What is not shown is bounded on its own: past [`MAX_TAGS`] tags the rest
/// are dropped, as is one longer than [`MAX_TAG_LEN`], except that a link
/// stays one, without its address (a click on it is the card's).
fn cut_body(body: &str, chars: usize) -> String {
    let mut out = String::new();
    let (mut shown, mut tags) = (0, 0);
    let mut rest = body;
    let last_close = body.rfind('>').unwrap_or(0);
    loop {
        // Every tag up to the next character shown.
        while rest.starts_with('<') && body.len() - rest.len() < last_close {
            let end = rest.find('>').map_or(rest.len(), |at| at + 1);
            let tag = &rest[..end];
            tags += 1;
            if tags <= MAX_TAGS && tag.len() <= MAX_TAG_LEN {
                out.push_str(tag);
            } else if tags <= MAX_TAGS && tag.starts_with("<a ") {
                out.push_str("<a href=\"\">");
            }
            rest = &rest[end..];
        }
        let Some(c) = rest.chars().next().filter(|_| shown < chars) else {
            return out;
        };
        let end = entity_len(rest).unwrap_or(c.len_utf8());
        out.push_str(&rest[..end]);
        rest = &rest[end..];
        shown += 1;
    }
}

/// The length of the markup entity `s` starts with, if it does: one the
/// parser shows as a single character.
fn entity_len(s: &str) -> Option<usize> {
    let body = s.strip_prefix('&')?;
    let end = body.bytes().take(MAX_ENTITY_LEN).position(|b| b == b';')?;
    let name = &body[..end];
    let known = match name.strip_prefix('#') {
        Some(number) => {
            let (digits, radix) = match number.strip_prefix(['x', 'X']) {
                Some(hex) => (hex, 16),
                None => (number, 10),
            };
            u32::from_str_radix(digits, radix)
                .ok()
                .and_then(char::from_u32)
                .is_some()
        }
        None => ["amp", "lt", "gt", "quot", "apos"].contains(&name),
    };
    known.then_some(end + 2)
}

/// The most tags kept in a body, and the longest.
const MAX_TAGS: usize = 64;
const MAX_TAG_LEN: usize = 256;

/// The longest entity the markup parser takes, without its `&`
/// (`#x10FFFF;`, and one to spare).
const MAX_ENTITY_LEN: usize = 10;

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

/// Whether `id` names a card (`notif_7`), not one of its parts
/// (`notif_body_7`, `notif_close_7`, …).
#[must_use]
pub fn is_card_id(id: &str) -> bool {
    id.strip_prefix("notif_")
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// The border box of every card the window has laid out, in stack order.
#[must_use]
pub fn card_boxes(w: &Window) -> Vec<Rect> {
    w.allocations()
        .into_iter()
        .filter(|(id, _)| is_card_id(id))
        .map(|(_, alloc)| alloc.border_box)
        .collect()
}

/// The once-a-frame hook: keep the input region on the cards, so the
/// transparent rest of the surface passes clicks through. It only sends a
/// region when a card's box changed.
pub fn frame_hook() -> impl FnMut(&Window) + 'static {
    // The pixels of the last region sent, so a settled stack sends none.
    let mut last: Option<Vec<(i32, i32, i32, i32)>> = None;
    move |w: &Window| {
        let stack = w.allocation("notifications").map(|a| a.border_box);
        let Some(region) = input_region(stack, &card_boxes(w)) else {
            return;
        };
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
/// one factory, so the two cannot drift apart.
#[must_use]
pub fn build_app(model: NotifView, inbox: Inbox<NotifMsg>) -> App<NotifView, NotifMsg> {
    // Cards must fit the stack's width: a long summary ellipsizes and a
    // long body wraps inside it rather than widening the layout.
    App::new(model, update, view)
        .with_root_width_capped(true)
        .with_inbox(inbox)
        .on_frame(frame_hook())
}

/// The path from the notification worker to the live stack surface.
///
/// Everything that touches the bus or a file on the stack's behalf happens
/// here, on the caller's thread (the worker's forward thread, or a surface's
/// seeding thread), never on the stack's own: fetching a card, reading the
/// active set, decoding an image. That work is serialized by its own lock,
/// so a seed and the deltas around it reach the inbox in the order they
/// were read: a delta processed before the seed's read is reflected in it,
/// one after it is queued behind it. Attaching, detaching and the kept model
/// never take that lock: a stalled daemon or file must not hold up a
/// surface opening.
#[derive(Clone)]
pub struct Bridge {
    /// Which surface is live; held only to read or swap it.
    link: Arc<Mutex<Link>>,
    /// The bus and file work, one at a time, in order.
    resolver: Arc<Mutex<Resolver>>,
    /// The model between surfaces.
    kept: Kept,
    /// The one notifier connection, the stack surfaces' commands (dismiss,
    /// invoke) and the bridge's reads (`GetActive`, `GetNotification`)
    /// alike: its reads wait for the commands sent before them, so a seed
    /// never shows a card the user has just dismissed.
    cmds: Arc<dyn NotifierCommands + Send + Sync>,
}

struct Link {
    /// The live surface's inbox and its generation; `None` while no surface
    /// is open (updates are dropped; the next surface seeds afresh).
    sender: Option<(u64, InboxSender<NotifMsg>)>,
    generation: u64,
    /// The live surface is missing cards, because its seed or the read of a
    /// new card failed (the daemon was busy or gone): the next update seeds
    /// it first.
    seed_failed: bool,
}

/// The stack's model between two surfaces the [`Bridge`] feeds: a surface
/// takes it when it opens and puts it back when it ends
/// ([`NotifView::with_kept`]). While a surface is open the model is its own,
/// and this is empty.
pub type Kept = Arc<Mutex<NotifModel>>;

/// How often, and how far apart, a surface's seed is tried before it is
/// left to the next update (see [`Link::seed_failed`]).
const SEED_ATTEMPTS: u32 = 5;
#[cfg(not(test))]
const SEED_FIRST_RETRY: Duration = Duration::from_millis(250);
#[cfg(test)]
const SEED_FIRST_RETRY: Duration = Duration::from_millis(5);

impl Bridge {
    #[must_use]
    pub fn new(cmds: Arc<dyn NotifierCommands + Send + Sync>) -> Self {
        Bridge {
            link: Arc::new(Mutex::new(Link {
                sender: None,
                generation: 0,
                seed_failed: false,
            })),
            resolver: Arc::new(Mutex::new(Resolver {
                cmds: Arc::clone(&cmds),
                icons: IconDecoder::default(),
            })),
            kept: Kept::default(),
            cmds,
        }
    }

    /// The notifier connection the bridge reads through, for a surface's own
    /// commands (see the field's doc).
    #[must_use]
    pub fn commands(&self) -> Arc<dyn NotifierCommands + Send + Sync> {
        Arc::clone(&self.cmds)
    }

    /// The live surface, as `(generation, inbox, seed_failed)`.
    fn live(&self) -> Option<(u64, InboxSender<NotifMsg>, bool)> {
        let link = self.link.lock().ok()?;
        let (generation, sender) = link.sender.clone()?;
        Some((generation, sender, link.seed_failed))
    }

    /// Send `msgs` to the surface attached as `generation`, if it is still
    /// the live one. A failed send means the surface is closing; its
    /// successor seeds afresh.
    fn send_to(&self, generation: u64, msgs: Vec<NotifMsg>) {
        let Some((current, sender, _)) = self.live() else {
            return;
        };
        if current != generation {
            return;
        }
        for msg in msgs {
            let _ = sender.send(msg);
        }
    }

    /// Hand a worker update to the live surface, resolved. A surface whose
    /// seed never landed is seeded instead, from a fresh read.
    pub fn deliver(&self, update: NotifUpdate) {
        if self.live().is_none() {
            return;
        }
        let Ok(mut resolver) = self.resolver.lock() else {
            return;
        };
        // Read under the resolver lock: the surface may have changed, or
        // been seeded, while this waited for it.
        let Some((generation, _, seed_failed)) = self.live() else {
            return;
        };
        if seed_failed && self.seed_once(&mut resolver, generation) {
            // The fresh seed already reflects this update.
            return;
        }
        let Ok(msgs) = resolver.resolve(update) else {
            // The card could not be read, which does not mean it is gone:
            // dropping it here would lose its popup. Read the whole set
            // instead, now or, failing that too, at the next update.
            if !self.seed_once(&mut resolver, generation) {
                self.mark_unseeded(generation);
            }
            return;
        };
        self.send_to(generation, msgs);
    }

    /// The surface attached as `generation` lacks a seed: the next update
    /// seeds it (see [`Link::seed_failed`]).
    fn mark_unseeded(&self, generation: u64) {
        if let Ok(mut link) = self.link.lock()
            && link.generation == generation
        {
            link.seed_failed = true;
        }
    }

    /// Seed the surface attached as `generation` on a thread of its own,
    /// started by `spawn`. When none can be started, the next update seeds
    /// it, on the thread that delivers it.
    fn seed_aside(
        &self,
        generation: u64,
        spawn: &dyn Fn(&'static str, Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    ) {
        let seeding = self.clone();
        if let Err(err) = spawn("notif-seed", Box::new(move || seeding.seed(generation))) {
            tracing::warn!(%err, "no thread to seed the notification stack; left to the next update");
            self.mark_unseeded(generation);
        }
    }

    /// Make `sender` the live surface's inbox. Returns its generation, for
    /// seeding it and for detaching it when it ends; `None` when the lock is
    /// poisoned.
    pub fn attach(&self, sender: InboxSender<NotifMsg>) -> Option<u64> {
        let mut link = self.link.lock().ok()?;
        link.generation += 1;
        let generation = link.generation;
        link.sender = Some((generation, sender));
        link.seed_failed = false;
        Some(generation)
    }

    /// Seed the surface attached as `generation` from the daemon, retrying
    /// a failed read with a growing pause (the lock is free between tries,
    /// so updates keep flowing). Past the last try the surface is marked
    /// [`Link::seed_failed`], and the next update seeds it.
    fn seed(&self, generation: u64) {
        let mut pause = SEED_FIRST_RETRY;
        for attempt in 1..=SEED_ATTEMPTS {
            {
                let Ok(mut resolver) = self.resolver.lock() else {
                    return;
                };
                if self
                    .live()
                    .is_none_or(|(current, _, _)| current != generation)
                {
                    return;
                }
                if self.seed_once(&mut resolver, generation) {
                    return;
                }
            }
            tracing::warn!(
                attempt,
                "reading the active notifications failed; the stack is unseeded"
            );
            if attempt < SEED_ATTEMPTS {
                std::thread::sleep(pause);
                pause *= 2;
            }
        }
        self.mark_unseeded(generation);
        tracing::error!("the notification stack stays unseeded until the next notification update");
    }

    /// One seed of the surface attached as `generation`, under the resolver
    /// lock the caller holds: its DND flag first (so the seed is filtered by
    /// it), then its active set. `false` when the active set could not be
    /// read.
    fn seed_once(&self, resolver: &mut Resolver, generation: u64) -> bool {
        let Some(active) = resolver.cmds.get_active() else {
            return false;
        };
        let msgs = resolver.seed(active);
        if let Ok(mut link) = self.link.lock()
            && link.generation == generation
        {
            link.seed_failed = false;
        }
        self.send_to(generation, msgs);
        true
    }

    /// Where the model waits between surfaces.
    #[must_use]
    pub fn kept(&self) -> Kept {
        Arc::clone(&self.kept)
    }

    /// The surface attached as `generation` has ended.
    fn detach(&self, generation: u64) {
        if let Ok(mut link) = self.link.lock()
            && link.sender.as_ref().is_some_and(|(g, _)| *g == generation)
        {
            link.sender = None;
        }
    }
}

/// A card cut down to what the stack keeps, once its image is decoded: every
/// string bounded, and raw `image-data` replaced by a digest of its bytes.
/// The digest still tells one image from another when a card is compared with
/// its earlier self, without up to [`HISTORY_MAX`] cards holding on to
/// megabytes each.
fn slim(mut card: Notification) -> Notification {
    fn cut(s: &mut String, chars: usize) {
        if let Some((at, _)) = s.char_indices().nth(chars) {
            s.truncate(at);
            s.shrink_to_fit();
        }
    }
    cut(&mut card.app_name, MAX_KEPT_LINE);
    cut(&mut card.summary, MAX_KEPT_LINE);
    card.body = cut_body(&card.body, MAX_KEPT_BODY);
    if let Some(category) = &mut card.category {
        cut(category, MAX_KEPT_LINE);
    }
    card.actions.retain(|a| a.key.len() <= MAX_ACTION_KEY);
    if card.actions.len() > MAX_KEPT_ACTIONS {
        // The default action is the card's own click, wherever it is listed.
        let mut room = MAX_KEPT_ACTIONS;
        card.actions.retain(|a| {
            let keep = a.key == DEFAULT_ACTION || room > 0;
            room = room.saturating_sub(1);
            keep
        });
        card.actions.truncate(MAX_KEPT_ACTIONS + 1);
        card.actions.shrink_to_fit();
    }
    for action in &mut card.actions {
        cut(&mut action.label, MAX_KEPT_LINE);
    }
    match &mut card.icon {
        // Longer than any path the kernel takes: it names nothing.
        IconSource::Named(name) if name.len() > 3 * 4096 => card.icon = IconSource::None,
        IconSource::Pixels { data, .. } => {
            use std::hash::{Hash as _, Hasher as _};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            data.hash(&mut hasher);
            *data = hasher.finish().to_ne_bytes().to_vec();
        }
        _ => {}
    }
    card
}

/// Turns worker updates into stack messages: fetches the card a
/// `NotificationAdded` names, and decodes every card's image.
struct Resolver {
    cmds: Arc<dyn NotifierCommands + Send + Sync>,
    icons: IconDecoder,
}

impl Resolver {
    /// `Err` when a card the update names could not be read.
    fn resolve(&mut self, update: NotifUpdate) -> Result<Vec<NotifMsg>, Unreachable> {
        Ok(match update {
            // The worker read this set on its own connection, which never
            // waits for the commands queued on this one: re-read it here, so
            // a card dismissed a moment ago is not shown again. The worker's
            // copy is the fallback when the read fails.
            NotifUpdate::Snapshot(active) => {
                let fresh = self.cmds.get_active();
                if fresh.is_none() {
                    tracing::warn!(
                        "re-reading the active notifications failed; using the worker's"
                    );
                }
                self.seed(fresh.unwrap_or(active))
            }
            // The signal carries the id only. A card that is already gone
            // again (closed between the signal and this read) is not shown.
            NotifUpdate::Added(id) => self
                .cmds
                .get_notification(id)?
                .map(|card| {
                    let image = self
                        .icons
                        .decode(&card.icon, Instant::now() + ICON_DEADLINE);
                    NotifMsg::Arrived(Arc::new(Ready {
                        card: slim(card),
                        image,
                    }))
                })
                .into_iter()
                .collect(),
            NotifUpdate::Removed(id) => vec![NotifMsg::Closed(id)],
            NotifUpdate::Expired(id) => vec![NotifMsg::DaemonExpired(id)],
            NotifUpdate::Suppressed(id) => vec![NotifMsg::Suppressed(id)],
            NotifUpdate::DndChanged(on) => vec![NotifMsg::Dnd(on)],
            // The daemon closes a non-resident card after its action and
            // says so with a close; nothing to show for the invocation.
            NotifUpdate::ActionInvoked { .. } => Vec::new(),
        })
    }

    /// A seed from the daemon's active set: its DND flag first (a daemon
    /// that restarted starts with DND off, and the seed is filtered by it),
    /// then the cards.
    fn seed(&mut self, mut active: Vec<Notification>) -> Vec<NotifMsg> {
        let dnd = self.cmds.get_dnd();
        let mut msgs: Vec<NotifMsg> = dnd.map(NotifMsg::Dnd).into_iter().collect();
        // Bound before decoding: the stack never shows more than the
        // model's history holds, and that is the newest. (The set itself
        // comes in the order its ids were first given out.)
        active.sort_by_key(|card| card.created_at_ms);
        let skip = active.len().saturating_sub(HISTORY_MAX);
        let cards: Vec<Notification> = active.into_iter().skip(skip).collect();
        // Images newest first, under one budget for the whole seed: the
        // newest cards are the ones on screen, and a set of slow files must
        // not hold every update behind this seed for long.
        let budget = Instant::now() + SEED_ICON_BUDGET;
        let mut images: Vec<Option<DecodedPicture>> = vec![None; cards.len()];
        for i in (0..cards.len()).rev() {
            let deadline = budget.min(Instant::now() + ICON_DEADLINE);
            images[i] = self.icons.decode(&cards[i].icon, deadline);
        }
        let ready = cards
            .into_iter()
            .zip(images)
            .map(|(card, image)| Ready {
                card: slim(card),
                image,
            })
            .collect();
        msgs.push(NotifMsg::Seed(Arc::new(ready)));
        // The active set leaves out what DND hides, so the stack keeps its
        // hidden cards through a seed; this says which of them still live.
        if dnd == Some(true)
            && let Some(hidden) = self.cmds.get_suppressed()
        {
            msgs.push(NotifMsg::StillHidden(Arc::new(hidden)));
        }
        msgs
    }
}

/// How long one icon file may take to read and decode. Past it the card
/// shows its glyph: a file on a stalled mount must not hold up every
/// notification behind it.
const ICON_DEADLINE: Duration = Duration::from_millis(500);

/// How long one seed may spend reading icon files, all told. Past it, the
/// rest of its cards show their glyphs (raw `image-data` still decodes).
const SEED_ICON_BUDGET: Duration = Duration::from_secs(1);

/// How many icon reads may be past their deadline at once. Each is a thread
/// blocked in the kernel that nothing can cancel (what the decoders
/// themselves may cost is bounded, see `icedtea_ui`); past this many, file
/// icons are not read (raw `image-data` still is) until one returns, or
/// [`STUCK_FOR`] has passed.
const MAX_STUCK_DECODES: usize = 4;

/// When a read is taken for one that never returns, and no longer counted: a
/// few dead files must not cost every app its icons until the shell restarts.
const STUCK_FOR: Duration = Duration::from_secs(60);

/// The most icon reads there may ever be, those that never return included:
/// what bounds the threads they leave behind.
const MAX_READS: usize = 64;

/// Decodes card images, files under a deadline.
struct IconDecoder {
    /// The file reads still running. One read at a time is waited for, so all
    /// but that one are past their deadline.
    reads: Arc<Mutex<Vec<Read>>>,
    /// How a file is read and decoded; a test swaps in a stalled one.
    read: fn(&std::path::Path) -> Option<DecodedPicture>,
}

/// One running read of an icon file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Read {
    path: PathBuf,
    since: Instant,
}

impl Default for IconDecoder {
    fn default() -> Self {
        Self {
            reads: Arc::default(),
            read: read_icon_file,
        }
    }
}

/// An icon file: an SVG document rendered (at twice the card's icon size,
/// so it stays sharp on a 2x output), anything else decoded.
fn read_icon_file(path: &std::path::Path) -> Option<DecodedPicture> {
    let svg = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));
    if svg {
        DecodedPicture::from_svg_file(path, ICON_SIZE * 2)
    } else {
        DecodedPicture::from_file(path)
    }
}

impl IconDecoder {
    /// List a read of `path`, unless too many are stuck, or one of the same
    /// file is.
    fn admit(&self, path: PathBuf) -> Option<Running> {
        let mut reads = self.reads.lock().unwrap_or_else(|err| err.into_inner());
        let stuck = reads
            .iter()
            .filter(|read| read.since.elapsed() < STUCK_FOR)
            .count();
        if stuck >= MAX_STUCK_DECODES
            || reads.len() >= MAX_READS
            || reads.iter().any(|read| read.path == path)
        {
            tracing::debug!(?path, "icon reads are stuck; showing the glyph");
            return None;
        }
        let read = Read {
            path,
            since: Instant::now(),
        };
        reads.push(read.clone());
        Some(Running {
            read,
            reads: Arc::clone(&self.reads),
        })
    }

    /// Decode `icon`; a file read gives up at `deadline`.
    fn decode(&self, icon: &IconSource, deadline: Instant) -> Option<DecodedPicture> {
        match icon {
            IconSource::Named(name) => {
                let path = icon_path(name)?;
                let wait = deadline.checked_duration_since(Instant::now())?;
                let running = self.admit(path)?;
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                let read = self.read;
                // Should the thread not start, `running` is dropped with the
                // closure, and the read is off the list again.
                std::thread::Builder::new()
                    .name("notif-icon".into())
                    .spawn(move || {
                        let icon = read(&running.read.path);
                        // Off the list before anyone hears of it.
                        drop(running);
                        let _ = tx.send(icon);
                    })
                    .ok()?;
                rx.recv_timeout(wait).ok().flatten()
            }
            IconSource::Pixels { .. } => decode_pixels(icon),
            _ => None,
        }
    }
}

/// Keeps a [`Read`] on the list until dropped: however the read ends, a panic
/// in a decoder included.
struct Running {
    read: Read,
    reads: Arc<Mutex<Vec<Read>>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        // Nothing panics with the list locked, so it is as good poisoned.
        let mut reads = self.reads.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(at) = reads.iter().position(|read| *read == self.read) {
            reads.swap_remove(at);
        }
    }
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

/// Start the stack's two threads, the forwarder (worker updates into the
/// bridge) and the surface (`supervise`), all or nothing: `true` when both
/// run, and then the caller starts the worker that feeds `updates`.
///
/// The forwarder starts first but waits for word that the surface started
/// too. If that spawn fails it is told to stop, so no thread is left running
/// half a pipeline: a surface fed by no one would keep a critical card up
/// forever, a forwarder with no surface would only log a misleading
/// "channel closed".
pub fn start(
    bridge: Bridge,
    updates: async_channel::Receiver<NotifUpdate>,
    spawn: &dyn Fn(&'static str, Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
) -> bool {
    let (go_tx, go_rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let forward = bridge.clone();
    let forwarding = spawn(
        "notif-forward",
        Box::new(move || {
            if go_rx.recv() != Ok(true) {
                return;
            }
            while let Ok(update) = updates.recv_blocking() {
                forward.deliver(update);
            }
            tracing::warn!("the notification worker's channel closed; popups have stopped");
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
    // Subscribe before the seed (the worker's own rule): deltas reach this
    // inbox from here on, and the bridge's lock orders them around the
    // seed. The seed itself reads the bus and decodes images, so it runs on
    // a thread of its own while this one opens the window.
    let Some(generation) = bridge.attach(sender) else {
        return;
    };
    bridge.seed_aside(generation, &spawn_named);
    let window = match icedtea_ui::window::Window::open(
        spec(),
        crate::style::notif_sheet(),
        icedtea_ui::text::FontDatabase::new(),
    ) {
        Ok(window) => window,
        Err(err) => {
            tracing::error!(%err, "the notification stack could not open its layer surface");
            bridge.detach(generation);
            return;
        }
    };
    let mut app = build_app(NotifView::new(cmds).with_kept(bridge.kept()), inbox);
    // The stack's probe lines, beside `$ICEDTEA_PROBE_REPORT` (the panel's
    // own pattern in `main.rs`). Only a harness sets the env var.
    if let Some(value) = std::env::var_os("ICEDTEA_PROBE_REPORT") {
        let mut path = PathBuf::from(value);
        path.set_extension("notifications");
        app = app.with_probe_report(path);
    }
    if let Err(err) = app.run(window) {
        tracing::error!(%err, "the notification stack's event loop failed");
    }
    bridge.detach(generation);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notif_client::{MockNotifier, mk_test_notification};

    fn mk(app: &str, id: u32) -> Notification {
        mk_test_notification(app, id)
    }

    fn view_with(active: Vec<Notification>) -> (NotifView, Arc<MockNotifier>) {
        let mock = Arc::new(MockNotifier::with_active(active));
        (NotifView::new(Rc::new(mock.clone())), mock)
    }

    /// A worker update, through the resolver the bridge runs, into the
    /// stack: what the forward thread does, inline.
    fn feed(m: &mut NotifView, mock: &Arc<MockNotifier>, update: NotifUpdate) -> Cmd<NotifMsg> {
        // A worker snapshot is the daemon's set as read: the daemon agrees
        // with it, as the resolver re-reads it.
        if let NotifUpdate::Snapshot(active) = &update {
            mock.set_active(active.clone());
        }
        let mut resolver = Resolver {
            cmds: mock.clone(),
            icons: IconDecoder::default(),
        };
        Cmd::Batch(
            resolver
                .resolve(update)
                .expect("the mock answers every read")
                .into_iter()
                .map(|msg| super::update(m, msg))
                .collect(),
        )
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
        assert!(armed(&feed(&mut m, &mock, NotifUpdate::Added(7))).is_empty());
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
        let cmd = feed(&mut m, &mock, NotifUpdate::Added(7));
        assert_eq!(m.stack.visible().len(), 1);
        let timers = armed(&cmd);
        assert_eq!(timers.len(), 1);
        assert_eq!((timers[0].0, timers[0].2), (7, Duration::from_secs(8)));
    }

    #[test]
    fn an_added_card_the_daemon_no_longer_has_is_not_shown() {
        let (mut m, mock) = view_with(Vec::new());
        let cmd = feed(&mut m, &mock, NotifUpdate::Added(7));
        assert!(m.stack.visible().is_empty());
        assert!(armed(&cmd).is_empty());
    }

    #[test]
    fn an_expired_popup_leaves_the_stack_but_not_the_daemon() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (id, generation, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(7)))[0];
        update(&mut m, NotifMsg::Expired { id, generation });
        // Only the popup's time is up: nothing is closed or dismissed, and
        // the notification stays live for the center.
        assert!(mock.closed().is_empty() && mock.dismissed().is_empty());
        assert!(m.stack.visible().is_empty());
        assert_eq!(m.stack.history().len(), 1);
        // A replace (new content) pops it again.
        let mut replaced = mk("mail", 7);
        replaced.body = "an update".into();
        mock.set_active(vec![replaced]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        assert_eq!(m.stack.visible().len(), 1);
    }

    #[test]
    fn hovering_pauses_the_timer_and_leaving_restarts_it() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (id, first, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(7)))[0];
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
        assert!(mock.closed().is_empty());
    }

    #[test]
    fn a_hovered_card_is_not_rearmed_by_other_updates() {
        let (mut m, mock) = view_with(vec![mk("mail", 7), mk("chat", 8)]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        update(
            &mut m,
            NotifMsg::Hover {
                id: 7,
                hovered: true,
            },
        );
        let timers = armed(&feed(&mut m, &mock, NotifUpdate::Added(8)));
        assert_eq!(timers.iter().map(|t| t.0).collect::<Vec<_>>(), vec![8]);
    }

    #[test]
    fn dismissing_dismisses_and_drops_the_card_at_once() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        update(&mut m, NotifMsg::Dismiss(7));
        assert_eq!(mock.dismissed(), vec![7]);
        assert!(
            mock.closed().is_empty(),
            "a dismissal is not a call's close"
        );
        assert!(m.stack.visible().is_empty());
    }

    #[test]
    fn an_action_is_invoked_and_the_card_dropped() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        update(
            &mut m,
            NotifMsg::Action {
                id: 7,
                key: "default".into(),
            },
        );
        assert_eq!(mock.invoked(), vec![(7, "default".to_string())]);
        // The daemon closes a non-resident card itself after its action.
        assert!(mock.closed().is_empty() && mock.dismissed().is_empty());
        assert!(m.stack.visible().is_empty());
    }

    #[test]
    fn a_body_click_invokes_the_default_action_or_dismisses() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        update(&mut m, NotifMsg::Activate(7));
        assert_eq!(mock.invoked(), vec![(7, "default".to_string())]);
        assert!(mock.dismissed().is_empty());

        let mut plain = mk("chat", 8);
        plain.actions.clear();
        let (mut m, mock) = view_with(vec![plain]);
        feed(&mut m, &mock, NotifUpdate::Added(8));
        update(&mut m, NotifMsg::Activate(8));
        assert!(mock.invoked().is_empty());
        assert_eq!(mock.dismissed(), vec![8]);
        assert!(m.stack.visible().is_empty());
    }

    #[test]
    fn a_resident_card_stays_after_its_action() {
        let mut card = mk("player", 7);
        card.resident = true;
        let (mut m, mock) = view_with(vec![card]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        update(
            &mut m,
            NotifMsg::Action {
                id: 7,
                key: "pause".into(),
            },
        );
        assert_eq!(mock.invoked(), vec![(7, "pause".to_string())]);
        assert!(mock.closed().is_empty());
        assert_eq!(m.stack.visible().len(), 1);
    }

    #[test]
    fn a_replaced_card_restarts_its_clock() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (_, first, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(7)))[0];
        let mut sent_again = mk("mail", 7);
        sent_again.created_at_ms += 1;
        mock.set_active(vec![sent_again]);
        let again = armed(&feed(&mut m, &mock, NotifUpdate::Added(7)));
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
        let cmd = feed(
            &mut m,
            &mock,
            NotifUpdate::Snapshot(vec![mk("a", 1), mk("b", 2)]),
        );
        let mut ids: Vec<u32> = armed(&cmd).iter().map(|t| t.0).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2]);
    }

    fn pixels(width: i32, height: i32, rowstride: i32, alpha: bool, data: Vec<u8>) -> IconSource {
        IconSource::Pixels {
            width,
            height,
            rowstride,
            has_alpha: alpha,
            bits_per_sample: 8,
            channels: if alpha { 4 } else { 3 },
            data,
        }
    }

    #[test]
    fn image_data_rows_are_repacked_as_rgba() {
        // 2x2 RGB with two bytes of row padding.
        let data = vec![
            1, 2, 3, 4, 5, 6, 0, 0, //
            7, 8, 9, 10, 11, 12,
        ];
        let rgba = image_data_to_rgba(2, 2, 8, false, 8, 3, &data).expect("valid image-data");
        assert_eq!(
            rgba,
            vec![1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
        );
        let alpha = image_data_to_rgba(1, 1, 4, true, 8, 4, &[1, 2, 3, 4]).expect("rgba");
        assert_eq!(alpha, vec![1, 2, 3, 4]);
    }

    #[test]
    fn inconsistent_image_data_is_refused() {
        // Too short for its rows, wrong depth, wrong channel count, a stride
        // shorter than a row, and an image larger than the toolkit draws.
        assert!(image_data_to_rgba(2, 2, 8, false, 8, 3, &[0; 13]).is_none());
        assert!(image_data_to_rgba(1, 1, 3, false, 16, 3, &[0; 6]).is_none());
        assert!(image_data_to_rgba(1, 1, 4, false, 8, 4, &[0; 4]).is_none());
        assert!(image_data_to_rgba(2, 1, 5, false, 8, 3, &[0; 6]).is_none());
        let side = icedtea_ui::widgets::picture::MAX_SOURCE_SIDE + 1;
        assert!(
            image_data_to_rgba(
                side,
                1,
                side as usize * 3,
                false,
                8,
                3,
                &vec![0; side as usize * 3]
            )
            .is_none()
        );
    }

    #[test]
    fn a_pixel_icon_is_decoded_once_and_dropped_with_its_card() {
        let mut card = mk("chat", 7);
        card.icon = pixels(2, 2, 8, true, vec![0x40; 16]);
        let (mut m, mock) = view_with(vec![card]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        let icon = image_of(&m, 7).expect("decoded");
        assert_eq!((icon.width(), icon.height()), (2, 2));
        update(&mut m, NotifMsg::Dismiss(7));
        assert!(image_of(&m, 7).is_none());
    }

    #[test]
    fn an_undecodable_image_falls_back_to_the_glyph() {
        let mut card = mk("chat", 7);
        card.icon = pixels(2, 2, 8, true, vec![0; 3]);
        let (mut m, mock) = view_with(vec![card]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        assert!(image_of(&m, 7).is_none());
        let mut themed = mk("mail", 8);
        themed.icon = IconSource::Named("mail-unread".into());
        assert!(!has_image(&themed.icon), "a themed name is not decoded");
    }

    #[test]
    fn icon_paths_accept_absolute_paths_and_file_uris_only() {
        assert_eq!(icon_path("/a/b.png"), Some(PathBuf::from("/a/b.png")));
        assert_eq!(
            icon_path("file:///a/my%20icon.png"),
            Some(PathBuf::from("/a/my icon.png"))
        );
        assert_eq!(icon_path("mail-unread"), None);
        assert_eq!(icon_path("file://relative"), None);
        assert_eq!(icon_path("file:///bad%zz"), None);
    }

    #[test]
    fn only_the_newest_cards_show_and_only_they_are_timed() {
        let apps = ["a", "b", "c", "d", "e", "f"];
        let cards: Vec<Notification> = (1u32..=6).map(|id| mk(apps[id as usize - 1], id)).collect();
        let (mut m, mock) = view_with(Vec::new());
        let cmd = feed(&mut m, &mock, NotifUpdate::Snapshot(cards));
        assert_eq!(m.stack.visible().len(), 6);
        assert_eq!(m.shown().len(), MAX_SHOWN);
        let mut timed: Vec<u32> = armed(&cmd).iter().map(|t| t.0).collect();
        timed.sort_unstable();
        let mut shown: Vec<u32> = m.shown().iter().map(|n| n.id).collect();
        shown.sort_unstable();
        assert_eq!(timed, shown, "a card off screen must not time out unseen");
        // When a shown card leaves, the next one moves up and starts its clock.
        let gone = m.shown()[0].id;
        let cmd = feed(&mut m, &mock, NotifUpdate::Removed(gone));
        assert_eq!(armed(&cmd).len(), 1);
    }

    #[test]
    fn a_card_pushed_off_screen_loses_its_timer_and_hover() {
        let apps = ["a", "b", "c", "d", "e"];
        let cards: Vec<Notification> = (1u32..=5).map(|id| mk(apps[id as usize - 1], id)).collect();
        let (mut m, mock) = view_with(cards.clone());
        // Four on screen, the oldest hovered.
        let oldest = cards[0].id;
        let (_, first, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(oldest)))[0];
        for card in &cards[1..MAX_SHOWN] {
            feed(&mut m, &mock, NotifUpdate::Added(card.id));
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
        feed(&mut m, &mock, NotifUpdate::Added(cards[MAX_SHOWN].id));
        assert!(!m.shown().iter().any(|n| n.id == oldest));
        let pushed = m.stack.card(oldest).expect("still up");
        assert!(!pushed.hovered && pushed.timer.is_none());
        // A shown card leaves; the pushed card returns and gets a fresh clock.
        let leaving = m.shown()[0].id;
        let cmd = feed(&mut m, &mock, NotifUpdate::Removed(leaving));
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
        let (id, generation, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(1)))[0];
        for card in &cards[1..] {
            feed(&mut m, &mock, NotifUpdate::Added(card.id));
        }
        assert!(!m.shown().iter().any(|n| n.id == 1), "pushed off screen");
        update(&mut m, NotifMsg::Expired { id, generation });
        assert!(
            m.stack.visible().iter().any(|n| n.id == 1),
            "its old timer is stale: it waits its turn"
        );
    }

    #[test]
    fn a_clamped_body_never_ends_inside_markup() {
        // A tag shows nothing, so it is never what the cut falls in.
        let pad = "x".repeat(MAX_BODY_CHARS - 2);
        assert_eq!(
            clamp_body(&format!("{pad}<i>long</i>")),
            format!("{pad}<i>lo")
        );
        // An entity is one character: whole, or not there.
        let pad = "x".repeat(MAX_BODY_CHARS - 2);
        assert_eq!(clamp_body(&format!("{pad}a&amp;b")), format!("{pad}a&amp;"));
        assert_eq!(clamp_body(&format!("{pad}ab&amp;c")), format!("{pad}ab"));
        let short = "<b>kept</b> &amp; whole";
        assert_eq!(clamp_body(short), short);
    }

    /// What does not show is bounded too: tags without end, tags of any
    /// length, and what only looks like an entity.
    #[test]
    fn hidden_markup_cannot_grow_a_body() {
        let tags = format!("{}text", "<b>".repeat(100_000));
        assert_eq!(
            cut_body(&tags, 400),
            format!("{}text", "<b>".repeat(MAX_TAGS))
        );
        let long = format!("<b {}>text</b>", "x".repeat(100_000));
        assert_eq!(cut_body(&long, 400), "text</b>");
        let fake = "&bogus1;".repeat(1000);
        assert_eq!(cut_body(&fake, 400).len(), 400);
        assert_eq!(cut_body(&"<".repeat(100_000), 400).len(), 400);
    }

    #[test]
    fn a_snapshot_redecodes_icons() {
        let mut card = mk("chat", 7);
        card.icon = pixels(2, 2, 8, true, vec![0x40; 16]);
        let (mut m, mock) = view_with(Vec::new());
        feed(&mut m, &mock, NotifUpdate::Snapshot(vec![card.clone()]));
        card.icon = pixels(4, 4, 16, true, vec![0x40; 64]);
        feed(&mut m, &mock, NotifUpdate::Snapshot(vec![card]));
        let icon = image_of(&m, 7).expect("decoded");
        assert_eq!(icon.width(), 4);
    }

    #[test]
    fn untrusted_text_is_bounded_and_stripped() {
        let long = "x".repeat(10_000);
        assert_eq!(clamp_line(&long).chars().count(), MAX_LINE_CHARS);
        assert_eq!(clamp_line("a\nb\u{7}c"), "a b c");
        assert_eq!(clamp_body(&long).chars().count(), MAX_BODY_CHARS);
        assert_eq!(clamp_body("  one\ntwo\u{7}  "), "one\ntwo");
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
        assert!(is_card_id("notif_7") && is_card_id("notif_4294967295"));
        for part in [
            "notif_body_7",
            "notif_close_7",
            "notif_",
            "notifications",
            "notif_7x",
        ] {
            assert!(!is_card_id(part), "{part}");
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

    /// Mutation check: drop the `pixel_size`, and it draws at the theme's 16.
    #[test]
    fn a_themed_icon_is_drawn_at_the_cards_icon_size() {
        let mut themed = mk("mail", 8);
        themed.icon = IconSource::Named("mail-unread".into());
        let (mut m, mock) = view_with(vec![themed]);
        feed(&mut m, &mock, NotifUpdate::Added(8));
        let view = view(&m);
        let icon = by_id(&view, "notif_icon_8").expect("the icon");
        assert_eq!(
            icon.props.int(icedtea_ui::view::PropName::IconSize, 0),
            i64::from(ICON_SIZE)
        );
    }

    #[test]
    fn a_retired_popup_stays_retired_through_a_reseed() {
        let (mut m, mock) = view_with(vec![mk("mail", 7), mk("chat", 8)]);
        let (_, generation, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(7)))[0];
        feed(&mut m, &mock, NotifUpdate::Added(8));
        update(&mut m, NotifMsg::Expired { id: 7, generation });
        // A worker reconnect or a reopened surface seeds the same set again.
        let active = mock.get_active().expect("active");
        let cmd = feed(&mut m, &mock, NotifUpdate::Snapshot(active));
        let shown: Vec<u32> = m.shown().iter().map(|n| n.id).collect();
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
        let (_, generation, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(7)))[0];
        update(&mut m, NotifMsg::Expired { id: 7, generation });
        // The daemon restarted and counts from 1 again: id 7 is someone else.
        let mut other = mk("chat", 7);
        other.created_at_ms += 1;
        let cmd = feed(&mut m, &mock, NotifUpdate::Snapshot(vec![other]));
        assert_eq!(m.shown().len(), 1);
        assert_eq!(armed(&cmd).len(), 1, "it starts its own clock");
    }

    #[test]
    fn a_replaced_card_pops_up_again() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (_, generation, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(7)))[0];
        update(&mut m, NotifMsg::Expired { id: 7, generation });
        assert!(m.shown().is_empty());
        let mut replaced = mk("mail", 7);
        replaced.summary = "3 new messages".into();
        mock.set_active(vec![replaced.clone()]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        assert_eq!(m.shown().len(), 1);
        update(
            &mut m,
            NotifMsg::Seed(Arc::new(vec![Ready {
                card: replaced,
                image: None,
            }])),
        );
        assert_eq!(m.shown().len(), 1, "the replacement was never retired");
    }

    #[test]
    fn plain_ampersands_and_angles_survive_the_clamp() {
        let tail = "y".repeat(MAX_BODY_CHARS);
        let clamped = clamp_body(&format!("Q&A: a < b {tail}"));
        assert_eq!(clamped.chars().count(), MAX_BODY_CHARS);
        assert!(clamped.starts_with("Q&A: a < b "));
        assert!(clamp_body(&format!("Q&amp;A {tail}")).starts_with("Q&amp;A "));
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
        feed(&mut m, &mock, NotifUpdate::Added(7));
        let v = view(&m);
        for index in 0..MAX_ACTIONS {
            assert!(by_id(&v, &format!("notif_action_7_{index}")).is_some());
        }
        assert!(by_id(&v, &format!("notif_action_7_{MAX_ACTIONS}")).is_none());
    }

    #[test]
    fn localhost_file_uris_name_local_files() {
        assert_eq!(
            icon_path("file://localhost/a/b.png"),
            Some(PathBuf::from("/a/b.png"))
        );
        assert_eq!(icon_path("file://elsewhere/a/b.png"), None);
    }

    #[test]
    fn a_stalled_icon_read_gives_up_at_its_deadline() {
        fn stall(_: &std::path::Path) -> Option<DecodedPicture> {
            std::thread::sleep(ICON_DEADLINE * 4);
            DecodedPicture::from_rgba(1, 1, &[0, 0, 0, 255])
        }
        let decoder = IconDecoder {
            reads: Arc::default(),
            read: stall,
        };
        let started = Instant::now();
        assert!(
            decoder
                .decode(
                    &IconSource::Named("/x.png".into()),
                    Instant::now() + ICON_DEADLINE
                )
                .is_none()
        );
        assert!(
            started.elapsed() < ICON_DEADLINE * 3,
            "it must not wait the read out"
        );
        // Too many reads stuck: the next file is not read at all; raw
        // pixels still decode.
        let stuck_since = |since: Instant, count: usize| {
            *decoder.reads.lock().expect("reads") = (0..count)
                .map(|i| Read {
                    path: format!("/stuck/{i}").into(),
                    since,
                })
                .collect();
        };
        stuck_since(Instant::now(), MAX_STUCK_DECODES);
        let started = Instant::now();
        assert!(
            decoder
                .decode(
                    &IconSource::Named("/y.png".into()),
                    Instant::now() + ICON_DEADLINE
                )
                .is_none()
        );
        assert!(started.elapsed() < ICON_DEADLINE);
        assert!(
            decoder
                .decode(&pixels(1, 1, 4, true, vec![0; 4]), Instant::now())
                .is_some()
        );
        // Reads that never return do not cost every app its icons for good:
        // after a while they no longer count, but the same file is not tried
        // again, and there is an end to how many are left behind.
        let long_ago = Instant::now()
            .checked_sub(STUCK_FOR)
            .expect("up for a minute");
        let admitted = |path: &str| decoder.admit(path.into()).is_some();
        stuck_since(long_ago, MAX_STUCK_DECODES);
        assert!(admitted("/y.png"));
        assert!(!admitted("/stuck/0"));
        assert!(admitted("/y.png"), "a read that ended is off the list");
        stuck_since(long_ago, MAX_READS);
        assert!(!admitted("/y.png"));
    }

    #[test]
    fn the_bridge_resolves_into_the_live_surface_only() {
        let mock = Arc::new(MockNotifier::with_active(vec![mk("mail", 7)]));
        let bridge = Bridge::new(Arc::new(mock.clone()));
        // No surface: dropped, never queued.
        bridge.deliver(NotifUpdate::Added(7));
        let (inbox, sender) = Inbox::<NotifMsg>::new().expect("inbox");
        let first = bridge.attach(sender).expect("attached");
        bridge.deliver(NotifUpdate::Added(7));
        assert!(matches!(inbox.try_recv(), Some(NotifMsg::Arrived(r)) if r.card.id == 7));
        bridge.deliver(NotifUpdate::ActionInvoked {
            id: 7,
            key: "x".into(),
        });
        bridge.deliver(NotifUpdate::Removed(7));
        assert!(matches!(inbox.try_recv(), Some(NotifMsg::Closed(7))));
        bridge.seed(first);
        let seeded: Vec<NotifMsg> = std::iter::from_fn(|| inbox.try_recv()).collect();
        assert!(
            seeded
                .iter()
                .any(|msg| matches!(msg, NotifMsg::Seed(s) if s.len() == 1))
        );
        // A newer surface: the old one's seed and detach no longer reach it.
        let (newer, sender) = Inbox::<NotifMsg>::new().expect("inbox");
        let second = bridge.attach(sender).expect("attached");
        bridge.seed(first);
        bridge.detach(first);
        assert!(newer.try_recv().is_none());
        bridge.deliver(NotifUpdate::Removed(7));
        assert!(matches!(newer.try_recv(), Some(NotifMsg::Closed(7))));
        bridge.detach(second);
        bridge.deliver(NotifUpdate::Removed(7));
        assert!(newer.try_recv().is_none());
    }

    #[test]
    fn a_reseed_rereads_do_not_disturb() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        update(&mut m, NotifMsg::Dnd(true));
        // The daemon restarted with DND off; the worker reconnects.
        let active = mock.get_active().expect("active");
        feed(&mut m, &mock, NotifUpdate::Snapshot(active));
        assert_eq!(m.shown().len(), 1, "a stale DND flag must not hide it");
        feed(&mut m, &mock, NotifUpdate::Added(7));
        assert_eq!(m.shown().len(), 1);
    }

    #[test]
    fn a_reopened_surface_remembers_retired_popups() {
        let mock = Arc::new(MockNotifier::with_active(vec![mk("mail", 7)]));
        let kept = Kept::default();
        let mut first = NotifView::new(Rc::new(mock.clone())).with_kept(kept.clone());
        let (_, generation, _) = armed(&feed(&mut first, &mock, NotifUpdate::Added(7)))[0];
        update(&mut first, NotifMsg::Expired { id: 7, generation });
        drop(first);
        // The compositor closed the surface; its successor seeds afresh.
        let mut second = NotifView::new(Rc::new(mock.clone())).with_kept(kept);
        let active = mock.get_active().expect("active");
        feed(&mut second, &mock, NotifUpdate::Snapshot(active));
        assert!(second.shown().is_empty(), "its popup was already seen");
        assert_eq!(second.stack.history().len(), 1);
    }

    #[test]
    fn a_panicking_icon_read_is_not_counted_as_stuck() {
        fn boom(_: &std::path::Path) -> Option<DecodedPicture> {
            panic!("a decoder bug");
        }
        let decoder = IconDecoder {
            reads: Arc::default(),
            read: boom,
        };
        for _ in 0..MAX_STUCK_DECODES * 2 {
            let _ = decoder.decode(
                &IconSource::Named("/bad.png".into()),
                Instant::now() + ICON_DEADLINE,
            );
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !decoder.reads.lock().expect("reads").is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(decoder.reads.lock().expect("reads").len(), 0);
    }

    #[test]
    fn a_seed_of_slow_icons_is_bounded_by_its_budget() {
        fn slow(_: &std::path::Path) -> Option<DecodedPicture> {
            std::thread::sleep(ICON_DEADLINE + Duration::from_millis(100));
            None
        }
        let cards: Vec<Notification> = (1u32..=20)
            .map(|id| {
                let mut card = mk(&format!("app{id}"), id);
                card.icon = IconSource::Named(format!("/slow/{id}.png"));
                card
            })
            .collect();
        let mut resolver = Resolver {
            cmds: Arc::new(MockNotifier::default()),
            icons: IconDecoder {
                reads: Arc::default(),
                read: slow,
            },
        };
        let started = Instant::now();
        let msgs = resolver.seed(cards);
        assert!(
            started.elapsed() < SEED_ICON_BUDGET + ICON_DEADLINE,
            "20 slow icons took {:?}",
            started.elapsed()
        );
        assert!(matches!(msgs.last(), Some(NotifMsg::Seed(r)) if r.len() == 20));
    }
    #[test]
    fn a_seen_card_announced_again_after_dnd_stays_retired() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (_, generation, _) = armed(&feed(&mut m, &mock, NotifUpdate::Added(7)))[0];
        update(&mut m, NotifMsg::Expired { id: 7, generation });
        feed(&mut m, &mock, NotifUpdate::DndChanged(true));
        feed(&mut m, &mock, NotifUpdate::Suppressed(7));
        feed(&mut m, &mock, NotifUpdate::DndChanged(false));
        // DND lifts: the daemon re-announces the card as it was.
        let again = mk("mail", 7);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        assert!(m.shown().is_empty(), "its popup was already seen");
        // And a later reseed keeps it retired.
        feed(&mut m, &mock, NotifUpdate::Snapshot(vec![again.clone()]));
        assert!(m.shown().is_empty());
        // A real replacement (new content) does pop up.
        let mut replaced = again;
        replaced.body = "new text".into();
        mock.set_active(vec![replaced]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        assert_eq!(m.shown().len(), 1);
    }

    /// The ids on screen, newest first.
    fn shown_ids(m: &NotifView) -> Vec<u32> {
        m.shown().iter().map(|n| n.id).collect()
    }

    /// Show `id` from `mock`'s active set and let its popup time out.
    fn expire(m: &mut NotifView, mock: &Arc<MockNotifier>, id: u32) {
        feed(m, mock, NotifUpdate::Added(id));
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
            feed(&mut m, &mock, NotifUpdate::Added(id));
        }
        assert_eq!(shown_ids(&m), vec![6, 5, 4]);
        // DND goes on and off: the daemon re-announces 3 unchanged. It stays
        // put away, and the per-app cap must not take 4's popup on its way
        // through.
        feed(&mut m, &mock, NotifUpdate::Suppressed(3));
        feed(&mut m, &mock, NotifUpdate::Added(3));
        assert_eq!(shown_ids(&m), vec![6, 5, 4]);
        assert!(
            m.stack.history().iter().any(|n| n.id == 3),
            "still in the center"
        );

        // A reseed the same: a card put away takes no slot. (7's own popup
        // pushed 4 off, which stays off.)
        let mut newest = mk("mail", 7);
        newest.created_at_ms = 10;
        expire(&mut m, &mock_with(&mock, newest.clone()), 7);
        assert_eq!(shown_ids(&m), vec![6, 5]);
        let mut seed = cards[1..].to_vec();
        seed.push(newest);
        feed(&mut m, &mock, NotifUpdate::Snapshot(seed));
        assert_eq!(shown_ids(&m), vec![6, 5]);
    }

    /// `mock` with `card` added to its active set.
    fn mock_with(mock: &Arc<MockNotifier>, card: Notification) -> Arc<MockNotifier> {
        let mut active = mock.get_active().unwrap_or_default();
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
        feed(&mut m, &mock, NotifUpdate::Added(8));
        update(&mut m, NotifMsg::Activate(8));
        assert!(
            mock.dismissed().is_empty(),
            "a resident card is not dismissed"
        );
        assert!(mock.invoked().is_empty());
        assert!(m.shown().is_empty(), "its popup is put away");
        assert!(m.stack.history().iter().any(|n| n.id == 8));
        // And it stays put away through a reseed.
        feed(&mut m, &mock, NotifUpdate::Snapshot(vec![card]));
        assert!(m.shown().is_empty());
    }

    #[test]
    fn a_reseed_during_dnd_keeps_a_seen_popup_retired() {
        let (mut m, mock) = view_with(vec![mk("mail", 9)]);
        expire(&mut m, &mock, 9);
        mock.set_dnd(true);
        feed(&mut m, &mock, NotifUpdate::DndChanged(true));
        feed(&mut m, &mock, NotifUpdate::Suppressed(9));
        // A reconnect while DND is on: the active set leaves 9 out.
        feed(&mut m, &mock, NotifUpdate::Snapshot(Vec::new()));
        mock.set_dnd(false);
        feed(&mut m, &mock, NotifUpdate::DndChanged(false));
        feed(&mut m, &mock, NotifUpdate::Added(9));
        assert!(m.shown().is_empty(), "already seen before DND");
    }

    /// Mutation check: drop the `created_at_ms` test from `Card::succeed`.
    #[test]
    fn a_card_sent_again_during_dnd_pops_up_when_it_lifts() {
        let (mut m, mock) = view_with(vec![mk("timer", 9)]);
        expire(&mut m, &mock, 9);
        feed(&mut m, &mock, NotifUpdate::DndChanged(true));
        feed(&mut m, &mock, NotifUpdate::Suppressed(9));
        // The app sends the very same again; the daemon says nothing of it
        // until DND lifts, and then announces it, sent at a later time.
        let mut again = mk("timer", 9);
        again.created_at_ms += 5_000;
        mock.set_active(vec![again]);
        feed(&mut m, &mock, NotifUpdate::DndChanged(false));
        feed(&mut m, &mock, NotifUpdate::Added(9));
        assert_eq!(shown_ids(&m), vec![9]);
    }

    /// An update can reach the stack after a seed that holds it already.
    #[test]
    fn a_card_announced_after_the_seed_that_holds_it_is_not_news() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let seeded = feed(&mut m, &mock, NotifUpdate::Snapshot(vec![mk("mail", 7)]));
        assert_eq!(armed(&seeded).len(), 1);
        let cmd = feed(&mut m, &mock, NotifUpdate::Added(7));
        assert!(armed(&cmd).is_empty(), "its clock is running");
        let (id, generation, _) = armed(&seeded)[0];
        update(&mut m, NotifMsg::Expired { id, generation });
        feed(&mut m, &mock, NotifUpdate::Added(7));
        assert!(m.shown().is_empty(), "seen, and nothing new since");
    }

    /// Mutation check: drop either sort, in `reseed` or in `Resolver::seed`.
    #[test]
    fn a_card_updated_in_place_is_as_new_as_its_update() {
        let at = |id: u32, ms: u64| {
            let mut card = mk("chat", id);
            card.created_at_ms = ms;
            card
        };
        // 1 was updated last, at its old place in the daemon's list.
        let active = vec![at(1, 50), at(2, 20), at(3, 30), at(4, 40)];
        let (mut m, mock) = view_with(Vec::new());
        feed(&mut m, &mock, NotifUpdate::Snapshot(active.clone()));
        assert_eq!(shown_ids(&m), vec![1, 4, 3]);
        // One announced on its own takes its place by time as well.
        let mut late = at(5, 45);
        late.app_name = "mail".into();
        mock.set_active(vec![late]);
        feed(&mut m, &mock, NotifUpdate::Added(5));
        assert_eq!(shown_ids(&m), vec![1, 5, 4, 3]);

        // Nor is it dropped with the oldest of a set too long to keep.
        let mut many: Vec<Notification> = (1..=HISTORY_MAX as u32 + 1)
            .map(|id| at(id, u64::from(id)))
            .collect();
        many[0].created_at_ms = 1_000_000;
        let (mut m, mock) = view_with(Vec::new());
        feed(&mut m, &mock, NotifUpdate::Snapshot(many));
        assert_eq!(shown_ids(&m)[0], 1);
        assert_eq!(m.stack.history().len(), HISTORY_MAX);
        assert!(m.stack.card(2).is_none(), "the oldest went instead");
    }

    #[test]
    fn a_sub_pixel_move_that_changes_the_sent_region_is_resent() {
        let at = |x: f32| region_pixels(&[Rect::new(x, 0.0, 100.0, 10.0)]);
        assert_ne!(at(9.6), at(10.4), "9..110 then 10..111");
        assert_eq!(at(10.2), at(10.4), "the same whole pixels");
    }

    #[test]
    fn an_svg_icon_file_is_rendered() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("icedtea-notif-svg-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let svg = dir.join("app.SVG");
        std::fs::write(
            &svg,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><circle cx="4" cy="4" r="4" fill="#c03030"/></svg>"##,
        )
        .expect("write");
        let icon = IconSource::Named(svg.to_string_lossy().into_owned());
        let image = IconDecoder::default().decode(&icon, Instant::now() + Duration::from_secs(5));
        assert_eq!(
            image.map(|p| (p.width(), p.height())),
            Some((ICON_SIZE * 2, ICON_SIZE * 2))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_image_data_becomes_a_thumbnail() {
        let image = decode_pixels(&pixels(
            1500,
            10,
            1500 * 3,
            false,
            vec![0x50; 1500 * 3 * 10],
        ))
        .expect("kept, scaled down");
        assert_eq!((image.width(), image.height()), (1024, 7));
    }

    /// A notifier whose `GetActive` fails a set number of times and whose
    /// `GetNotification` can be held until a test lets it go, around a
    /// [`MockNotifier`] for everything else.
    #[derive(Default)]
    struct Scripted {
        inner: MockNotifier,
        failing_reads: std::sync::atomic::AtomicUsize,
        /// As `failing_reads`, for `GetNotification`.
        failing_cards: std::sync::atomic::AtomicUsize,
        hold: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        holding: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }

    impl NotifierCommands for Scripted {
        fn get_active(&self) -> Option<Vec<Notification>> {
            use std::sync::atomic::Ordering::SeqCst;
            let failed = self
                .failing_reads
                .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
                .is_ok();
            if failed {
                return None;
            }
            self.inner.get_active()
        }
        fn get_history(&self) -> Option<Vec<Notification>> {
            self.inner.get_history()
        }
        fn invoke_action(&self, id: u32, key: &str) {
            self.inner.invoke_action(id, key);
        }
        fn close_notification(&self, id: u32) {
            self.inner.close_notification(id);
        }
        fn dismiss(&self, id: u32) {
            self.inner.dismiss(id);
        }
        fn hold_expiry(&self, id: u32, hold: bool) {
            self.inner.hold_expiry(id, hold);
        }
        fn get_suppressed(&self) -> Option<Vec<(u32, u64)>> {
            self.inner.get_suppressed()
        }
        fn get_notification(&self, id: u32) -> Result<Option<Notification>, Unreachable> {
            use std::sync::atomic::Ordering::SeqCst;
            if self
                .failing_cards
                .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(Unreachable);
            }
            if let Some(holding) = self.holding.lock().ok().and_then(|mut h| h.take()) {
                let _ = holding.send(());
                if let Some(hold) = self.hold.lock().ok().and_then(|mut h| h.take()) {
                    let _ = hold.recv();
                }
            }
            self.inner.get_notification(id)
        }
        fn get_dnd(&self) -> Option<bool> {
            self.inner.get_dnd()
        }
        fn set_dnd(&self, on: bool) {
            self.inner.set_dnd(on);
        }
    }

    #[test]
    fn a_snapshot_is_reread_through_the_command_connection() {
        // The worker's snapshot, read on its own connection, still lists 8,
        // which the user dismissed a moment ago; the re-read does not.
        let mock = Arc::new(MockNotifier::with_active(vec![mk("mail", 7)]));
        let mut resolver = Resolver {
            cmds: mock.clone(),
            icons: IconDecoder::default(),
        };
        let msgs = resolver
            .resolve(NotifUpdate::Snapshot(vec![mk("mail", 7), mk("mail", 8)]))
            .expect("read");
        let seeded: Vec<u32> = msgs
            .iter()
            .find_map(|msg| match msg {
                NotifMsg::Seed(ready) => Some(ready.iter().map(|r| r.card.id).collect()),
                _ => None,
            })
            .expect("a seed");
        assert_eq!(seeded, vec![7]);
        // A failed re-read falls back to the worker's copy.
        let failing = Arc::new(Scripted::default());
        failing
            .failing_reads
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let mut resolver = Resolver {
            cmds: failing,
            icons: IconDecoder::default(),
        };
        let msgs = resolver
            .resolve(NotifUpdate::Snapshot(vec![mk("mail", 8)]))
            .expect("the worker's copy");
        assert!(
            msgs.iter()
                .any(|msg| matches!(msg, NotifMsg::Seed(r) if r.len() == 1 && r[0].card.id == 8))
        );
    }

    fn seeds(inbox: &Inbox<NotifMsg>) -> usize {
        std::iter::from_fn(|| inbox.try_recv())
            .filter(|msg| matches!(msg, NotifMsg::Seed(_)))
            .count()
    }

    #[test]
    fn a_failed_seed_is_retried_and_then_left_to_the_next_update() {
        let scripted = Arc::new(Scripted {
            inner: MockNotifier::with_active(vec![mk("mail", 7)]),
            ..Scripted::default()
        });
        let bridge = Bridge::new(scripted.clone());
        let (inbox, sender) = Inbox::<NotifMsg>::new().expect("inbox");
        let generation = bridge.attach(sender).expect("attached");
        // Two failed reads, then one that works: the retries land it.
        scripted
            .failing_reads
            .store(2, std::sync::atomic::Ordering::SeqCst);
        bridge.seed(generation);
        assert_eq!(seeds(&inbox), 1, "a retry seeds the surface");

        let (inbox, sender) = Inbox::<NotifMsg>::new().expect("inbox");
        let generation = bridge.attach(sender).expect("attached");
        scripted
            .failing_reads
            .store(SEED_ATTEMPTS as usize, std::sync::atomic::Ordering::SeqCst);
        bridge.seed(generation);
        assert_eq!(seeds(&inbox), 0, "every attempt failed");
        // The daemon answers again; the next update seeds the surface.
        bridge.deliver(NotifUpdate::Removed(3));
        assert_eq!(
            seeds(&inbox),
            1,
            "the next update seeds a surface left unseeded"
        );
        bridge.deliver(NotifUpdate::Removed(3));
        assert!(
            matches!(inbox.try_recv(), Some(NotifMsg::Closed(3))),
            "once seeded, updates are delivered as usual"
        );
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
        let bridge = Bridge::new(scripted);
        let (_first, sender) = Inbox::<NotifMsg>::new().expect("inbox");
        bridge.attach(sender).expect("attached");
        let forward = bridge.clone();
        let stalled = std::thread::spawn(move || forward.deliver(NotifUpdate::Added(7)));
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
    fn the_bridge_reads_through_the_connection_surfaces_command_on() {
        let mock = Arc::new(MockNotifier::with_active(vec![mk("mail", 7)]));
        let bridge = Bridge::new(mock.clone());
        bridge.commands().dismiss(7);
        assert_eq!(mock.dismissed(), vec![7], "one connection for both");
    }

    #[test]
    fn control_characters_keep_words_apart() {
        assert_eq!(
            clamp_line("Build failed\nproject-x"),
            "Build failed project-x"
        );
        assert_eq!(clamp_line("a\tb"), "a b");
        assert_eq!(clamp_body("Name:\tValue"), "Name: Value");
        assert_eq!(clamp_body("one\r\ntwo\rthree"), "one\ntwo three");
    }

    #[test]
    fn a_reseed_keeps_the_hover_of_a_replaced_card() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        update(
            &mut m,
            NotifMsg::Hover {
                id: 7,
                hovered: true,
            },
        );
        // Replaced in the meantime: a new timestamp, the pointer still on it.
        let mut replaced = mk("mail", 7);
        replaced.created_at_ms += 1;
        let cmd = feed(&mut m, &mock, NotifUpdate::Snapshot(vec![replaced]));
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
            assert_eq!(clamp_body(&body), format!("{pad}{tail}").trim(), "{tail:?}");
        }
    }

    #[test]
    fn the_same_notification_sent_again_pops_up_again() {
        let (mut m, mock) = view_with(vec![mk("timer", 7)]);
        expire(&mut m, &mock, 7);
        assert!(m.shown().is_empty());
        // The app notifies again with the same text; DND was never on.
        let mut again = mk("timer", 7);
        again.created_at_ms += 60_000;
        mock.set_active(vec![again]);
        let cmd = feed(&mut m, &mock, NotifUpdate::Added(7));
        assert_eq!(shown_ids(&m), vec![7]);
        assert_eq!(armed(&cmd).len(), 1);
        feed(&mut m, &mock, NotifUpdate::DndChanged(true));
        feed(&mut m, &mock, NotifUpdate::Suppressed(7));
        feed(&mut m, &mock, NotifUpdate::DndChanged(false));
        feed(&mut m, &mock, NotifUpdate::Added(7));
        assert_eq!(shown_ids(&m), vec![7], "it was still up when DND hid it");
    }

    /// Mutation check: drop the digest from `slim` (or the call to it) and
    /// the pixels are still there.
    #[test]
    fn raw_pixels_are_not_kept_once_decoded() {
        let with = |byte: u8| {
            let mut card = mk("chat", 7);
            card.icon = pixels(64, 64, 256, true, vec![byte; 64 * 256]);
            card
        };
        let (mut m, mock) = view_with(vec![with(0x40)]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        let kept = |m: &NotifView| match &m.stack.history()[0].icon {
            IconSource::Pixels { data, .. } => data.len(),
            _ => 0,
        };
        assert!(image_of(&m, 7).is_some());
        assert!(kept(&m) <= 16, "{} bytes kept", kept(&m));
        // Put away, neither the pixels nor the decoded image stay.
        expire(&mut m, &mock, 7);
        assert!(kept(&m) <= 16 && image_of(&m, 7).is_none());
        // A reseed still tells the same image from another.
        feed(&mut m, &mock, NotifUpdate::Snapshot(vec![with(0x40)]));
        assert!(m.shown().is_empty(), "the same card, already seen");
        feed(&mut m, &mock, NotifUpdate::Snapshot(vec![with(0x41)]));
        assert_eq!(shown_ids(&m), vec![7], "a new image is new content");
        assert!(kept(&m) <= 16);
    }

    #[test]
    fn a_kept_card_is_bounded() {
        let mut card = mk("chat", 7);
        let long = "é".repeat(100_000);
        card.app_name = long.clone();
        card.summary = long.clone();
        card.body = long.clone();
        card.category = Some(long.clone());
        card.icon = IconSource::Named(long.clone());
        let action = |key: &str| icedtea_contract::NotificationAction {
            key: key.into(),
            label: long.clone(),
        };
        card.actions = (0..1000).map(|i| action(&format!("k{i}"))).collect();
        card.actions.push(action(&long));
        card.actions.push(action(DEFAULT_ACTION));
        let card = slim(card);
        assert_eq!(card.app_name.chars().count(), MAX_KEPT_LINE);
        assert_eq!(card.summary.chars().count(), MAX_KEPT_LINE);
        assert_eq!(card.body.chars().count(), MAX_KEPT_BODY);
        assert_eq!(
            card.category.map(|c| c.chars().count()),
            Some(MAX_KEPT_LINE)
        );
        assert_eq!(card.icon, IconSource::None);
        assert_eq!(card.actions.len(), MAX_KEPT_ACTIONS + 1);
        assert_eq!(card.actions[0].key, "k0");
        assert!(card.actions.iter().any(|a| a.key == DEFAULT_ACTION));
        assert!(
            card.actions
                .iter()
                .all(|a| a.label.chars().count() == MAX_KEPT_LINE)
        );
        // An ordinary card is untouched.
        assert_eq!(slim(mk("mail", 1)), mk("mail", 1));
    }

    fn hover(id: u32, hovered: bool) -> NotifMsg {
        NotifMsg::Hover { id, hovered }
    }

    /// Mutation check: have `apply_expired` close at once and the card goes
    /// from under the pointer.
    #[test]
    fn a_card_expired_under_the_pointer_stays_until_the_pointer_leaves() {
        let (mut m, mock) = view_with(vec![mk("mail", 7), mk("chat", 8)]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        feed(&mut m, &mock, NotifUpdate::Added(8));
        update(&mut m, hover(7, true));
        // The daemon announces each expiry on both its interfaces.
        for id in [7, 7, 8, 8] {
            assert!(armed(&feed(&mut m, &mock, NotifUpdate::Expired(id))).is_empty());
        }
        assert_eq!(shown_ids(&m), vec![7], "8 was not hovered");
        assert!(m.stack.history().is_empty(), "7 is no longer live");
        // The center's own reseed does not take it either.
        mock.set_active(Vec::new());
        feed(&mut m, &mock, NotifUpdate::Snapshot(Vec::new()));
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
            feed(&mut m, &mock, NotifUpdate::Added(7));
            update(&mut m, hover(7, true));
            feed(&mut m, &mock, NotifUpdate::Expired(7));
            (m, mock)
        };
        let (mut m, _) = linger();
        update(&mut m, NotifMsg::Dismiss(7));
        assert!(m.shown().is_empty());
        let (mut m, mock) = linger();
        let newer: Vec<Notification> = (10..14).map(|id| mk(&format!("app{id}"), id)).collect();
        mock.set_active(newer);
        for id in 10..14 {
            feed(&mut m, &mock, NotifUpdate::Added(id));
        }
        assert!(m.stack.card(7).is_none(), "no leave will come for it");
    }

    /// Mutation check: have `resolve` map a failed read to "gone" and the
    /// card is lost.
    #[test]
    fn a_failed_card_read_reseeds_instead_of_losing_the_card() {
        use std::sync::atomic::Ordering::SeqCst;
        let scripted = Arc::new(Scripted {
            inner: MockNotifier::with_active(vec![mk("mail", 7)]),
            ..Scripted::default()
        });
        let bridge = Bridge::new(scripted.clone());
        let (inbox, sender) = Inbox::<NotifMsg>::new().expect("inbox");
        bridge.attach(sender).expect("attached");
        // The card's own read fails, the whole set's works: seeded at once.
        scripted.failing_cards.store(1, SeqCst);
        bridge.deliver(NotifUpdate::Added(7));
        assert_eq!(seeds(&inbox), 1);
        // Both fail: the next update, whatever it is, seeds.
        scripted.failing_cards.store(1, SeqCst);
        scripted.failing_reads.store(1, SeqCst);
        bridge.deliver(NotifUpdate::Added(7));
        assert!(inbox.try_recv().is_none());
        bridge.deliver(NotifUpdate::Removed(3));
        assert_eq!(seeds(&inbox), 1);
        // A card that is simply gone is not a failure.
        bridge.deliver(NotifUpdate::Added(99));
        assert!(inbox.try_recv().is_none());
    }

    /// Mutation check: drop `mark_unseeded` from `seed_aside` and nothing
    /// ever seeds the surface.
    #[test]
    fn a_failed_seed_thread_leaves_the_seed_to_the_next_update() {
        let mock = Arc::new(MockNotifier::with_active(vec![mk("mail", 7)]));
        let bridge = Bridge::new(mock);
        let (inbox, sender) = Inbox::<NotifMsg>::new().expect("inbox");
        let generation = bridge.attach(sender).expect("attached");
        bridge.seed_aside(generation, &|_, _| Err(std::io::Error::other("EAGAIN")));
        assert!(inbox.try_recv().is_none());
        bridge.deliver(NotifUpdate::Removed(3));
        assert_eq!(seeds(&inbox), 1);
    }

    /// Mutation check: count every character of `body` in `cut_body` and the
    /// text behind the address is lost.
    #[test]
    fn a_long_link_address_does_not_use_up_the_text() {
        // Past what a body shows, and past what the shell keeps of one.
        for len in [100, 600, 10_000] {
            let address = format!("https://example.com/{}", "a".repeat(len));
            for quote in ['"', '\''] {
                let mut card = mk("ci", 7);
                card.body = format!("<a href={quote}{address}{quote}>The build</a> failed");
                let body = clamp_body(&slim(card).body);
                let (shown, _) = icedtea_ui::text::parse_markup(&body);
                assert_eq!(shown, "The build failed", "{len}");
                assert!(body.starts_with("<a "), "still a link: {body}");
            }
        }
        // Plain text after a `<` is still text.
        let text = format!("x <b and {}", "y = z ".repeat(100));
        assert!(clamp_body(&text).starts_with("x <b and y = z"));
    }

    /// Mutation check: have `holds` want only hovered cards and 1 is never
    /// held.
    #[test]
    fn a_card_waiting_off_screen_is_held_until_it_shows() {
        let apps = ["a", "b", "c", "d", "e"];
        let cards: Vec<Notification> = (1u32..=5).map(|id| mk(apps[id as usize - 1], id)).collect();
        let (mut m, mock) = view_with(cards.clone());
        for id in 1..=4 {
            feed(&mut m, &mock, NotifUpdate::Added(id));
        }
        assert!(mock.holds().is_empty(), "all on screen, all timed");
        feed(&mut m, &mock, NotifUpdate::Added(5));
        assert_eq!(mock.holds(), vec![(1, true)]);
        // A reconnect: the daemon may be a new one that knows of no hold.
        feed(&mut m, &mock, NotifUpdate::Snapshot(cards));
        assert_eq!(mock.holds(), vec![(1, true), (1, true)]);
        update(&mut m, NotifMsg::Dismiss(5));
        assert_eq!(shown_ids(&m), vec![4, 3, 2, 1]);
        assert_eq!(mock.holds().last(), Some(&(1, false)), "its turn now");
    }

    #[test]
    fn a_hovered_card_is_held_until_the_pointer_leaves_or_it_goes() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        update(&mut m, hover(7, true));
        update(&mut m, hover(7, true));
        leave(&mut m, 7);
        assert_eq!(mock.holds(), vec![(7, true), (7, false)]);
        update(&mut m, hover(7, true));
        feed(&mut m, &mock, NotifUpdate::Suppressed(7));
        assert_eq!(mock.holds()[2..], [(7, true), (7, false)], "DND hid it");
    }

    /// Mutation check: have a leave clear `hovered` at once, or an enter
    /// leave `leaving` as it is.
    #[test]
    fn crossing_a_card_neither_releases_it_nor_starts_its_clock() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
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
                feed(&mut m, mock, NotifUpdate::Removed(7));
            }),
            ("dismissed", |mut m, _| {
                update(&mut m, NotifMsg::Dismiss(7));
            }),
            ("expired", |mut m, mock| {
                feed(&mut m, mock, NotifUpdate::Expired(7));
            }),
            ("hidden", |mut m, mock| {
                feed(&mut m, mock, NotifUpdate::Suppressed(7));
            }),
            ("the surface ended", |m, _| drop(m)),
            ("seeded anew", |mut m, mock| {
                feed(&mut m, mock, NotifUpdate::Snapshot(vec![mk("mail", 7)]));
                settle_then_forget(m);
            }),
            ("sent again", |mut m, mock| {
                let mut again = mk("mail", 7);
                again.created_at_ms += 1;
                mock.set_active(vec![again]);
                feed(&mut m, mock, NotifUpdate::Added(7));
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
            let mut m = NotifView::new(Rc::new(mock.clone())).with_kept(kept);
            feed(&mut m, &mock, NotifUpdate::Added(7));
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
        let mut m = NotifView::new(Rc::new(mock.clone())).with_kept(kept.clone());
        feed(&mut m, &mock, NotifUpdate::Snapshot(cards));
        update(&mut m, hover(5, true));
        assert_eq!(mock.holds(), vec![(1, true), (5, true)]);
        drop(m);
        assert_eq!(mock.holds()[2..], [(5, false)]);
        let mut m = NotifView::new(Rc::new(mock.clone())).with_kept(kept);
        feed(&mut m, &mock, NotifUpdate::Snapshot(vec![mk("app1", 1)]));
        assert_eq!(mock.holds()[3..], [(1, false)]);
        assert_eq!(shown_ids(&m), vec![1]);
    }

    /// Mutation check: drop the closed arm of `update` and the daemon is
    /// asked about an id it no longer has (or gave to another card).
    #[test]
    fn a_click_on_a_closed_card_only_puts_it_away() {
        for msg in [
            NotifMsg::Activate(7),
            NotifMsg::Dismiss(7),
            NotifMsg::Action {
                id: 7,
                key: "default".into(),
            },
        ] {
            let mut card = mk("mail", 7);
            card.resident = true;
            let (mut m, mock) = view_with(vec![card]);
            feed(&mut m, &mock, NotifUpdate::Added(7));
            update(&mut m, hover(7, true));
            feed(&mut m, &mock, NotifUpdate::Expired(7));
            assert!(m.stack.card(7).expect("lingers").is_closed());
            update(&mut m, msg);
            assert!(m.stack.card(7).is_none());
            assert!(mock.invoked().is_empty() && mock.dismissed().is_empty());
        }
    }

    /// Mutation check: drop the `created_at_ms` test from `reseed`.
    #[test]
    fn a_restarted_daemons_reused_id_pops_up() {
        let (mut m, mock) = view_with(vec![mk("mail", 1)]);
        expire(&mut m, &mock, 1);
        feed(&mut m, &mock, NotifUpdate::Snapshot(vec![mk("mail", 1)]));
        assert!(m.shown().is_empty(), "the same one: seen");
        let mut other = mk("mail", 1);
        other.created_at_ms += 60_000;
        feed(&mut m, &mock, NotifUpdate::Snapshot(vec![other]));
        assert_eq!(shown_ids(&m), vec![1], "same text, another notification");
    }

    /// Mutation check: have `bound` push hovered cards off, or `arm` ignore
    /// `past_cap`.
    #[test]
    fn a_hovered_card_goes_past_the_cap_only_after_the_pointer() {
        let cards: Vec<Notification> = (1..=4).map(|id| mk("chat", id)).collect();
        let (mut m, mock) = view_with(cards);
        feed(&mut m, &mock, NotifUpdate::Added(1));
        update(&mut m, hover(1, true));
        for id in 2..=4 {
            feed(&mut m, &mock, NotifUpdate::Added(id));
        }
        assert_eq!(shown_ids(&m), vec![4, 3, 2, 1], "being read");
        // From one part of the card to another, and then off it.
        update(&mut m, hover(1, false));
        assert_eq!(shown_ids(&m), vec![4, 3, 2, 1]);
        update(&mut m, hover(1, true));
        leave(&mut m, 1);
        assert_eq!(shown_ids(&m), vec![4, 3, 2]);
        assert!(m.stack.history().iter().any(|n| n.id == 1), "still live");
    }

    #[test]
    fn an_off_screen_card_past_the_cap_goes_at_once() {
        let mut cards: Vec<Notification> = (1..=4).map(|id| mk("chat", id)).collect();
        cards.push(mk("mail", 5));
        let (mut m, mock) = view_with(cards);
        feed(&mut m, &mock, NotifUpdate::Added(1));
        update(&mut m, hover(1, true));
        for id in 2..=5 {
            feed(&mut m, &mock, NotifUpdate::Added(id));
        }
        assert_eq!(shown_ids(&m), vec![5, 4, 3, 2]);
        assert!(!m.stack.card(1).expect("live").is_up());
    }

    /// Mutation check: drop `StillHidden` from `seed` and 8 stays listed.
    #[test]
    fn a_seed_under_dnd_drops_the_hidden_cards_closed_meanwhile() {
        let (mut m, mock) = view_with(vec![mk("mail", 7), mk("mail", 8)]);
        feed(&mut m, &mock, NotifUpdate::Added(7));
        feed(&mut m, &mock, NotifUpdate::Added(8));
        mock.set_dnd(true);
        feed(&mut m, &mock, NotifUpdate::DndChanged(true));
        for id in [7, 8] {
            feed(&mut m, &mock, NotifUpdate::Suppressed(id));
        }
        let listed = |m: &NotifView| m.stack.history().iter().map(|n| n.id).collect::<Vec<_>>();
        // An older daemon cannot say: both stay.
        feed(&mut m, &mock, NotifUpdate::Snapshot(Vec::new()));
        assert_eq!(listed(&m), vec![7, 8]);
        mock.set_suppressed(Some(vec![(7, mk("mail", 7).created_at_ms)]));
        feed(&mut m, &mock, NotifUpdate::Snapshot(Vec::new()));
        assert_eq!(listed(&m), vec![7]);
    }
}
