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

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use icedtea_contract::{IconSource, Notification, Urgency};
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::text::Ellipsize;
use icedtea_ui::view::builders::{LabelExt as _, box_, button, button_from, image_named, label};
use icedtea_ui::view::{App, Cmd, Inbox, InboxSender, View};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::widgets::picture::{DecodedPicture, MAX_DECODED_SIDE, picture_sized};
use icedtea_ui::window::{LayerSpec, Role, SurfaceSpec, Window};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::notif_client::{NotifModel, NotifUpdate, NotifierCommands, NotifierProxy};

/// The surface's committed size. The width is the stack's; the height fits
/// three full cards (the per-app cap) with room to spare, and costs nothing
/// where it is empty: that part is transparent and takes no input.
pub const SURFACE_SIZE: (u32, u32) = (380, 640);

/// The most cards on screen at once, newest first. Four full cards fit the
/// surface's height; the rest wait their turn (and their timers wait with
/// them, so none expires unseen).
pub const MAX_SHOWN: usize = 4;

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

#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum NotifMsg {
    /// A delta from the notification worker.
    Update(NotifUpdate),
    /// A card's popup timer ran out. `generation` tells a stale timer (one
    /// armed before the card was last hovered, replaced or moved off screen)
    /// from the live one.
    Expired { id: u32, generation: u64 },
    /// The pointer entered or left a card.
    Hover { id: u32, hovered: bool },
    /// The card's close button was clicked: the user dismissed it.
    Dismiss(u32),
    /// The card's body (or a link in it) was clicked: its `default` action
    /// when it has one (the notification spec's "the notification was
    /// clicked"), otherwise a dismissal.
    Activate(u32),
    /// One of the card's action buttons was clicked.
    Action { id: u32, key: String },
}

/// The stack's state: the pure [`NotifModel`] plus each visible card's timer.
pub struct NotifView {
    pub stack: NotifModel,
    cmds: Rc<dyn NotifierCommands>,
    /// The live timer's generation per visible card. A card without an entry
    /// has no timer running (it is hovered, or not yet armed).
    timers: HashMap<u32, u64>,
    next_generation: u64,
    hovered: HashSet<u32>,
    /// Each visible card's decoded icon, when it has an image rather than a
    /// themed name: decoded once when the card arrives, not on every view.
    /// `None` is an image that did not decode; the card shows its glyph.
    icons: HashMap<u32, Option<DecodedPicture>>,
}

impl NotifView {
    #[must_use]
    pub fn new(cmds: Rc<dyn NotifierCommands>) -> Self {
        Self {
            stack: NotifModel::default(),
            cmds,
            timers: HashMap::new(),
            next_generation: 0,
            hovered: HashSet::new(),
            icons: HashMap::new(),
        }
    }

    /// The cards on screen: the newest [`MAX_SHOWN`] of the visible stack.
    #[must_use]
    pub fn shown(&self) -> &[Notification] {
        let visible = self.stack.visible();
        &visible[..visible.len().min(MAX_SHOWN)]
    }

    /// Arm a fresh timer for `id`, superseding any earlier one.
    fn arm(&mut self, id: u32) -> Cmd<NotifMsg> {
        let Some(card) = self.stack.visible().iter().find(|n| n.id == id) else {
            return Cmd::None;
        };
        let Some(after) = timeout_for(card.urgency) else {
            return Cmd::None;
        };
        self.next_generation += 1;
        let generation = self.next_generation;
        self.timers.insert(id, generation);
        Cmd::After(after, Rc::new(move || NotifMsg::Expired { id, generation }))
    }

