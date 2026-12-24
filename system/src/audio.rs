//! Sound, by the PulseAudio protocol: that of `pipewire-pulse`, which is the
//! sound server we support. (The old PulseAudio daemon may work.)
//!
//! This is the way to the server: finding it, waiting for it, and moving the
//! bytes. What is said is in [`session`]. We never start a server; but where
//! systemd holds the socket for it, to connect is to wake it, as with every
//! program that plays a sound.

mod session;

use std::io::{ErrorKind, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use async_io::{Async, Timer};
use icedtea_contract::system::AudioState;
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

use crate::service::{Ask, Door};
use crate::task::{next_pause, or, within};
use session::Session;

/// What a command is about. A device by the server's name for it, or the
/// default one by an empty name; a stream by its number.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    Output(String),
    Input(String),
    Stream(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Volume(Target, u32),
    Mute(Target, bool),
    Default(Target),
}

/// The longest pause before a server that is not well is tried again, if its
/// socket is not made anew before.
const LONGEST_PAUSE: Duration = Duration::from_secs(300);
/// A server that was there for this long is well.
const WELL: Duration = Duration::from_secs(60);
/// How long a session may take to have all of its parts.
const STARTING: Duration = Duration::from_secs(10);

/// Where the server's socket is, or is going to be. As its own clients do, but
/// for the ways over the network. `None` if that is the only way.
fn socket() -> Option<PathBuf> {
    let path = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    if let Ok(servers) = std::env::var("PULSE_SERVER")
        && !servers.trim().is_empty()
    {
        return servers.split_whitespace().find_map(|server| {
            // It can be for one machine only: `{id}unix:/path`.
            let server = server.rsplit_once('}').map_or(server, |(_, s)| s);
            let server = server.strip_prefix("unix:").unwrap_or(server);
            server.starts_with('/').then(|| PathBuf::from(server))
        });
    }
    let dir = path("PULSE_RUNTIME_PATH").or_else(|| Some(path("XDG_RUNTIME_DIR")?.join("pulse")));
    Some(dir?.join("native"))
}

/// PipeWire's own socket. Its PulseAudio server lets nobody in without it.
fn core() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(Path::new(&dir).join("pipewire-0"))
}

/// Tells of changes in the nearest directory that there is above each path.
struct Watch(Option<Async<OwnedFd>>);

impl Watch {
    fn above<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Self {
        let watch = || {
            let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).ok()?;
            let what = WatchFlags::CREATE
                | WatchFlags::MOVED_TO
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF
                | WatchFlags::ONLYDIR;
            for path in paths {
                path.ancestors()
                    .skip(1)
                    .find(|dir| inotify::add_watch(&fd, *dir, what).is_ok())?;
            }
            Async::new(fd).ok()
        };
        Watch(watch())
    }

    async fn change(&self) {
        let Some(fd) = &self.0 else {
            return std::future::pending().await;
        };
        if fd.readable().await.is_err() {
            return std::future::pending().await;
        }
        // What it was doesn't matter: whoever waits looks for itself.
        let mut events = [0u8; 4096];
        while rustix::io::read(fd.get_ref(), &mut events[..]).is_ok_and(|read| read > 0) {}
    }
}

/// Which socket this is, to know a new one by.
fn identity(path: &Path) -> Option<(u64, u64, i64, i64)> {
    let of = std::fs::metadata(path).ok()?;
    Some((of.dev(), of.ino(), of.ctime(), of.ctime_nsec()))
}

