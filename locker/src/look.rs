//! `--look`: what the lock screen looks like, which is the user's colours, their picture and their
//! name. It has a process of its own, as each of those may hang, or be damaged by whoever made the
//! picture. It never sees a key.
//!
//! It stays until something of that changes, and ends then; the locker starts another.

use std::fs::File;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt as _;
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use icedtea_registry::{Registry, Store};
use icedtea_registry_schema::appearance::Appearance;
use icedtea_registry_schema::theme::ColorScheme;
use image::RgbImage;
use image::imageops::FilterType;
use rustix::event::{EventfdFlags, PollFd, PollFlags, eventfd, poll};
use rustix::fs::{MemfdFlags, SealFlags};
use rustix::io::Errno;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};
use rustix::process::{Resource, Rlimit, setrlimit};

use crate::child::{self, Variables};
use crate::face::{Color, Colors};
use crate::{Setup, sys, wire};

pub const LOOK: &str = "--look";

/// The most pixels of a picture, which is 16384 by 8192.
pub const MOST_PIXELS: u64 = 1 << 27;
/// How long it may work before the picture and the name do without it.
const PATIENCE: Duration = Duration::from_secs(10);
/// How long after one the next is started, so that a change that never ends costs little.
const PAUSE: Duration = Duration::from_secs(1);

const PROCESSOR_SECONDS: u64 = 20;
const MEMORY: u64 = 1 << 30;
const DESCRIPTORS: u64 = 64;

const APPEARANCE: &str = "/org/icedtea/appearance";

const COLORS: u8 = 1;
const PICTURE: u8 = 2;
const NAME: u8 = 3;
const DONE: u8 = 4;
const SIZE: u8 = 5;
const CHANGED: u8 = 6;
/// The most bytes of a packet.
const MOST: usize = 1024;

/// The picture for outputs of one size.
#[derive(Debug)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// Its pixels, as wl_shm's `xrgb8888` has them.
    pub memory: OwnedFd,
}

/// What `--look` has found.
#[derive(Debug)]
pub enum Found {
    Colors(Colors),
    Picture(Picture),
    Name(String),
    /// That was all, until something changes.
    Done,
    /// Something has, and this one ends.
    Changed,
}

impl Found {
    fn send(&self, socket: impl AsFd) -> io::Result<()> {
        match self {
            Self::Colors(colors) => {
                let all = [
                    colors.field,
                    colors.text,
                    colors.hint,
                    colors.button,
                    colors.arrow,
                    colors.edge,
                    colors.wrong,
                    colors.disc,
                ];
                send(socket, COLORS, &all.map(|color| color.0).concat(), None)
            }
            Self::Picture(picture) => {
                let size = size_bytes(picture.width, picture.height);
                send(socket, PICTURE, &size, Some(picture.memory.as_fd()))
            }
            Self::Name(name) => send(socket, NAME, name.as_bytes(), None),
            Self::Done => send(socket, DONE, &[], None),
            Self::Changed => send(socket, CHANGED, &[], None),
        }
    }

    /// `None` if it is none.
    fn decode(packet: &[u8], memory: Option<OwnedFd>) -> Option<Self> {
        let (tag, rest) = packet.split_first()?;
        match *tag {
            COLORS => {
                let all: [[u8; 3]; 8] = rest.as_chunks().0.try_into().ok()?;
                let [field, text, hint, button, arrow, edge, wrong, disc] = all.map(Color);
                (rest.len() == 24).then_some(Self::Colors(Colors {
                    field,
                    text,
                    hint,
                    button,
                    arrow,
                    edge,
                    wrong,
                    disc,
                }))
            }
            PICTURE => {
                let (width, height) = size_of_bytes(rest)?;
                let memory = memory?;
                is_whole(&memory, width, height).then_some(Self::Picture(Picture {
                    width,
                    height,
                    memory,
                }))
            }
            NAME => Some(Self::Name(wire::plain(str::from_utf8(rest).ok()?))),
            DONE => rest.is_empty().then_some(Self::Done),
            CHANGED => rest.is_empty().then_some(Self::Changed),
            _ => None,
        }
    }

    /// The next one, without waiting for it.
    fn receive(socket: impl AsFd) -> io::Result<Self> {
        let (packet, memory) = receive(socket)?;
        Self::decode(&packet, memory).ok_or_else(|| io::ErrorKind::InvalidData.into())
    }
}

