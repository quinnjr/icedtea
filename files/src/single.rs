//! One process, however many windows it has.
//!
//! Who has the program's name on the bus has them. One started later says what is to be opened,
//! and ends. What is asked for that way may come from any program of the user, so it can do no
//! more than the window itself: it names folders on this computer, nothing is mounted for it, and
//! there is an end to how many windows it gets.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use icedtea_bus::Connection;
use icedtea_contract::{FILES_APP_ID, FILES_PATH};
use zbus::connection::Builder;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::message::Header;

/// How long the other one has to answer. After that there is a second process rather than none.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// The most that one call can open, and the longest text it may have for each.
const MOST_AT_ONCE: usize = 16;
const LONGEST: usize = 16 * 1024;

/// The most windows there are.
pub const MOST_WINDOWS: usize = 32;

/// Something for the main thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Have a window on this folder.
    Open(PathBuf),
    /// A window is gone.
    Closed,
}

/// Where that is told. Nothing more is taken once the program ends.
#[derive(Clone)]
pub struct Door(Arc<Mutex<Inside>>);

struct Inside {
    /// `None` once it is shut.
    tx: Option<std::sync::mpsc::Sender<Event>>,
    windows: usize,
}

impl Door {
    #[must_use]
    pub fn new(tx: std::sync::mpsc::Sender<Event>) -> Self {
        let tx = Some(tx);
        Self(Arc::new(Mutex::new(Inside { tx, windows: 0 })))
    }

    fn inside(&self) -> std::sync::MutexGuard<'_, Inside> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Have a window on each of `folders`. False if there cannot be that many, or none any more.
    pub fn open(&self, folders: Vec<PathBuf>) -> bool {
        let mut inside = self.inside();
        let Some(tx) = inside.tx.clone() else {
            return false;
        };
        if inside.windows + folders.len() > MOST_WINDOWS {
            return false;
        }
        inside.windows += folders.len();
        let mut folders = folders.into_iter().map(Event::Open);
        folders.all(|event| tx.send(event).is_ok())
    }

    /// A window is gone. Whoever hears [`Event::Closed`] asks [`Self::shut`] then.
    pub fn closed(&self) {
        let mut inside = self.inside();
        inside.windows = inside.windows.saturating_sub(1);
        if let Some(tx) = &inside.tx {
            let _ = tx.send(Event::Closed);
        }
    }

    /// Shut it if there is no window, nor one to come. Whether it is.
    #[must_use]
    pub fn shut(&self) -> bool {
        let mut inside = self.inside();
        if inside.windows == 0 {
            inside.tx = None;
        }
        inside.tx.is_none()
    }
}

/// The folder that `text` names: an absolute path, or a `file:` address of this computer. `None`
/// for anything else.
#[must_use]
pub fn folder_of(text: &str) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;
    let bytes = match text.strip_prefix("file://") {
        // A host would be between the two.
        Some(address) if address.starts_with('/') => decoded(address)?,
        Some(_) => return None,
        None => text.as_bytes().to_vec(),
    };
    let path = PathBuf::from(OsString::from_vec(bytes));
    let is_plain = path.is_absolute() && !path.as_os_str().as_encoded_bytes().contains(&0);
    is_plain.then(|| without_dots(&path))
}

/// `address` with its `%20` and the like as what they stand for.
fn decoded(address: &str) -> Option<Vec<u8>> {
    // What is after these is not of the path.
    if address.contains(['?', '#']) {
        return None;
    }
    let mut bytes = address.bytes();
    let mut out = Vec::with_capacity(address.len());
    while let Some(byte) = bytes.next() {
        out.push(match byte {
            b'%' => {
                let mut digit = || char::from(bytes.next()?).to_digit(16);
                u8::try_from(digit()? * 16 + digit()?).ok()?
            }
            byte => byte,
        });
    }
    Some(out)
}

/// `path` without `.` and `..`, as one would go there step by step.
fn without_dots(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
            _ => {}
        }
    }
    out
}

/// The folders that these arguments of the program name, or else `home`.
#[must_use]
pub fn folders_from_args(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    here: &Path,
    home: &Path,
) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    for arg in args.into_iter().take(MOST_AT_ONCE) {
        let folder = match arg.to_str() {
            Some(text) if text.contains("://") => folder_of(text),
            _ => Some(without_dots(&here.join(&arg))),
        };
        match folder {
            Some(folder) => folders.push(folder),
            None => tracing::warn!(?arg, "this is no folder of this computer"),
        }
    }
    if folders.is_empty() {
        folders.push(home.to_path_buf());
    }
    folders
}