    /// Bring the timers and icons in line with the stack: arm every shown
    /// card that is neither timed nor hovered, decode each new card's image,
    /// forget cards that left.
    ///
    /// Timers and hover belong to cards on screen: a card pushed off it
    /// loses both (its node is gone, so no pointer-leave will ever arrive for
    /// it), and starts a fresh clock when it comes back.
    fn sync(&mut self) -> Cmd<NotifMsg> {
        let shown: HashSet<u32> = self.shown().iter().map(|n| n.id).collect();
        self.timers.retain(|id, _| shown.contains(id));
        self.hovered.retain(|id| shown.contains(id));
        let visible: HashSet<u32> = self.stack.visible().iter().map(|n| n.id).collect();
        self.icons.retain(|id, _| visible.contains(id));
        for card in self.stack.visible() {
            if !self.icons.contains_key(&card.id) && has_image(&card.icon) {
                self.icons.insert(card.id, decode_icon(&card.icon));
            }
        }
        let due: Vec<u32> = self
            .shown()
            .iter()
            .map(|n| n.id)
            .filter(|id| !self.timers.contains_key(id) && !self.hovered.contains(id))
            .collect();
        Cmd::Batch(due.into_iter().map(|id| self.arm(id)).collect())
    }

    /// Whether a card is resident: the daemon keeps it after an action, so
    /// the stack must not close it either.
    fn resident(&self, id: u32) -> bool {
        self.stack
            .visible()
            .iter()
            .any(|n| n.id == id && n.resident)
    }
}