fn size_bytes(width: u32, height: u32) -> [u8; 8] {
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&width.to_le_bytes());
    bytes[4..].copy_from_slice(&height.to_le_bytes());
    bytes
}

/// `None` for what no output has.
fn size_of_bytes(bytes: &[u8]) -> Option<(u32, u32)> {
    let sides: [[u8; 4]; 2] = bytes.as_chunks().0.try_into().ok()?;
    let [width, height] = sides.map(u32::from_le_bytes);
    let count = u64::from(width) * u64::from(height);
    let is_one = bytes.len() == 8 && (1..=MOST_PIXELS).contains(&count);
    is_one.then_some((width, height))
}

/// Whether all of the picture is there, and stays: who maps it is ended by reading from what is
/// not.
fn is_whole(memory: &OwnedFd, width: u32, height: u32) -> bool {
    let size = u64::from(width) * u64::from(height) * 4;
    let has = rustix::fs::fstat(memory).is_ok_and(|stat| u64::try_from(stat.st_size) == Ok(size));
    let seals = rustix::fs::fcntl_get_seals(memory);
    has && seals.is_ok_and(|seals| seals.contains(SealFlags::SHRINK | SealFlags::GROW))
}

fn send(socket: impl AsFd, tag: u8, text: &[u8], memory: Option<BorrowedFd<'_>>) -> io::Result<()> {
    let parts = [IoSlice::new(std::slice::from_ref(&tag)), IoSlice::new(text)];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut more = SendAncillaryBuffer::new(&mut space);
    let memory = memory.map(|memory| [memory]);
    if let Some(memory) = &memory {
        more.push(SendAncillaryMessage::ScmRights(memory));
    }
    let flags = SendFlags::NOSIGNAL | SendFlags::DONTWAIT;
    rustix::net::sendmsg(socket, &parts, &mut more, flags)?;
    Ok(())
}

fn receive(socket: impl AsFd) -> io::Result<(Vec<u8>, Option<OwnedFd>)> {
    let mut packet = vec![0; MOST];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut more = RecvAncillaryBuffer::new(&mut space);
    let flags = RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC;
    let read = loop {
        let mut parts = [IoSliceMut::new(&mut packet)];
        match rustix::net::recvmsg(&socket, &mut parts, &mut more, flags) {
            // The other end has gone without reading all. This is told once, and before what it has
            // said last.
            Err(Errno::INTR | Errno::CONNRESET) => {}
            read => break read?.bytes,
        }
    };
    let mut memory = None;
    for message in more.drain() {
        if let RecvAncillaryMessage::ScmRights(all) = message {
            memory = all.last();
        }
    }
    if read == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    packet.truncate(read);
    Ok((packet, memory))
}

/// The locker's side: the one that runs, and when the next one is started.
pub struct Look {
    variables: Variables,
    /// The sizes of the outputs, each once.
    sizes: Vec<(u32, u32)>,
    running: Option<Running>,
    next_at: Option<Duration>,
    has_failed: bool,
    ended: Vec<Child>,
}

struct Running {
    child: Child,
    socket: OwnedFd,
    since: Duration,
    is_done: bool,
    /// It is asked for pictures.
    has_pictures: bool,
    /// How much more it has to say, at most.
    left: usize,
}

/// What it says once, and a little more.
const SAID_ONCE: usize = 6;
/// What it says for each size: the picture, and that it is done.
const SAID_FOR_EACH: usize = 2;

impl Look {
    pub fn new(setup: &Setup, now: Duration) -> Self {
        Self {
            variables: setup.variables_for_look(),
            sizes: Vec::new(),
            running: None,
            next_at: Some(now),
            has_failed: false,
            ended: Vec::new(),
        }
    }