/// What others ask of the program.
struct Asked {
    door: Door,
    /// The user it is of.
    owner: u32,
}

#[zbus::interface(name = "org.icedtea.Files")]
impl Asked {
    /// Have a window on each of these folders: absolute paths, or addresses that begin with
    /// `file:///`. False if there is none, as something in it is neither, or it is too much.
    async fn open(
        &self,
        folders: Vec<String>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &zbus::Connection,
    ) -> bool {
        let Some(sender) = header.sender() else {
            return false;
        };
        if user_of(bus, sender.as_str()).await != Some(self.owner) {
            tracing::warn!("someone else asked for a window");
            return false;
        }
        match asked_for(&folders) {
            Some(folders) => self.door.open(folders),
            None => false,
        }
    }
}

fn asked_for(folders: &[String]) -> Option<Vec<PathBuf>> {
    let is_much = folders.len() > MOST_AT_ONCE || folders.iter().any(|text| text.len() > LONGEST);
    if folders.is_empty() || is_much {
        return None;
    }
    folders.iter().map(|text| folder_of(text)).collect()
}

async fn user_of(bus: &zbus::Connection, client: &str) -> Option<u32> {
    let name = Some("org.freedesktop.DBus");
    let path = "/org/freedesktop/DBus";
    let body = (client,);
    let answer = bus.call_method(name, path, name, "GetConnectionUnixUser", &body);
    answer.await.ok()?.body().deserialize().ok()
}

/// Whether this process is to have windows.
#[must_use]
pub enum Start {
    /// It is. Others find it for as long as this connection is kept, if any.
    Windows(Option<Connection>),
    /// Another one has done what this one is for.
    HandedOver,
}

/// Look for a process that has windows already, on this bus or on the session's, and have it open
/// `folders`. If there is none, `door` hears what is asked of this one.
pub fn start(address: Option<&str>, folders: &[PathBuf], door: Door) -> Start {
    let builder = match address {
        Some(address) => Builder::address(address),
        None => Builder::session(),
    };
    let owner = rustix::process::getuid().as_raw();
    let builder = builder.serve_at(FILES_PATH, Asked { door, owner });
    let conn = match icedtea_registry::bus::connect(builder, CALL_TIMEOUT) {
        Ok(conn) => conn,
        Err(err) => {
            tracing::warn!(%err, "no other process is looked for");
            return Start::Windows(None);
        }
    };
    // In the queue for the name: this one has it once the other is gone.
    match conn.request_name_with_flags(FILES_APP_ID, RequestNameFlags::empty()) {
        Ok(RequestNameReply::InQueue) => match is_opened_elsewhere(&conn, folders) {
            Ok(true) => Start::HandedOver,
            Ok(false) => Start::Windows(Some(conn)),
            Err(err) => {
                tracing::warn!(%err, "the other process does not answer");
                Start::Windows(Some(conn))
            }
        },
        Ok(_) => Start::Windows(Some(conn)),
        Err(err) => {
            tracing::warn!(%err, "another process does not find this one");
            Start::Windows(None)
        }
    }
}

/// Whether another process that has the name opens `folders`. If it has ended meanwhile, the name
/// is this one's.
fn is_opened_elsewhere(conn: &Connection, folders: &[PathBuf]) -> zbus::Result<bool> {
    let folders: Vec<String> = folders.iter().map(|folder| address_of(folder)).collect();
    let bus = Some("org.freedesktop.DBus");
    let path = "/org/freedesktop/DBus";
    let owner = conn.call_method(bus, path, bus, "GetNameOwner", &(FILES_APP_ID,))?;
    let owner: String = owner.body().deserialize()?;
    if conn.unique_name().is_some_and(|own| **own == *owner) {
        return Ok(false);
    }
    let (owner, iface) = (Some(owner.as_str()), Some(FILES_APP_ID));
    let answer = conn.call_method(owner, FILES_PATH, iface, "Open", &(folders,))?;
    answer.body().deserialize()
}