pub fn update(m: &mut NotifView, msg: NotifMsg) -> Cmd<NotifMsg> {
    match msg {
        NotifMsg::Update(update) => {
            match &update {
                NotifUpdate::Snapshot(active) => {
                    // A resync may carry changed cards under known ids.
                    m.icons.clear();
                    m.stack.apply_snapshot(active.clone());
                }
                NotifUpdate::Added(id) => {
                    // The signal carries the id only; the card itself comes
                    // from the daemon. A card that is already gone again
                    // (closed between the signal and this read) is simply
                    // not shown.
                    if let Some(card) = m.cmds.get_notification(*id) {
                        // A replaced card restarts its clock and may carry
                        // a new image.
                        m.timers.remove(id);
                        m.icons.remove(id);
                        m.stack.apply_added(card);
                    }
                }
                NotifUpdate::Removed(id) => m.stack.apply_closed(*id),
                NotifUpdate::Suppressed(id) => m.stack.apply_suppressed(*id),
                NotifUpdate::DndChanged(on) => m.stack.set_dnd(*on),
                // The daemon closes a non-resident card after its action and
                // says so with `Removed`; there is nothing to do here.
                NotifUpdate::ActionInvoked { .. } => {}
            }
            m.sync()
        }
        NotifMsg::Expired { id, generation } => {
            if m.timers.get(&id) != Some(&generation) {
                return Cmd::None;
            }
            m.timers.remove(&id);
            // The popup's time is up, not the notification's: it leaves the
            // stack and stays live in the daemon (and the center).
            m.stack.retire_popup(id);
            m.sync()
        }
        NotifMsg::Hover { id, hovered } => {
            if hovered {
                m.hovered.insert(id);
                // Pausing is forgetting the timer: when it fires, its
                // generation no longer matches.
                m.timers.remove(&id);
                Cmd::None
            } else {
                m.hovered.remove(&id);
                m.sync()
            }
        }
        NotifMsg::Dismiss(id) => {
            m.cmds.dismiss(id);
            // The daemon confirms with `Removed`; dropping the card now keeps
            // a click from feeling ignored while that round trip runs.
            m.stack.apply_closed(id);
            m.sync()
        }
        NotifMsg::Activate(id) => {
            let has_default = m
                .stack
                .visible()
                .iter()
                .any(|n| n.id == id && n.actions.iter().any(|a| a.key == DEFAULT_ACTION));
            if has_default {
                update(
                    m,
                    NotifMsg::Action {
                        id,
                        key: DEFAULT_ACTION.to_string(),
                    },
                )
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
        m.shown()
            .iter()
            .map(|n| card(n, m.icons.get(&n.id).and_then(Option::as_ref)))
            .collect::<Vec<_>>(),
    )
    .id("notifications")
    .class("notifications")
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
/// (a click activates the card), and a row of its non-default actions.
fn card(n: &Notification, image: Option<&DecodedPicture>) -> View<NotifMsg> {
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
    let buttons: Vec<_> = n
        .actions
        .iter()
        .filter(|action| action.key != DEFAULT_ACTION)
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

/// The file an `app_icon`/`image-path` names: an absolute path or a
/// `file://` URI (percent-escapes decoded). `None` for a themed icon's name.
fn icon_path(name: &str) -> Option<PathBuf> {
    let path = match name.strip_prefix("file://") {
        Some(uri) => percent_decode(uri)?,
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

/// Decode a card's image, once.
fn decode_icon(icon: &IconSource) -> Option<DecodedPicture> {
    match icon {
        IconSource::Named(name) => DecodedPicture::from_file(&icon_path(name)?),
        IconSource::Pixels {
            width,
            height,
            rowstride,
            has_alpha,
            bits_per_sample,
            channels,
            data,
        } => {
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
        _ => None,
    }
}

/// The notification spec's `image-data` (`(iiibiiay)`) as tightly packed
/// RGBA: 8 bits per sample, 3 channels (RGB) or 4 (RGBA, when `has_alpha`),
/// rows `rowstride` bytes apart. Every field comes from another process, so
/// anything inconsistent, or larger than the toolkit will draw, is `None`.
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
    if width == 0 || height == 0 || width > MAX_DECODED_SIDE || height > MAX_DECODED_SIDE {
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

/// A one-line string from another process, bounded and without control
/// characters (newlines included: a summary is one line).
fn clamp_line(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(MAX_LINE_CHARS)
        .collect()
}

/// A body from another process, bounded, keeping its line breaks. The body
/// is markup, so a cut never lands inside a tag or an entity: a `<` or `&`
/// left unclosed by the cut is dropped with everything after it.
fn clamp_body(s: &str) -> String {
    let filtered = s.chars().filter(|c| *c == '\n' || !c.is_control());
    let mut out: String = filtered.clone().take(MAX_BODY_CHARS).collect();
    if filtered.count() > MAX_BODY_CHARS {
        let open_tag = out.rfind('<').filter(|&i| !out[i..].contains('>'));
        let open_entity = out.rfind('&').filter(|&i| !out[i..].contains(';'));
        if let Some(cut) = open_tag.into_iter().chain(open_entity).min() {
            out.truncate(cut);
        }
    }
    out.trim().to_string()
}

/// The surface's input region for a laid-out stack: the stack's own box, or
/// nothing when it has no cards. `None` while the stack has not been laid
/// out, which leaves the region as it was.
#[must_use]
pub fn input_region(stack: Option<Rect>) -> Option<Vec<Rect>> {
    let stack = stack?;
    if stack.width <= 0.0 || stack.height <= 0.0 {
        return Some(Vec::new());
    }
    Some(vec![stack])
}

/// The once-a-frame hook: keep the input region on the stack, so the
/// transparent rest of the surface passes clicks through. It only sends a
/// region when the stack's box changed.
pub fn frame_hook() -> impl FnMut(&Window) + 'static {
    // The whole pixels of the last region sent, so a settled stack sends none.
    let mut last: Option<Vec<[i64; 4]>> = None;
    move |w: &Window| {
        let Some(region) = input_region(w.allocation("notifications").map(|a| a.border_box)) else {
            return;
        };
        #[allow(
            clippy::cast_possible_truncation,
            reason = "surface coordinates are far inside i64"
        )]
        let pixels: Vec<[i64; 4]> = region
            .iter()
            .map(|r| [r.x, r.y, r.width, r.height].map(|v| v.round() as i64))
            .collect();
        if last.as_ref() == Some(&pixels) {
            return;
        }
        w.set_input_region(Some(&region));
        last = Some(pixels);
    }
}

/// The stack's `App`, as both the shell and the integration harness run it:
/// one factory, so the two cannot drift apart.
#[must_use]
pub fn build_app(model: NotifView, inbox: Inbox<NotifMsg>) -> App<NotifView, NotifMsg> {
    App::new(model, update, view)
        .with_inbox(inbox)
        .on_frame(frame_hook())
}

/// Where the notification worker's forward thread finds the live surface's
/// inbox. Empty while no surface is open; updates arriving then are dropped,
/// and the next surface re-reads the daemon's state when it opens.
pub type InboxSlot = Arc<Mutex<Option<InboxSender<NotifMsg>>>>;

/// Hand `update` to the live surface, if there is one.
pub fn deliver(slot: &InboxSlot, update: NotifUpdate) {
    let sender = slot.lock().ok().and_then(|guard| guard.clone());
    if let Some(sender) = sender {
        // A failed send means the surface is closing; its successor re-seeds.
        let _ = sender.send(NotifMsg::Update(update));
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
pub fn supervise(slot: &InboxSlot) {
    let mut pause = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        run_surface(slot);
        if started.elapsed() >= Duration::from_secs(30) {
            pause = Duration::from_secs(1);
        } else {
            pause = (pause * 2).min(Duration::from_secs(30));
        }
        std::thread::sleep(pause);
    }
}

/// One stack surface, from opening to its end.
fn run_surface(slot: &InboxSlot) {
    let cmds: Rc<dyn NotifierCommands> = match NotifierProxy::new() {
        Ok(proxy) => Rc::new(proxy),
        Err(err) => {
            tracing::warn!(%err, "no session bus; the notification stack stays closed");
            return;
        }
    };
    let (inbox, sender) = match Inbox::<NotifMsg>::new() {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!(%err, "the notification inbox failed");
            return;
        }
    };
    // Subscribe before the snapshot (the worker's own rule): the inbox takes
    // deltas from here on, queued behind the seed below, so a notification
    // posted while the surface opens is never dropped.
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(sender.clone());
    }
    // Seed from the daemon itself, not from the worker's first snapshot: a
    // surface that replaces a closed one has missed everything in between.
    // DND first, so the snapshot is filtered by it.
    if let Some(on) = cmds.get_dnd() {
        let _ = sender.send(NotifMsg::Update(NotifUpdate::DndChanged(on)));
    }
    if let Some(active) = cmds.get_active() {
        let _ = sender.send(NotifMsg::Update(NotifUpdate::Snapshot(active)));
    }
    let window = match icedtea_ui::window::Window::open(
        spec(),
        crate::style::notif_sheet(),
        icedtea_ui::text::FontDatabase::new(),
    ) {
        Ok(window) => window,
        Err(err) => {
            tracing::error!(%err, "the notification stack could not open its layer surface");
            if let Ok(mut guard) = slot.lock() {
                *guard = None;
            }
            return;
        }
    };
    let mut app = build_app(NotifView::new(cmds), inbox);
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
    if let Ok(mut guard) = slot.lock() {
        *guard = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notif_client::{MockNotifier, mk_test_notification};

    fn mk(app: &str, id: u32) -> Notification {
        mk_test_notification(app, id)
    }

    fn view_with(active: Vec<Notification>) -> (NotifView, Rc<MockNotifier>) {
        let mock = Rc::new(MockNotifier::with_active(active));
        (NotifView::new(mock.clone()), mock)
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

    fn added(id: u32) -> NotifMsg {
        NotifMsg::Update(NotifUpdate::Added(id))
    }

    #[test]
    fn timeouts_scale_with_urgency() {
        assert_eq!(timeout_for(Urgency::Low), Some(Duration::from_secs(5)));
        assert_eq!(timeout_for(Urgency::Normal), Some(Duration::from_secs(8)));
        assert_eq!(timeout_for(Urgency::Critical), None);
    }

    #[test]
    fn a_critical_card_is_never_timed() {
        let mut card = mk("power", 7);
        card.urgency = Urgency::Critical;
        let (mut m, _mock) = view_with(vec![card]);
        assert!(armed(&update(&mut m, added(7))).is_empty());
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
        let (mut m, _mock) = view_with(vec![mk("mail", 7)]);
        let cmd = update(&mut m, added(7));
        assert_eq!(m.stack.visible().len(), 1);
        let timers = armed(&cmd);
        assert_eq!(timers.len(), 1);
        assert_eq!((timers[0].0, timers[0].2), (7, Duration::from_secs(8)));
    }

    #[test]
    fn an_added_card_the_daemon_no_longer_has_is_not_shown() {
        let (mut m, _mock) = view_with(Vec::new());
        let cmd = update(&mut m, added(7));
        assert!(m.stack.visible().is_empty());
        assert!(armed(&cmd).is_empty());
    }

    #[test]
    fn an_expired_popup_leaves_the_stack_but_not_the_daemon() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (id, generation, _) = armed(&update(&mut m, added(7)))[0];
        update(&mut m, NotifMsg::Expired { id, generation });
        // Only the popup's time is up: nothing is closed or dismissed, and
        // the notification stays live for the center.
        assert!(mock.closed().is_empty() && mock.dismissed().is_empty());
        assert!(m.stack.visible().is_empty());
        assert_eq!(m.stack.history().len(), 1);
        // A replace pops it again.
        update(&mut m, added(7));
        assert_eq!(m.stack.visible().len(), 1);
    }

    #[test]
    fn hovering_pauses_the_timer_and_leaving_restarts_it() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        let (id, first, _) = armed(&update(&mut m, added(7)))[0];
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
        let rearmed = armed(&update(&mut m, NotifMsg::Hover { id, hovered: false }));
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
        let (mut m, _mock) = view_with(vec![mk("mail", 7), mk("chat", 8)]);
        update(&mut m, added(7));
        update(
            &mut m,
            NotifMsg::Hover {
                id: 7,
                hovered: true,
            },
        );
        let timers = armed(&update(&mut m, added(8)));
        assert_eq!(timers.iter().map(|t| t.0).collect::<Vec<_>>(), vec![8]);
    }

    #[test]
    fn dismissing_dismisses_and_drops_the_card_at_once() {
        let (mut m, mock) = view_with(vec![mk("mail", 7)]);
        update(&mut m, added(7));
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
        update(&mut m, added(7));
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
        update(&mut m, added(7));
        update(&mut m, NotifMsg::Activate(7));
        assert_eq!(mock.invoked(), vec![(7, "default".to_string())]);
        assert!(mock.dismissed().is_empty());

        let mut plain = mk("chat", 8);
        plain.actions.clear();
        let (mut m, mock) = view_with(vec![plain]);
        update(&mut m, added(8));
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
        update(&mut m, added(7));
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
        let (mut m, _mock) = view_with(vec![mk("mail", 7)]);
        let (_, first, _) = armed(&update(&mut m, added(7)))[0];
        let again = armed(&update(&mut m, added(7)));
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
        let (mut m, _mock) = view_with(Vec::new());
        let cmd = update(
            &mut m,
            NotifMsg::Update(NotifUpdate::Snapshot(vec![mk("a", 1), mk("b", 2)])),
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
        let side = MAX_DECODED_SIDE + 1;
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
        let (mut m, _mock) = view_with(vec![card]);
        update(&mut m, added(7));
        let icon = m.icons.get(&7).and_then(Option::as_ref).expect("decoded");
        assert_eq!((icon.width(), icon.height()), (2, 2));
        update(&mut m, NotifMsg::Dismiss(7));
        assert!(m.icons.is_empty());
    }

    #[test]
    fn an_undecodable_image_falls_back_to_the_glyph() {
        let mut card = mk("chat", 7);
        card.icon = pixels(2, 2, 8, true, vec![0; 3]);
        let (mut m, _mock) = view_with(vec![card]);
        update(&mut m, added(7));
        assert!(matches!(m.icons.get(&7), Some(None)));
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
        let (mut m, _mock) = view_with(Vec::new());
        let cmd = update(&mut m, NotifMsg::Update(NotifUpdate::Snapshot(cards)));
        assert_eq!(m.stack.visible().len(), 6);
        assert_eq!(m.shown().len(), MAX_SHOWN);
        let mut timed: Vec<u32> = armed(&cmd).iter().map(|t| t.0).collect();
        timed.sort_unstable();
        let mut shown: Vec<u32> = m.shown().iter().map(|n| n.id).collect();
        shown.sort_unstable();
        assert_eq!(timed, shown, "a card off screen must not time out unseen");
        // When a shown card leaves, the next one moves up and starts its clock.
        let gone = m.shown()[0].id;
        let cmd = update(&mut m, NotifMsg::Update(NotifUpdate::Removed(gone)));
        assert_eq!(armed(&cmd).len(), 1);
    }

    #[test]
    fn a_card_pushed_off_screen_loses_its_timer_and_hover() {
        let apps = ["a", "b", "c", "d", "e"];
        let cards: Vec<Notification> = (1u32..=5).map(|id| mk(apps[id as usize - 1], id)).collect();
        let (mut m, _mock) = view_with(cards.clone());
        // Four on screen, the oldest hovered.
        let oldest = cards[0].id;
        let (_, first, _) = armed(&update(&mut m, added(oldest)))[0];
        for card in &cards[1..MAX_SHOWN] {
            update(&mut m, added(card.id));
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
        update(&mut m, added(cards[MAX_SHOWN].id));
        assert!(!m.shown().iter().any(|n| n.id == oldest));
        assert!(!m.hovered.contains(&oldest) && !m.timers.contains_key(&oldest));
        // A shown card leaves; the pushed card returns and gets a fresh clock.
        let leaving = m.shown()[0].id;
        let cmd = update(&mut m, NotifMsg::Update(NotifUpdate::Removed(leaving)));
        let rearmed: Vec<(u32, u64)> = armed(&cmd).iter().map(|t| (t.0, t.1)).collect();
        assert_eq!(rearmed.len(), 1);
        assert_eq!(rearmed[0].0, oldest);
        assert_ne!(rearmed[0].1, first);
    }

    #[test]
    fn an_off_screen_card_does_not_expire_unseen() {
        let apps = ["a", "b", "c", "d", "e"];
        let cards: Vec<Notification> = (1u32..=5).map(|id| mk(apps[id as usize - 1], id)).collect();
        let (mut m, _mock) = view_with(cards.clone());
        let (id, generation, _) = armed(&update(&mut m, added(1)))[0];
        for card in &cards[1..] {
            update(&mut m, added(card.id));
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
        // Cut inside a tag: `…<i` is dropped.
        let pad = "x".repeat(MAX_BODY_CHARS - 2);
        assert_eq!(clamp_body(&format!("{pad}<i>long</i>")), pad);
        // Cut inside an entity: `…&am` is dropped.
        let pad = "x".repeat(MAX_BODY_CHARS - 4);
        assert_eq!(clamp_body(&format!("{pad}a&amp;b")), format!("{pad}a"));
        let short = "<b>kept</b> &amp; whole";
        assert_eq!(clamp_body(short), short);
    }

    #[test]
    fn a_snapshot_redecodes_icons() {
        let mut card = mk("chat", 7);
        card.icon = pixels(2, 2, 8, true, vec![0x40; 16]);
        let (mut m, _mock) = view_with(Vec::new());
        update(
            &mut m,
            NotifMsg::Update(NotifUpdate::Snapshot(vec![card.clone()])),
        );
        card.icon = pixels(4, 4, 16, true, vec![0x40; 64]);
        update(&mut m, NotifMsg::Update(NotifUpdate::Snapshot(vec![card])));
        let icon = m.icons.get(&7).and_then(Option::as_ref).expect("decoded");
        assert_eq!(icon.width(), 4);
    }

    #[test]
    fn untrusted_text_is_bounded_and_stripped() {
        let long = "x".repeat(10_000);
        assert_eq!(clamp_line(&long).chars().count(), MAX_LINE_CHARS);
        assert_eq!(clamp_line("a\nb\u{7}c"), "abc");
        assert_eq!(clamp_body(&long).chars().count(), MAX_BODY_CHARS);
        assert_eq!(clamp_body("  one\ntwo\u{7}  "), "one\ntwo");
    }

    #[test]
    fn the_input_region_covers_the_stack_or_nothing() {
        assert_eq!(input_region(None), None);
        assert_eq!(
            input_region(Some(Rect::new(0.0, 0.0, 380.0, 0.0))),
            Some(Vec::new())
        );
        let stack = Rect::new(0.0, 0.0, 380.0, 120.0);
        assert_eq!(input_region(Some(stack)), Some(vec![stack]));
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
}
