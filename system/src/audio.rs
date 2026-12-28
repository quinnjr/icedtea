//! Sound, by the PulseAudio protocol: that of `pipewire-pulse`, which is the
//! sound server we support. (The old PulseAudio daemon may work.)
//!
//! This is the way to the server: finding it, waiting for it, and moving the
//! bytes. What is said is in [`session`]. We never start a server; but where
//! systemd holds the socket for it, to connect is to wake it, as with every
//! program that plays a sound.

mod session;

use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::time::{Duration, Instant};

use async_io::{Async, Timer};
use icedtea_contract::system::AudioState;

use crate::service::{Ask, Door};
use crate::task::{or, within};
use crate::watch::Watch;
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

/// The longest pause before the socket is looked at and tried again, whatever we were
/// told of it: that finds what the watch has missed.
pub const LONGEST_PAUSE: Duration = Duration::from_secs(300);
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

/// Which socket this is, to know a new one by.
fn identity(path: &Path) -> Option<(u64, u64, i64, i64)> {
    let of = std::fs::metadata(path).ok()?;
    Some((of.dev(), of.ino(), of.ctime(), of.ctime_nsec()))
}

/// How it ended with a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// It was there for long.
    Well,
    /// It had told all, but was not there for long.
    Short,
    /// It never got that far.
    Away,
    /// Nobody listens at the socket.
    Deserted,
}

impl Ending {
    fn of(err: &std::io::Error) -> Self {
        match err.kind() {
            ErrorKind::ConnectionRefused => Ending::Deserted,
            _ => Ending::Away,
        }
    }

    /// The pause after this, given the one before.
    fn pause(self, last: Duration, longest: Duration) -> Duration {
        let second = Duration::from_secs(1);
        let next = match self {
            Ending::Well => second,
            // It may be started again right now, or crash all the time.
            Ending::Short => (last + second).min(second * 3),
            // Whoever comes to listen makes a new socket, but may take a moment
            // before listening.
            Ending::Deserted if last >= second * 4 => longest,
            Ending::Deserted | Ending::Away => last * 4,
        };
        next.max(second).min(longest)
    }
}