    /// Where it is heard.
    pub fn socket(&self) -> Option<BorrowedFd<'_>> {
        self.running.as_ref().map(|it| it.socket.as_fd())
    }

    /// There is an output of so many pixels.
    pub fn want(&mut self, width: u32, height: u32, now: Duration) {
        let is_one = size_of_bytes(&size_bytes(width, height)).is_some();
        if !is_one || self.sizes.contains(&(width, height)) {
            return;
        }
        self.sizes.push((width, height));
        if let Some(running) = self.running.as_mut().filter(|it| it.has_pictures) {
            running.left += SAID_FOR_EACH;
            running.is_done = false;
            running.since = now;
            let size = size_bytes(width, height);
            let _ = send(&running.socket, SIZE, &size, None);
        }
    }

    /// There is no output any more of any other size than these.
    pub fn keep(&mut self, is_wanted: impl Fn((u32, u32)) -> bool) {
        self.sizes.retain(|size| is_wanted(*size));
    }

    /// When [`Self::tick`] has something to do.
    pub fn due(&self) -> Option<Duration> {
        let late = self.running.as_ref().filter(|it| !it.is_done);
        let late = late.map(|it| it.since + PATIENCE);
        late.or(self.next_at)
    }

    pub fn tick(&mut self, now: Duration) {
        self.ended
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        let is_late = |it: &Running| !it.is_done && now >= it.since + PATIENCE;
        if self.running.as_ref().is_some_and(is_late) {
            say!("--look takes too long");
            self.ends(now);
        }
        if self.running.is_none() && self.next_at.is_some_and(|at| now >= at) {
            self.next_at = None;
            self.start(now);
        }
    }

    fn start(&mut self, now: Duration) {
        match child::start(LOOK, &self.variables) {
            Ok((child, socket)) => {
                // It may be the picture that the last one has failed of.
                let has_pictures = !self.has_failed;
                let sizes = self.sizes.iter().filter(|_| has_pictures);
                for (width, height) in sizes {
                    let _ = send(&socket, SIZE, &size_bytes(*width, *height), None);
                }
                self.running = Some(Running {
                    child,
                    socket,
                    since: now,
                    is_done: false,
                    has_pictures,
                    left: SAID_ONCE + self.sizes.len() * SAID_FOR_EACH,
                });
            }
            Err(err) => {
                say!("cannot start --look: {err}");
                self.fails(now);
            }
        }
    }

    /// What it has found, if there is something new.
    pub fn hear(&mut self, now: Duration) -> Option<Found> {
        let running = self.running.as_mut()?;
        let found = Found::receive(&running.socket);
        let is_nothing = |err: &io::Error| err.kind() == io::ErrorKind::WouldBlock;
        if found.as_ref().is_err_and(is_nothing) {
            return None;
        }
        if running.left == 0 {
            // No picture that is only damaged makes it do that, so there is no other.
            say!("--look says too much");
            running.is_done = false;
            self.has_failed = true;
            self.ends(now);
            return None;
        }
        running.left -= 1;
        match found {
            Ok(Found::Done) => {
                running.is_done = true;
                self.has_failed = false;
                None
            }
            // Even if it was asked for one more picture meanwhile, which the next one gives.
            Ok(Found::Changed) => {
                running.is_done = true;
                self.has_failed = false;
                self.ends(now);
                None
            }
            Ok(found) => Some(found),
            Err(_) => {
                self.ends(now);
                None
            }
        }
    }

    fn ends(&mut self, now: Duration) {
        let Some(mut running) = self.running.take() else {
            return;
        };
        let _ = running.child.kill();
        self.ended.push(running.child);
        if running.is_done {
            // Something has changed.
            self.next_at = Some(now.max(running.since + PAUSE));
        } else {
            self.fails(now);
        }
    }

    /// It is tried once more, without the picture, and then what is missing stays away.
    fn fails(&mut self, now: Duration) {
        if !std::mem::replace(&mut self.has_failed, true) {
            self.next_at = Some(now + PATIENCE);
        }
    }
}

/// All that a change of is a reason to end.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Shown {
    colors: Colors,
    picture: Option<String>,
}

impl Shown {
    fn of(appearance: &Appearance) -> Self {
        let scheme = appearance.color_scheme;
        let css = scheme.css_with(&appearance.palette);
        let dark = ColorScheme::Dark.css_with(&appearance.palette);
        let color = |css: &str, token: &str| {
            let start = format!("@define-color {token} ");
            // The last one counts, which is that of the user.
            let value = css.lines().rev().find_map(|line| line.strip_prefix(&start));
            value.and_then(|value| color_of(value.trim_end_matches(';')))
        };
        let usual = Colors::default();
        let find = |token, usual| color(&css, token).unwrap_or(usual);
        let find_dark = |token, usual| color(&dark, token).unwrap_or(usual);
        Self {
            colors: Colors {
                field: find("field_bg", usual.field),
                text: find("text", usual.text),
                hint: find("text_dim", usual.hint),
                button: find("accent_bg", usual.button),
                arrow: find("accent_fg", usual.arrow),
                edge: find_dark("accent", usual.edge),
                wrong: find_dark("error_text", usual.wrong),
                disc: find_dark("control_hover_bg", usual.disc),
            },
            picture: appearance.shown_wallpaper(),
        }
    }
}