/// The `file:` address of `path`, which any name can be told by.
#[must_use]
pub fn address_of(path: &Path) -> String {
    let mut out = "file://".to_owned();
    for byte in path.as_os_str().as_encoded_bytes() {
        match byte {
            b'/' | b'-' | b'.' | b'_' | b'~' => out.push(char::from(*byte)),
            byte if byte.is_ascii_alphanumeric() => out.push(char::from(*byte)),
            byte => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
#[path = "../../session/tests/support/mod.rs"]
mod private_bus;

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStrExt as _;
    use std::sync::mpsc::channel;

    // Mutation checks: take an address with a host; leave the `..`; take a `%` for itself.
    #[test]
    fn only_a_folder_of_this_computer_is_opened() {
        let of = |text| folder_of(text).map(|path| path.display().to_string());
        assert_eq!(of("/home/me/a b"), Some("/home/me/a b".into()));
        assert_eq!(
            of("file:///home/me/a%20b%C3%BC"),
            Some("/home/me/a bü".into())
        );
        assert_eq!(of("/home/me/../you/./x"), Some("/home/you/x".into()));
        assert_eq!(of("file:///a/%2E%2E/b"), Some("/b".into()));
        for bad in [
            "",
            "home",
            "~",
            "smb://server/share",
            "file://server/share",
            "file://localhost/tmp",
            "file:/tmp",
            "file:///a%0",
            "file:///a%zz",
            "file:///a%00b",
            "/a\0b",
            "file:///a?b",
            "trash:///",
        ] {
            assert_eq!(of(bad), None, "{bad:?}");
        }
        let odd = Path::new(OsStr::from_bytes(b"/a \xff%\n"));
        assert_eq!(folder_of(&address_of(odd)).as_deref(), Some(odd));
    }

    // Mutation checks: leave either limit out; open those that are good of a list.
    #[test]
    fn there_is_an_end_to_what_is_opened() {
        let of = |texts: &[&str]| {
            let texts: Vec<String> = texts.iter().map(|text| (*text).to_owned()).collect();
            asked_for(&texts).map(|folders| folders.len())
        };
        assert_eq!(of(&["/a", "/b"]), Some(2));
        assert_eq!(of(&["/a", "smb://b"]), None);
        assert_eq!(of(&[]), None);
        assert_eq!(of(&["/a"; MOST_AT_ONCE + 1]), None);
        assert_eq!(of(&[&format!("/{}", "a".repeat(LONGEST))]), None);

        let (tx, rx) = channel();
        let door = Door::new(tx);
        let one = || vec![PathBuf::from("/")];
        assert_eq!((0..40).filter(|_| door.open(one())).count(), MOST_WINDOWS);
        assert_eq!(rx.try_iter().count(), MOST_WINDOWS);
        assert!(!door.shut());
        door.closed();
        assert!(door.open(one()));
        for _ in 0..MOST_WINDOWS {
            door.closed();
        }
        assert!(door.shut());
        assert!(!door.open(one()), "it is about to end");
    }

    #[test]
    fn arguments_go_from_where_the_program_was_started() {
        let of = |args: &[&str]| {
            let args = args.iter().map(OsString::from);
            let folders = folders_from_args(args, Path::new("/tmp"), Path::new("/home/me"));
            let folders = folders.iter().map(|folder| folder.display().to_string());
            folders.collect::<Vec<_>>().join(" ")
        };
        assert_eq!(of(&[]), "/home/me");
        assert_eq!(of(&["a", "../b", "/c", "file:///d"]), "/tmp/a /b /c /d");
        assert_eq!(of(&["smb://x/y"]), "/home/me");
    }

    /// A second one has the first open its folders, and both have a name for them that is no text.
    // Mutation check: do not ask who has the name.
    #[test]
    fn a_second_start_hands_over() {
        let Some(bus) = private_bus::spawn() else {
            eprintln!("{} no dbus-daemon", private_bus::SKIP_MARKER);
            return;
        };
        let odd = PathBuf::from(OsStr::from_bytes(b"/tmp/caf\xe9 1"));
        let address = Some(&*bus.address);
        let (tx, asked) = channel();
        let Start::Windows(Some(first)) = start(address, &[], Door::new(tx)) else {
            panic!("there is no other");
        };
        assert!(
            !is_opened_elsewhere(&first, &[]).expect("an answer"),
            "it is itself"
        );
        let (tx, _asked) = channel();
        let second = start(address, std::slice::from_ref(&odd), Door::new(tx));
        assert!(matches!(second, Start::HandedOver));
        assert_eq!(asked.try_recv(), Ok(Event::Open(odd)));
    }
}