pub async fn run(door: &Door<AudioState, Command>) {
    let Some(path) = socket() else {
        tracing::warn!("sound is not available: there is no path to a sound server's socket");
        return door.closed().await;
    };
    let core = core();
    let both = || {
        [Some(path.as_path()), core.as_deref()]
            .into_iter()
            .flatten()
    };
    let look = || (identity(&path), core.as_deref().and_then(identity));
    let (mut pause, mut last) = (Duration::ZERO, (None, None));
    let mut hint = Hint::default();
    loop {
        // First the watch, then the look: nothing falls between.
        let watch = Watch::above(both());
        let now = look();
        tracing::debug!(there = now.0.is_some(), "looked for the sound server");
        if now != last {
            (pause, last) = (Duration::ZERO, now);
        }
        if now.0.is_none() {
            let wait = or(watch.change(), hint.wait(&path, core.as_deref()));
            or(wait, door.closed()).await;
            continue;
        }
        if !pause.is_zero() {
            let over = async {
                Timer::after(pause).await;
                true
            };
            let another = async {
                while look() == last {
                    watch.change().await;
                }
                false
            };
            let closed = async {
                door.closed().await;
                false
            };
            if !or(over, or(another, closed)).await {
                continue;
            }
        }
        let began = Instant::now();
        let connected = or(
            async {
                within(STARTING, Async::<UnixStream>::connect(&path))
                    .await
                    .unwrap_or_else(|| Err(ErrorKind::TimedOut.into()))
            },
            async {
                door.closed().await;
                unreachable!("the door stays closed until we open it")
            },
        )
        .await;
        let why = match connected {
            Ok(stream) => talk(&stream, door).await,
            Err(err) => err.to_string(),
        };
        if began.elapsed() > WELL {
            pause = Duration::ZERO;
        }
        // Once, and not with every try.
        if pause.is_zero() {
            tracing::info!(why, "no connection to the sound server");
        } else {
            tracing::debug!(why, ?pause, "still no connection to the sound server");
        }
        pause = next_pause(pause, LONGEST_PAUSE);
    }
}

/// Names the package that is missing where PipeWire runs without its
/// PulseAudio server.
#[derive(Default)]
struct Hint {
    given: bool,
}

impl Hint {
    async fn wait(&mut self, path: &Path, core: Option<&Path>) {
        if !self.given {
            // It may just be starting.
            Timer::after(STARTING).await;
            if core.is_some_and(Path::exists) && !path.exists() {
                self.given = true;
                tracing::warn!(
                    "sound is not available: PipeWire runs, but not its PulseAudio server. \
                     It is in the package pipewire-pulse (Arch, Debian) or \
                     pipewire-pulseaudio (Fedora)"
                );
            }
        }
        std::future::pending().await
    }
}

enum Next {
    Readable,
    Writable,
    Asked(Ask<Command>),
    Due,
}

/// Talk with a server until one of the two has had enough. Says why.
async fn talk(stream: &Async<UnixStream>, door: &Door<AudioState, Command>) -> String {
    let mut session = Session::new();
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        // What can be written at once, is.
        while !session.outgoing().is_empty() {
            match stream.get_ref().write(session.outgoing()) {
                Ok(0) => return "it closed the connection".to_owned(),
                Ok(sent) => session.sent(sent),
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return err.to_string(),
            }
        }
        let next = or(
            or(
                async { stream.readable().await.map(|()| Next::Readable) },
                async {
                    if session.outgoing().is_empty() {
                        std::future::pending::<()>().await;
                    }
                    stream.writable().await.map(|()| Next::Writable)
                },
            ),
            or(async { Ok(Next::Asked(door.next().await)) }, async {
                match session.due() {
                    Some(at) => Timer::at(at).await,
                    None => std::future::pending().await,
                };
                Ok(Next::Due)
            }),
        )
        .await;
        match next {
            Ok(Next::Readable) => match stream.get_ref().read(&mut chunk) {
                Ok(0) => return "it closed the connection".to_owned(),
                Ok(read) => {
                    if let Err(why) = session.received(&chunk[..read], Instant::now()) {
                        return why;
                    }
                }
                Err(err)
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(err) => return err.to_string(),
            },
            Ok(Next::Writable) => {}
            Ok(Next::Asked(ask)) => session.asked(ask),
            Ok(Next::Due) => {}
            Err(err) => return err.to_string(),
        }
        if let Err(why) = session.go_on(Instant::now()) {
            return why;
        }
        if let Some(state) = session.news() {
            door.publish(state).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watch_tells_of_a_socket_in_a_directory_that_is_not_there_yet() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pulse/native");
        let told = |watch: &Watch| {
            async_io::block_on(within(Duration::from_secs(5), watch.change())).is_some()
        };
        let watch = Watch::above([path.as_path()]);
        std::fs::create_dir(dir.path().join("pulse")).unwrap();
        assert!(told(&watch));
        let watch = Watch::above([path.as_path()]);
        assert_eq!(identity(&path), None);
        let _socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(told(&watch));
        let first = identity(&path);
        assert!(first.is_some());
        std::fs::remove_file(&path).unwrap();
        let _another = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert_ne!(identity(&path), first);
    }
}