/// One that is written as `#rrggbb`.
fn color_of(text: &str) -> Option<Color> {
    let digits = text.strip_prefix('#').filter(|it| it.len() == 6)?;
    let number = u32::from_str_radix(digits, 16).ok()?;
    let [_, r, g, b] = number.to_be_bytes();
    Some(Color([r, g, b]))
}

/// Be `--look` with these arguments after it, and return the status to exit with.
pub fn run(arguments: &[std::ffi::OsString]) -> u8 {
    let Some(socket) = child::be(arguments).and_then(child::Given::socket) else {
        say!("--look is for the lock screen alone");
        return 2;
    };
    sys::ignore_broken_pipes();
    match limit_itself().and_then(|()| look(&socket)) {
        Ok(()) => 0,
        Err(err) => {
            say!("--look: {err}");
            1
        }
    }
}

fn limit_itself() -> io::Result<()> {
    rustix::thread::set_no_new_privs(true)?;
    for (resource, most) in [
        (Resource::Cpu, PROCESSOR_SECONDS),
        (Resource::As, MEMORY),
        (Resource::Fsize, MOST_PIXELS * 4),
        (Resource::Nofile, DESCRIPTORS),
    ] {
        let most = Some(most);
        setrlimit(
            resource,
            Rlimit {
                current: most,
                maximum: most,
            },
        )?;
    }
    Ok(())
}

/// Without a registry there is what a new user has.
fn default_registry() -> io::Result<Registry> {
    let store = Store::in_memory(icedtea_registry_schema::schema()).map_err(io::Error::other)?;
    Ok(Registry::direct(Arc::new(Mutex::new(store))))
}

fn look(socket: &OwnedFd) -> io::Result<()> {
    let changed = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
    let tell = changed.try_clone()?;
    let is_told = |registry: &Registry| {
        registry.watch(APPEARANCE.to_string(), move |_, _| {
            let _ = rustix::io::write(&tell, &1_u64.to_ne_bytes());
        })
    };
    // Before it is read, so that no change is missed.
    let registry = Registry::connect_in_time();
    let registry = registry.and_then(|registry| is_told(&registry).map(|()| registry));
    let load = |registry: &Registry| Appearance::load(registry).map(|it| Shown::of(&it));
    let read = registry.and_then(|registry| load(&registry).map(|shown| (registry, shown)));
    let (registry, shown) = match read {
        Ok(read) => read,
        Err(err) => {
            say!("--look: {err}");
            let registry = default_registry()?;
            let shown = load(&registry).map_err(io::Error::other)?;
            (registry, shown)
        }
    };
    Found::Colors(shown.colors).send(socket)?;
    let mut is_named = false;
    loop {
        let mut is_all = true;
        loop {
            match receive(socket) {
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                asked => {
                    let (packet, _) = asked?;
                    let size = packet.split_first().filter(|(tag, _)| **tag == SIZE);
                    let size = size.and_then(|(_, rest)| size_of_bytes(rest));
                    let (width, height) = size.ok_or(io::ErrorKind::InvalidData)?;
                    is_all = false;
                    if let Some(path) = &shown.picture {
                        match picture(path, width, height) {
                            Ok(picture) => Found::Picture(picture).send(socket)?,
                            Err(err) => say!("--look: {path}: {err}"),
                        }
                    }
                }
            }
        }
        if !std::mem::replace(&mut is_named, true) {
            is_all = false;
            // This can go to a directory service, which takes its time.
            if let Some(name) = sys::full_name() {
                let end = name.floor_char_boundary(MOST - 1);
                Found::Name(name[..end].to_string()).send(socket)?;
            }
        }
        if !is_all {
            Found::Done.send(socket)?;
        }
        let mut any = [
            PollFd::new(socket, PollFlags::IN),
            PollFd::new(&changed, PollFlags::IN),
        ];
        match poll(&mut any, None) {
            Err(Errno::INTR) => {}
            polled => {
                polled?;
            }
        }
        let is_changed = !any[1].revents().is_empty();
        if is_changed {
            let _ = rustix::io::read(&changed, &mut [0; 8]);
            // One that cannot be read now is looked for by the next one.
            if load(&registry).map_or(true, |now| now != shown) {
                return Found::Changed.send(socket);
            }
        }
    }
}

