//! Clipboard and primary selection, in the shape `harness/src/lib.rs` already
//! proves against this compositor: manager -> per-seat device -> `Dispatch`
//! impls for device/offer/source, with `event_created_child!` wiring the
//! offer.
//!
//! Drag and drop is not wired here: a drag stays within its app (`crate::dnd`).

use std::cell::RefCell;
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use icedtea_contract::transfer;
use wayland_client::protocol::{
    wl_callback, wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source,
};
use wayland_client::{Connection, Dispatch, QueueHandle, event_created_child};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1, zwp_primary_selection_device_v1,
    zwp_primary_selection_offer_v1, zwp_primary_selection_source_v1,
};

use zeroize::Zeroize as _;

use super::WindowState;

/// What a text is offered as.
pub const TEXT_MIME: &str = "text/plain;charset=utf-8";

/// What a text can be had as, the best first. All of them are UTF-8, or refused.
const TEXT_TYPES: [&str; 3] = [TEXT_MIME, "UTF8_STRING", "text/plain"];

/// The most a single paste will read. There is none of what is longer.
///
/// The writer is another client; without a cap, one that streams forever turns
/// a paste into an OOM.
pub(crate) const MAX_OFFER_BYTES: usize = 16 * 1024 * 1024;

/// How long whoever has the clipboard has got to hand it over. The user waits for it.
pub const PASTE_WITHIN: Duration = Duration::from_millis(500);

/// The text of a data offer's pipe, as [`transfer::read`] has it.
#[must_use]
pub fn read_offer_fd(fd: OwnedFd, deadline: Duration, most: usize) -> Option<String> {
    let mut bytes = transfer::read(fd, deadline, most)?;
    // The mime type promises UTF-8; anything else is another client's bug and
    // is dropped rather than lossily mangled into the user's document.
    match String::from_utf8(std::mem::take(&mut *bytes)) {
        Ok(text) => Some(text),
        Err(err) => {
            err.into_bytes().zeroize();
            None
        }
    }
}

/// A type that nobody else offers, to know what is on offer for ours.
fn own_type() -> String {
    use std::hash::BuildHasher;
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    // The keys of the hasher are random.
    let random = || std::collections::hash_map::RandomState::new().hash_one(count);
    format!(
        "application/x-icedtea-own-{:016x}{:016x}",
        random(),
        random()
    )
}

/// What there is of the clipboard, or of the primary selection: `O` is an offer, `S` a source.
struct Side<O, S> {
    /// One that was made known, with its types. Whether it is of this or of a drag is yet to come.
    coming: Option<(O, Vec<String>)>,
    /// What is there, and its types.
    offer: Option<(O, Vec<String>)>,
    own: Option<Own<S>>,
}

/// What we offer.
struct Own<S> {
    source: S,
    /// The [type](own_type) to know it by.
    mime: String,
    text: String,
    /// The compositor has not yet got to it. What it said last is of before, and nobody answers
    /// for that any more.
    is_new: bool,
}

/// The compositor got to what we offer with this [type](own_type). If it took it, it said so
/// before that.
struct Reached(String);

impl<O, S> Default for Side<O, S> {
    fn default() -> Self {
        Side {
            coming: None,
            offer: None,
            own: None,
        }
    }
}

impl<O: PartialEq + Clone, S: PartialEq> Side<O, S> {
    fn add_type(&mut self, offer: &O, mime: String) {
        if let Some((coming, types)) = &mut self.coming
            && coming == offer
        {
            types.push(mime);
        }
    }

    /// Now `offer` is there. Gives the one that was.
    fn select(&mut self, offer: Option<O>) -> Option<O> {
        let coming = self
            .coming
            .take_if(|(coming, _)| Some(&*coming) == offer.as_ref());
        std::mem::replace(&mut self.offer, coming).map(|(offer, _)| offer)
    }

    /// Our own text, if that is what is there. It is us who would have to answer, while we wait
    /// for that. That we offered it says so only until the compositor got to it: it may not have
    /// taken it.
    fn own_text(&self) -> Option<&str> {
        let own = self.own.as_ref()?;
        let is_there = || self.offer.as_ref()?.1.contains(&own.mime).then_some(());
        (own.is_new || is_there().is_some()).then_some(&own.text)
    }

    fn reached(&mut self, mime: &str) {
        if let Some(own) = self.own.as_mut().filter(|own| own.mime == mime) {
            own.is_new = false;
        }
    }