pub async fn run(door: &Door<AudioState, Command>, longest: Duration) {
    let Some(path) = socket() else {
        tracing::warn!("sound is not available: there is no path to a sound server's socket");
        return door.closed().await;
    };
    let core = core();
    let look = || (identity(&path), core.as_deref().and_then(identity));
    let (mut pause, mut last) = (Duration::ZERO, (None, None));
    let mut hint = Hint::default();
    loop {
        // First the watch, then the look: nothing falls between. PipeWire's own matters
        // for a server that is there, and for the hint.
        let matters = path.exists() || !hint.given;
        let watch = Watch::of(&path, core.as_deref().filter(|_| matters));
        let now = look();
        tracing::debug!(there = now.0.is_some(), "looked for the sound server");
        if now != last {
            (pause, last) = (Duration::ZERO, now);
        }
        if now.0.is_none() {
            let hint = hint.wait(&path, core.as_deref());
            let over = async {
                Timer::after(longest).await;
            };
            or(or(watch.change(), over), or(hint, door.closed())).await;
            continue;
        }
        // Also what no watch tells of, such as another directory in place of this one.
        let renewed = || async {
            while look() == last {
                or(watch.change(), async {
                    Timer::after(longest).await;
                })
                .await;
            }
        };
        if !pause.is_zero() {
            let over = async {
                Timer::after(pause).await;
                true
            };
            let another = async {
                renewed().await;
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
        let (why, ending) = match connected {
            Ok(stream) => talk(&stream, door, renewed()).await,
            Err(err) => (err.to_string(), Ending::of(&err)),
        };
        // Once, and not with every try.
        if pause.is_zero() || ending == Ending::Well {
            tracing::info!(why, "no connection to the sound server");
        } else {
            tracing::debug!(why, ?pause, "still no connection to the sound server");
        }
        pause = ending.pause(pause, longest);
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
    Renewed,
}

/// Talk with a server until one of the two has had enough, or, before it has told
/// anything, until the socket is `renewed`. Tells why, and how that was.
///
/// Its first word may take as long as it likes. systemd holds the socket also
/// while the server is stopped: then this waits in the queue, and is seen to as soon
/// as there is a server again.
async fn talk(
    stream: &Async<UnixStream>,
    door: &Door<AudioState, Command>,
    renewed: impl Future<Output = ()>,
) -> (String, Ending) {
    let mut began = None;
    let why = converse(stream, door, renewed, &mut began).await;
    let ending = match began {
        Some(began) if began.elapsed() > WELL => Ending::Well,
        Some(_) => Ending::Short,
        None => Ending::Away,
    };
    (why, ending)
}

/// `began` is when it had told all, if it ever did.
async fn converse(
    stream: &Async<UnixStream>,
    door: &Door<AudioState, Command>,
    renewed: impl Future<Output = ()>,
    began: &mut Option<Instant>,
) -> String {
    let mut session = Session::new();
    let mut chunk = vec![0u8; 16 * 1024];
    let mut renewed = pin!(renewed);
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
            or(
                async { Ok(Next::Asked(door.next().await)) },
                or(
                    async {
                        match session.due() {
                            Some(at) => Timer::at(at).await,
                            None => std::future::pending().await,
                        };
                        Ok(Next::Due)
                    },
                    async {
                        if began.is_some() {
                            std::future::pending::<()>().await;
                        }
                        renewed.as_mut().await;
                        Ok(Next::Renewed)
                    },
                ),
            ),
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
            Ok(Next::Renewed) => return "there is a new socket".to_owned(),
            Err(err) => return err.to_string(),
        }
        if let Err(why) = session.go_on(Instant::now()) {
            return why;
        }
        if let Some(state) = session.news() {
            began.get_or_insert_with(Instant::now);
            door.publish(state).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mutation checks: have a pause grow slower, or for ever; take each error for a
    /// socket that nobody listens at.
    #[test]
    fn the_pauses_go_by_how_it_ended() {
        let pauses = |from: u64, endings: [Ending; 6]| {
            let mut pause = Duration::from_secs(from);
            endings.map(|ending| {
                pause = ending.pause(pause, LONGEST_PAUSE);
                pause.as_secs()
            })
        };
        let away = Ending::of(&ErrorKind::PermissionDenied.into());
        assert_eq!(pauses(0, [away; 6]), [1, 4, 16, 64, 256, 300]);
        let deserted = Ending::of(&ErrorKind::ConnectionRefused.into());
        assert_eq!(pauses(0, [deserted; 6]), [1, 4, 300, 300, 300, 300]);
        assert_eq!(pauses(0, [Ending::Short; 6]), [1, 2, 3, 3, 3, 3]);
        let mixed = [away, Ending::Short, away, away, Ending::Well, away];
        assert_eq!(pauses(64, mixed), [256, 3, 12, 48, 1, 4]);
    }

    #[test]
    fn a_watch_tells_of_a_socket_in_a_directory_that_is_not_there_yet() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pulse/native");
        let told = |watch: &Watch| {
            async_io::block_on(within(Duration::from_secs(5), watch.change())).is_some()
        };
        let watch = Watch::of(&path, None);
        std::fs::create_dir(dir.path().join("pulse")).unwrap();
        assert!(told(&watch));
        let watch = Watch::of(&path, None);
        assert_eq!(identity(&path), None);
        let _socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(told(&watch));
        let first = identity(&path);
        assert!(first.is_some());
        std::fs::remove_file(&path).unwrap();
        let _another = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert_ne!(identity(&path), first);
    }

    /// Mutation check: watch the directory of PipeWire's own socket, or not that one.
    #[test]
    fn a_watch_tells_of_a_socket_that_goes_and_not_of_its_neighbours() {
        let dir = tempfile::tempdir().unwrap();
        let (path, core) = (dir.path().join("pulse/native"), dir.path().join("core"));
        std::fs::create_dir(dir.path().join("pulse")).unwrap();
        let told = |watch: &Watch, within_ms| {
            let limit = Duration::from_millis(within_ms);
            async_io::block_on(within(limit, watch.change())).is_some()
        };
        let listener = std::os::unix::net::UnixListener::bind(&core).unwrap();
        let watch = Watch::of(&path, Some(&core));
        std::fs::write(dir.path().join("neighbour"), "").unwrap();
        assert!(!told(&watch, 200));
        // Its server has it open still.
        std::fs::remove_file(&core).unwrap();
        assert!(told(&watch, 5000));
        drop(listener);
        let watch = Watch::of(&path, Some(&core));
        let _listener = std::os::unix::net::UnixListener::bind(&core).unwrap();
        assert!(told(&watch, 5000));
    }
}