/// The picture at `path`, as the desktop shows it on an output of so many pixels.
fn picture(path: &str, width: u32, height: u32) -> io::Result<Picture> {
    let whole = image::open(path).map_err(io::Error::other)?;
    let (left, top, across, down) = middle((whole.width(), whole.height()), (width, height));
    let part = whole.crop_imm(left, top, across, down);
    drop(whole);
    let part = match (across, down) == (width, height) {
        true => part,
        // The mean of whole pixels takes a fraction of the time, and is as good for that.
        false if across >= width * 2 => part.thumbnail_exact(width, height),
        false => part.resize_exact(width, height, FilterType::Triangle),
    };
    let mut pixels = part.into_rgb8();
    shade(&mut pixels);
    let memory = File::from(rustix::fs::memfd_create(
        "icedtea-locker",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?);
    let mut row = Vec::with_capacity(width as usize * 4);
    for (number, line) in (0_u64..).zip(pixels.as_raw().chunks(width as usize * 3)) {
        row.clear();
        for [r, g, b] in line.as_chunks().0 {
            row.extend([*b, *g, *r, 0xff]);
        }
        memory.write_all_at(&row, number * row.len() as u64)?;
    }
    let seals = SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL;
    rustix::fs::fcntl_add_seals(&memory, seals)?;
    Ok(Picture {
        width,
        height,
        memory: memory.into(),
    })
}

/// The part of a picture that fills an output without being stretched: its middle, as large as
/// there is. It is left, top, width and height.
fn middle(picture: (u32, u32), output: (u32, u32)) -> (u32, u32, u32, u32) {
    let [width, height, to_width, to_height] =
        [picture.0, picture.1, output.0, output.1].map(u64::from);
    let across = (height * to_width / to_height).clamp(1, width.max(1)) as u32;
    let down = (width * to_height / to_width).clamp(1, height.max(1)) as u32;
    let (left, top) = ((picture.0 - across) / 2, (picture.1 - down) / 2);
    (left, top, across, down)
}

/// How bright what is behind white text may be, so that its contrast is 3 to 1: it is large.
const BRIGHT: f32 = 140.0;

/// The clock is white, and lies on the lower part of the picture. Where that is bright, it is made
/// as dark as it needs to be, and fades into the rest. A dark picture stays as it is.
fn shade(pixels: &mut RgbImage) {
    let (width, height) = pixels.dimensions();
    let clock = height * 3 / 10;
    let above = height * 4 / 10;
    let from = height - clock;
    // Nearly the brightest there is, as text is read a piece at a time.
    let mut counts = [0_u64; 256];
    let half = width.div_ceil(2);
    let mut all = 0;
    for y in (from..height).step_by(4) {
        for x in (0..half).step_by(4) {
            counts[usize::from(brightness(pixels.get_pixel(x, y).0))] += 1;
            all += 1;
        }
    }
    let mut left = all / 20;
    let bright = (0..=255_u8).rev().find(|value| {
        let count = counts[usize::from(*value)];
        let is_it = count > left;
        left = left.saturating_sub(count);
        is_it
    });
    let bright = f32::from(bright.unwrap_or(0));
    if bright <= BRIGHT {
        return;
    }
    let most = 1.0 - BRIGHT / bright;
    for y in from - above..height {
        let far = ((y - (from - above)) as f32 / above.max(1) as f32).min(1.0);
        // Slow at both ends, so that no edge shows.
        let keep = 1.0 - most * far * far * (3.0 - 2.0 * far);
        for x in 0..width {
            for part in &mut pixels.get_pixel_mut(x, y).0 {
                *part = (f32::from(*part) * keep).round() as u8;
            }
        }
    }
}

/// How bright a colour is to the eye, as a grey.
fn brightness([r, g, b]: [u8; 3]) -> u8 {
    let [r, g, b] = [r, g, b].map(|part| (f32::from(part) / 255.0).powi(2));
    let light = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    (light.sqrt() * 255.0).round() as u8
}

#[cfg(test)]
pub mod tests {
    use image::Rgb;

    use super::*;
    use crate::child::socket_pair;

    fn memory(size: u64, seals: SealFlags) -> OwnedFd {
        let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
        let memory = rustix::fs::memfd_create("test", flags).expect("memory");
        rustix::fs::ftruncate(&memory, size).expect("a size");
        rustix::fs::fcntl_add_seals(&memory, seals).expect("sealed");
        memory
    }

    // Mutation checks: do not look at the size, or at either seal, or at how many there are.
    #[test]
    fn a_picture_is_all_there_and_stays_so() {
        let both = SealFlags::SHRINK | SealFlags::GROW;
        let packet = |width, height| [&[PICTURE][..], &size_bytes(width, height)].concat();
        let is_one = |packet: &[u8], memory| Found::decode(packet, memory).is_some();
        assert!(is_one(&packet(4, 2), Some(memory(32, both))));
        for (size, seals) in [
            (31, both),
            (33, both),
            (32, SealFlags::SHRINK),
            (32, SealFlags::GROW),
        ] {
            assert!(!is_one(&packet(4, 2), Some(memory(size, seals))), "{size}");
        }
        assert!(!is_one(&packet(4, 2), None));
        let pipe = rustix::pipe::pipe().expect("a pipe").0;
        assert!(!is_one(&packet(4, 2), Some(pipe)));
        assert!(!is_one(&packet(0, 2), Some(memory(0, both))));
        let many = u64::from(u32::MAX).pow(2);
        assert!(many > MOST_PIXELS);
        assert_eq!(size_of_bytes(&size_bytes(u32::MAX, u32::MAX)), None);
        assert_eq!(size_of_bytes(&size_bytes(16384, 8192)), Some((16384, 8192)));
        assert_eq!(size_of_bytes(&size_bytes(16385, 8192)), None);
    }

    #[test]
    fn what_is_found_arrives_and_nonsense_is_none() {
        let (here, there) = socket_pair().expect("sockets");
        let colors = Colors::default();
        Found::Colors(colors).send(&here).expect("send");
        let heard = Found::receive(&there).expect("receive");
        assert!(matches!(heard, Found::Colors(found) if found == colors));
        Found::Name("A\nB\u{202e}".into())
            .send(&here)
            .expect("send");
        let heard = Found::receive(&there).expect("receive");
        assert!(matches!(heard, Found::Name(name) if name == "A B"));
        let picture = Picture {
            width: 2,
            height: 1,
            memory: memory(8, SealFlags::SHRINK | SealFlags::GROW),
        };
        Found::Picture(picture).send(&here).expect("send");
        let heard = Found::receive(&there).expect("receive");
        assert!(matches!(heard, Found::Picture(it) if (it.width, it.height) == (2, 1)));
        for packet in [
            &[COLORS][..],
            &[COLORS; 24],
            &[COLORS; 26],
            &[NAME, 0xff],
            &[DONE, 0],
            &[CHANGED, 0],
            &[SIZE],
            &[0],
        ] {
            assert!(Found::decode(packet, None).is_none(), "{packet:?}");
        }
    }

    #[test]
    fn a_picture_fills_the_output_with_its_middle() {
        assert_eq!(middle((1600, 900), (1280, 720)), (0, 0, 1600, 900));
        assert_eq!(middle((1600, 900), (900, 900)), (350, 0, 900, 900));
        assert_eq!(middle((900, 1600), (1600, 900)), (0, 547, 900, 506));
        assert_eq!(middle((1, 1), (1920, 1080)), (0, 0, 1, 1));
        assert_eq!(middle((5000, 1), (1, 5000)), (2499, 0, 1, 1));
    }

    /// White on it has a contrast of 3 to 1, and what is dark enough stays as it is.
    // Mutation checks: leave out the shade, or shade all; take the mean for the brightest.
    #[test]
    fn the_clock_can_be_read_on_any_picture() {
        let dark = RgbImage::from_pixel(64, 100, Rgb([90, 100, 110]));
        let mut same = dark.clone();
        shade(&mut same);
        assert_eq!(same, dark);
        // Bright in every other column of what it looks at.
        let mut bright =
            RgbImage::from_fn(64, 100, |x, _| Rgb([if x % 8 < 4 { 255 } else { 0 }; 3]));
        shade(&mut bright);
        assert_eq!(bright.get_pixel(0, 10).0, [255; 3]);
        for y in 70..100 {
            assert!(brightness(bright.get_pixel(0, y).0) <= 140, "{y}");
        }
        let half = brightness(bright.get_pixel(0, 50).0);
        assert!((150..250).contains(&half), "{half}");
        // The smallest ones there are.
        for (width, height) in [(1, 1), (1, 9), (9, 1)] {
            shade(&mut RgbImage::from_pixel(width, height, Rgb([255; 3])));
        }
    }

    #[test]
    fn colors_are_those_of_the_mode() {
        let registry = default_registry().expect("a registry");
        let mut appearance = Appearance::load(&registry).expect("the defaults");
        appearance.color_scheme = ColorScheme::Light;
        let light = Shown::of(&appearance).colors;
        assert_eq!(light.field, Color([255; 3]));
        appearance.color_scheme = ColorScheme::Dark;
        let dark = Shown::of(&appearance).colors;
        assert!(brightness(dark.field.0) < 60);
        assert!(brightness(dark.text.0) > 180);
        assert_eq!(dark.edge, light.edge, "the picture is dark in both");
        let registry = Appearance::load(&registry).expect("the defaults");
        assert_eq!(Shown::of(&registry).colors, Colors::default());
        let dark_css = ColorScheme::Dark.css_with(&appearance.palette);
        let Color([r, g, b]) = crate::face::DIM;
        let dim = format!("@define-color bar_bg #{r:02x}{g:02x}{b:02x};");
        assert!(dark_css.contains(&dim), "{dim}");
        appearance.palette.accent = "#aa3300".into();
        let own = Shown::of(&appearance).colors;
        assert_eq!(own.button, Color([0xaa, 0x33, 0x00]));
        assert_ne!(own.edge, dark.edge);
        assert_eq!(color_of("#12aBff"), Some(Color([0x12, 0xab, 0xff])));
        for text in ["", "123456", "#12345", "#1234567", "#12345g", "red"] {
            assert_eq!(color_of(text), None, "{text}");
        }
    }

    /// One that runs, as far as the locker can tell, and the other end of its socket.
    pub fn running() -> (Look, OwnedFd) {
        let (socket, other) = socket_pair().expect("sockets");
        let child = std::process::Command::new("sleep").arg("60").spawn();
        let running = Running {
            child: child.expect("sleep"),
            socket,
            since: Duration::ZERO,
            is_done: false,
            has_pictures: true,
            left: SAID_ONCE,
        };
        let look = Look {
            running: Some(running),
            ..look()
        };
        (look, other)
    }

    /// Say that there is a picture of this size, of nothing.
    pub fn send_picture(socket: &OwnedFd, width: u32, height: u32) {
        let size = u64::from(width) * u64::from(height) * 4;
        let picture = Picture {
            width,
            height,
            memory: memory(size, SealFlags::SHRINK | SealFlags::GROW),
        };
        Found::Picture(picture).send(socket).expect("send");
    }

    fn sizes_asked(socket: &OwnedFd) -> Vec<(u32, u32)> {
        let packets = std::iter::from_fn(|| receive(socket).ok());
        let sizes = packets.map(|(packet, _)| size_of_bytes(&packet[1..]).expect("a size"));
        sizes.collect()
    }

    fn end(mut look: Look) {
        look.ends(Duration::ZERO);
        for mut child in look.ended {
            child.wait().expect("killed");
        }
    }

    /// It may say two things for each size that it is asked for, and few others. One that says more
    /// is ended, and there is no other.
    // Mutation checks: never end it; have another one; count nothing for a size.
    #[test]
    fn a_look_that_says_too_much_is_ended() {
        let now = Duration::from_secs(5);
        for is_done in [false, true] {
            let (mut look, socket) = running();
            for side in 1..=3 {
                look.want(side, 1, now);
            }
            if is_done {
                Found::Done.send(&socket).expect("send");
                assert!(look.hear(now).is_none());
            }
            let most = SAID_ONCE + 3 * SAID_FOR_EACH - usize::from(is_done);
            for number in 0..=most {
                assert!(look.running.is_some(), "{number}");
                Found::Name("x".into()).send(&socket).expect("send");
                assert_eq!(look.hear(now).is_some(), number < most, "{number}");
            }
            assert!(look.running.is_none());
            assert_eq!(look.due(), None);
            end(look);
        }
    }

    /// What no picture can be made for would end it, each time anew.
    // Mutation checks: ask for any size; ask the one that is to do without.
    #[test]
    fn it_is_asked_for_what_it_can_do() {
        let (mut look, socket) = running();
        for (width, height) in [(1, 1), (16385, 8192), (0, 5), (1, 1), (16384, 8192)] {
            look.want(width, height, Duration::ZERO);
        }
        assert_eq!(sizes_asked(&socket), [(1, 1), (16384, 8192)]);
        assert_eq!(look.sizes, [(1, 1), (16384, 8192)]);
        look.running.as_mut().expect("one").has_pictures = false;
        look.want(2, 2, Duration::ZERO);
        assert_eq!(sizes_asked(&socket), []);
        assert_eq!(look.sizes.len(), 3, "the next one is");
        end(look);
    }

    fn look() -> Look {
        Look {
            variables: Vec::new(),
            sizes: Vec::new(),
            running: None,
            next_at: None,
            has_failed: false,
            ended: Vec::new(),
        }
    }

    /// An output has another size just as the wallpaper changes: the next one is asked for all
    /// pictures, as this one has not failed.
    // Mutation checks: take it for a failure; go by whether it was done; forget the new size; hear
    // only that it has gone.
    #[test]
    fn a_change_is_no_failure_while_it_is_asked_for_more() {
        let now = Duration::from_secs(5);
        for is_heard_first in [false, true] {
            let (mut look, socket) = running();
            look.want(1, 1, now);
            Found::Done.send(&socket).expect("send");
            assert!(look.hear(now).is_none());
            Found::Changed.send(&socket).expect("send");
            if is_heard_first {
                assert!(look.hear(now).is_none());
                look.want(2, 1, now);
            } else {
                look.want(2, 1, now);
                // It goes without having read that.
                drop(socket);
                assert!(look.hear(now).is_none());
            }
            assert!(look.running.is_none());
            assert!(!look.has_failed, "the next one is asked for pictures");
            assert_eq!(look.due().map(|at| at <= now + PAUSE), Some(true));
            assert_eq!(look.sizes, [(1, 1), (2, 1)]);
            end(look);
        }
    }

    /// One that ends before it is done is tried once more, and one that hangs is ended.
    // Mutation checks: try for ever; start at once; do not end what hangs.
    #[test]
    fn a_look_that_fails_is_tried_once_more() {
        let second = Duration::from_secs;
        let run = |look: &mut Look, since, is_done| {
            let (socket, other) = socket_pair().expect("sockets");
            let child = std::process::Command::new("sleep").arg("60").spawn();
            look.running = Some(Running {
                child: child.expect("sleep"),
                socket,
                since,
                is_done,
                has_pictures: true,
                left: SAID_ONCE,
            });
            other
        };
        // A program that another test starts just now has it as well until it runs.
        let hang_up = |socket: OwnedFd| {
            rustix::net::shutdown(&socket, rustix::net::Shutdown::Both).expect("hang up");
        };
        let mut look = look();
        // What was done and ends has seen a change.
        for _ in 0..3 {
            hang_up(run(&mut look, second(5), true));
            assert!(look.hear(second(5)).is_none());
            assert_eq!(look.due(), Some(second(6)));
        }
        hang_up(run(&mut look, second(5), true));
        assert!(look.hear(second(50)).is_none());
        assert_eq!(look.due(), Some(second(50)));
        look.next_at = None;
        let _hangs = run(&mut look, second(100), false);
        assert_eq!(look.due(), Some(second(110)));
        look.tick(second(109));
        assert!(look.running.is_some());
        look.tick(second(110));
        assert!(look.running.is_none());
        assert_eq!(look.due(), Some(second(120)));
        look.next_at = None;
        hang_up(run(&mut look, second(120), false));
        assert!(look.hear(second(121)).is_none());
        assert_eq!(look.due(), None, "it does without");
        for mut child in look.ended {
            child.wait().expect("killed");
        }
    }
}