    fn is_there(&self) -> bool {
        self.offer.is_some() || self.own_text().is_some()
    }

    /// What to ask for a text, and as what.
    fn text_offer(&self) -> Option<(O, &'static str)> {
        let (offer, types) = self.offer.as_ref()?;
        let mime = TEXT_TYPES
            .into_iter()
            .find(|mime| types.iter().any(|it| it == mime))?;
        Some((offer.clone(), mime))
    }

    /// The text of `source`, if it is what we offer.
    fn text_of(&self, source: &S) -> Option<&str> {
        let own = self.own.as_ref()?;
        (own.source == *source).then_some(&own.text)
    }

    /// Something else is there instead of `source`.
    fn cancelled(&mut self, source: &S) {
        self.own.take_if(|own| own.source == *source);
    }
}

/// The offer/source bookkeeping `Dispatch` impls below write into and
/// [`Clipboard`]'s methods read from. Shared (`Rc<RefCell<..>>`) because the
/// `Dispatch` impls run on `&mut WindowState`, not on `Clipboard` itself --
/// `WindowState` holds a clone of the same `Rc` from the moment [`Clipboard`]
/// is built.
#[derive(Default)]
pub(crate) struct ClipboardShared {
    clipboard: Side<wl_data_offer::WlDataOffer, wl_data_source::WlDataSource>,
    primary: Side<
        zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1,
        zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
    >,
}

/// `wl_data_device` + `zwp_primary_selection_device_v1`, bound the moment the
/// compositor advertised both manager globals and `Window::open`'s roundtrips
/// saw a `wl_seat`.
///
/// Built lazily by [`super::Window::clipboard`] rather than eagerly by
/// `Window::open`: a headless/offscreen test harness that never touches the
/// clipboard should never pay for (or fail on) a global it does not need.
///
/// A [`Clipboard::offscreen`] instance has no transport at all: it keeps the
/// same four methods over two in-process slots, for `App::run_offscreen`,
/// which has no compositor to talk to (contract deviation D10).
pub struct Clipboard {
    transport: Transport,
    /// Of the last input. Without that of one it had, a client may not set the clipboard.
    serial: u32,
}

/// Where a [`Clipboard`]'s text actually lives.
enum Transport {
    /// A real connection: sources, offers and pipes.
    Wayland(Box<Wayland>),
    /// No connection: two in-process slots.
    Offscreen(Offscreen),
}

/// The Wayland objects a connected clipboard drives.
struct Wayland {
    conn: Connection,
    qh: QueueHandle<WindowState>,
    manager: wl_data_device_manager::WlDataDeviceManager,
    device: wl_data_device::WlDataDevice,
    primary_manager:
        Option<zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1>,
    primary_device: Option<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1>,
    shared: Rc<RefCell<ClipboardShared>>,
}

impl Drop for Wayland {
    /// The program is about to end, as a rule.
    fn drop(&mut self) {
        // The surface is gone already, but nobody was told: without this the window would
        // stand still on the screen meanwhile.
        let _ = self.conn.flush();
        transfer::finish();
    }
}

/// The two slots a compositor-less clipboard round-trips through.
#[derive(Default)]
struct Offscreen {
    selection: Option<String>,
    primary: Option<String>,
}

impl Clipboard {
    /// Degrades to the in-process [`Clipboard::offscreen`] transport (with a
    /// warning) when `manager` is `None` -- the compositor never advertised
    /// `wl_data_device_manager` -- exactly as the primary-selection half
    /// already does for its own missing manager. Contract §3.8's original
    /// fail-fast ruling was amended by the M3 review-fix wave: a legal
    /// minimal compositor costs the app its clipboard, not its life.
    pub(crate) fn new(
        conn: Connection,
        qh: QueueHandle<WindowState>,
        manager: Option<wl_data_device_manager::WlDataDeviceManager>,
        seat: &wayland_client::protocol::wl_seat::WlSeat,
        primary_manager: Option<
            zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
        >,
        shared: Rc<RefCell<ClipboardShared>>,
    ) -> Self {
        let Some(manager) = manager else {
            tracing::warn!(
                "compositor did not advertise wl_data_device_manager; \
                 the clipboard degrades to an in-process buffer"
            );
            return Self::offscreen();
        };
        let device = manager.get_data_device(seat, &qh, ());
        let primary_device = primary_manager
            .as_ref()
            .map(|manager| manager.get_device(seat, &qh, ()));
        Self {
            serial: 0,
            transport: Transport::Wayland(Box::new(Wayland {
                conn,
                qh,
                manager,
                device,
                primary_manager,
                primary_device,
                shared,
            })),
        }
    }

    /// A clipboard with no Wayland connection: an in-process buffer that
    /// `copy`/`paste`/`set_primary`/`primary` round-trip through.
    ///
    /// `App::run_offscreen` (contract §4.7) runs the whole loop with no
    /// compositor, and every `EventCx` requires a `&mut Clipboard`. Each
    /// method keeps its signature; only the transport changes.
    #[must_use]
    pub fn offscreen() -> Clipboard {
        Clipboard {
            serial: 0,
            transport: Transport::Offscreen(Offscreen::default()),
        }
    }

    pub(crate) fn note_serial(&mut self, serial: u32) {
        self.serial = serial;
    }

    /// The serial of the last input, for [`Self::copy`] and [`Self::set_primary`].
    #[must_use]
    pub fn serial(&self) -> u32 {
        self.serial
    }

    /// Own the clipboard: create a `wl_data_source` advertising
    /// [`TEXT_MIME`], hold `text` to answer its `Send`, and `set_selection` it
    /// with `serial`.
    pub fn copy(&mut self, text: &str, serial: u32) {
        let wl = match &mut self.transport {
            Transport::Wayland(wl) => wl,
            Transport::Offscreen(slots) => {
                slots.selection = Some(text.to_string());
                return;
            }
        };
        let source = wl.manager.create_data_source(&wl.qh, ());
        let own = own_type();
        source.offer(TEXT_MIME.to_string());
        source.offer(own.clone());
        wl.device.set_selection(Some(&source), serial);
        wl.conn.display().sync(&wl.qh, Reached(own.clone()));
        wl.shared.borrow_mut().clipboard.own = Some(Own {
            source,
            mime: own,
            text: text.to_string(),
            is_new: true,
        });
        if let Err(err) = wl.conn.flush() {
            tracing::warn!(%err, "flush after copy failed; the connection may be dead");
        }
    }

    /// Read the current clipboard offer, if any, blocking on its pipe until
    /// EOF or `deadline`.
    #[must_use]
    pub fn paste(&mut self, deadline: Duration, most: usize) -> Option<String> {
        let is_short = |text: &&str| text.len() <= most;
        let wl = match &mut self.transport {
            Transport::Wayland(wl) => wl,
            Transport::Offscreen(slots) => {
                return slots
                    .selection
                    .as_deref()
                    .filter(is_short)
                    .map(str::to_string);
            }
        };
        let (offer, mime) = {
            let shared = wl.shared.borrow();
            if let Some(text) = shared.clipboard.own_text() {
                return Some(text).filter(is_short).map(str::to_string);
            }
            shared.clipboard.text_offer()?
        };
        let (read, write) = std::io::pipe()
            .inspect_err(|err| tracing::warn!(%err, "could not create a pipe for a paste"))
            .ok()?;
        offer.receive(mime.to_string(), write.as_fd());
        if let Err(err) = wl.conn.flush() {
            tracing::warn!(%err, "flush after paste's receive() failed; the connection may be dead");
        }
        drop(write);
        read_offer_fd(read.into(), deadline, most)
    }

    /// As [`Clipboard::copy`], but for the primary (middle-click) selection.
    /// A silent no-op if the compositor never advertised
    /// `zwp_primary_selection_device_manager_v1`: unlike the clipboard proper,
    /// primary selection is a convenience some compositors omit.
    pub fn set_primary(&mut self, text: &str, serial: u32) {
        let wl = match &mut self.transport {
            Transport::Wayland(wl) => wl,
            Transport::Offscreen(slots) => {
                slots.primary = Some(text.to_string());
                return;
            }
        };
        let (Some(manager), Some(device)) = (&wl.primary_manager, &wl.primary_device) else {
            tracing::warn!("no zwp_primary_selection_device_manager_v1; set_primary is a no-op");
            return;
        };
        let source = manager.create_source(&wl.qh, ());
        let own = own_type();
        source.offer(TEXT_MIME.to_string());
        source.offer(own.clone());
        device.set_selection(Some(&source), serial);
        wl.conn.display().sync(&wl.qh, Reached(own.clone()));
        wl.shared.borrow_mut().primary.own = Some(Own {
            source,
            mime: own,
            text: text.to_string(),
            is_new: true,
        });
        if let Err(err) = wl.conn.flush() {
            tracing::warn!(%err, "flush after set_primary failed; the connection may be dead");
        }
    }

    /// As [`Clipboard::paste`], but for the primary selection.
    #[must_use]
    pub fn primary(&mut self, deadline: Duration, most: usize) -> Option<String> {
        let is_short = |text: &&str| text.len() <= most;
        let wl = match &mut self.transport {
            Transport::Wayland(wl) => wl,
            Transport::Offscreen(slots) => {
                return slots
                    .primary
                    .as_deref()
                    .filter(is_short)
                    .map(str::to_string);
            }
        };
        let (offer, mime) = {
            let shared = wl.shared.borrow();
            if let Some(text) = shared.primary.own_text() {
                return Some(text).filter(is_short).map(str::to_string);
            }
            shared.primary.text_offer()?
        };
        let (read, write) = std::io::pipe()
            .inspect_err(|err| tracing::warn!(%err, "could not create a pipe for a primary paste"))
            .ok()?;
        offer.receive(mime.to_string(), write.as_fd());
        if let Err(err) = wl.conn.flush() {
            tracing::warn!(%err, "flush after primary's receive() failed; the connection may be dead");
        }
        drop(write);
        read_offer_fd(read.into(), deadline, most)
    }

    /// Whether a clipboard offer is currently available to [`Clipboard::paste`].
    #[must_use]
    pub fn has_selection(&self) -> bool {
        match &self.transport {
            Transport::Wayland(wl) => wl.shared.borrow().clipboard.is_there(),
            Transport::Offscreen(slots) => slots.selection.is_some(),
        }
    }

    /// Whether a primary-selection offer is currently available to
    /// [`Clipboard::primary`].
    #[must_use]
    pub fn has_primary(&self) -> bool {
        match &self.transport {
            Transport::Wayland(wl) => wl.shared.borrow().primary.is_there(),
            Transport::Offscreen(slots) => slots.primary.is_some(),
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Reached> for WindowState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        Reached(mime): &Reached,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && let Some(shared) = state.clipboard_shared.as_ref()
        {
            let mut shared = shared.borrow_mut();
            shared.clipboard.reached(mime);
            shared.primary.reached(mime);
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for WindowState {
    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(shared) = state.clipboard_shared.as_ref() else {
            return;
        };
        match event {
            wl_data_device::Event::DataOffer { id } => {
                shared.borrow_mut().clipboard.coming = Some((id, Vec::new()));
            }
            wl_data_device::Event::Selection { id } => {
                let old = shared.borrow_mut().clipboard.select(id);
                if let Some(old) = old {
                    old.destroy();
                }
            }
            _ => {}
        }
    }

    // `data_offer` (opcode 0) introduces a server-created `wl_data_offer`.
    event_created_child!(WindowState, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for WindowState {
    fn event(
        state: &mut Self,
        offer: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event
            && let Some(shared) = state.clipboard_shared.as_ref()
        {
            shared.borrow_mut().clipboard.add_type(offer, mime_type);
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for WindowState {
    fn event(
        state: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(shared) = state.clipboard_shared.as_ref() else {
            return;
        };
        match event {
            wl_data_source::Event::Send { mime_type, fd } if mime_type == TEXT_MIME => {
                if let Some(text) = shared.borrow().clipboard.text_of(source) {
                    transfer::send(fd, text.as_bytes());
                }
            }
            wl_data_source::Event::Cancelled => {
                source.destroy();
                shared.borrow_mut().clipboard.cancelled(source);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for WindowState {
    fn event(
        _: &mut Self,
        _: &wl_data_device_manager::WlDataDeviceManager,
        _: wl_data_device_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1, ()>
    for WindowState
{
    fn event(
        _: &mut Self,
        _: &zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
        _: zwp_primary_selection_device_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, ()> for WindowState {
    fn event(
        state: &mut Self,
        _: &zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1,
        event: zwp_primary_selection_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(shared) = state.clipboard_shared.as_ref() else {
            return;
        };
        match event {
            zwp_primary_selection_device_v1::Event::DataOffer { offer } => {
                shared.borrow_mut().primary.coming = Some((offer, Vec::new()));
            }
            zwp_primary_selection_device_v1::Event::Selection { id } => {
                let old = shared.borrow_mut().primary.select(id);
                if let Some(old) = old {
                    old.destroy();
                }
            }
            _ => {}
        }
    }

    // `data_offer` (opcode 0) introduces a server-created primary offer.
    event_created_child!(WindowState, zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE => (zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, ()),
    ]);
}

impl Dispatch<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, ()> for WindowState {
    fn event(
        state: &mut Self,
        offer: &zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1,
        event: zwp_primary_selection_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = event
            && let Some(shared) = state.clipboard_shared.as_ref()
        {
            shared.borrow_mut().primary.add_type(offer, mime_type);
        }
    }
}

impl Dispatch<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1, ()> for WindowState {
    fn event(
        state: &mut Self,
        source: &zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
        event: zwp_primary_selection_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(shared) = state.clipboard_shared.as_ref() else {
            return;
        };
        match event {
            zwp_primary_selection_source_v1::Event::Send { mime_type, fd }
                if mime_type == TEXT_MIME =>
            {
                if let Some(text) = shared.borrow().primary.text_of(source) {
                    transfer::send(fd, text.as_bytes());
                }
            }
            zwp_primary_selection_source_v1::Event::Cancelled => {
                source.destroy();
                shared.borrow_mut().primary.cancelled(source);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_OFFER_BYTES, Own, Side, TEXT_MIME, read_offer_fd};
    use std::io::Write;
    use std::time::Duration;

    #[test]
    fn the_mime_type_is_the_one_gtk_and_the_harness_agree_on() {
        assert_eq!(TEXT_MIME, "text/plain;charset=utf-8");
    }

    #[test]
    fn an_offer_is_read_to_eof() {
        let (read, mut write) = std::io::pipe().expect("pipe");
        std::thread::spawn(move || {
            write.write_all(b"hello ").expect("write");
            write.write_all("wörld".as_bytes()).expect("write");
        });
        assert_eq!(
            read_offer_fd(read.into(), Duration::from_secs(2), MAX_OFFER_BYTES).as_deref(),
            Some("hello wörld")
        );
    }

    #[test]
    fn a_non_utf8_offer_is_dropped_not_a_panic() {
        // The mime type says UTF-8; another client may still send anything.
        let (read, mut write) = std::io::pipe().expect("pipe");
        std::thread::spawn(move || {
            let _ = write.write_all(&[0xFF, 0xFE, 0x00, 0x80]);
        });
        assert_eq!(
            read_offer_fd(read.into(), Duration::from_secs(2), MAX_OFFER_BYTES),
            None
        );
    }

    /// Ours is what has our type; and what has no text is not asked for one.
    // Mutation checks: go by that we offered something; not at all, or until something else was
    // got to; by the types of a drag; take the first
    // type that there is.
    #[test]
    fn what_is_on_offer_is_known_by_its_types() {
        let mut side: Side<u32, u32> = Side::default();
        let offer = |side: &mut Side<u32, u32>, id: u32, types: &[&str]| {
            side.coming = Some((id, Vec::new()));
            for mime in types {
                side.add_type(&id, (*mime).to_string());
            }
        };
        side.own = Some(Own {
            source: 7,
            mime: "own".to_string(),
            text: "mine".to_string(),
            is_new: true,
        });
        // Until the compositor got to it, and not to one before.
        side.reached("another");
        assert_eq!((side.own_text(), side.is_there()), (Some("mine"), true));
        side.reached("own");
        assert_eq!((side.own_text(), side.is_there()), (None, false));
        offer(&mut side, 1, &["text/plain", "UTF8_STRING"]);
        side.select(Some(1));
        assert_eq!(
            (side.own_text(), side.text_offer()),
            (None, Some((1, "UTF8_STRING")))
        );
        // A drag comes by.
        offer(&mut side, 2, &["own"]);
        assert_eq!(
            (side.own_text(), side.text_offer()),
            (None, Some((1, "UTF8_STRING")))
        );
        offer(&mut side, 3, &[TEXT_MIME, "own"]);
        assert_eq!(side.select(Some(3)), Some(1));
        assert_eq!(side.own_text(), Some("mine"));
        offer(&mut side, 4, &["image/png", "text/html"]);
        side.select(Some(4));
        assert_eq!((side.own_text(), side.text_offer()), (None, None));
        side.cancelled(&8);
        assert_eq!(side.text_of(&7), Some("mine"));
        side.cancelled(&7);
        assert_eq!(side.text_of(&7), None);
        side.select(None);
        assert_eq!(side.text_offer(), None);
        assert_ne!(super::own_type(), super::own_type());
    }
}
