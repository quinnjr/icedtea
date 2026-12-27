//! The daemon on two buses of the test's own, and mocks of the services that it
//! talks to. Nothing here touches the session, the network or the sound of the
//! machine that the tests run on.

#![allow(dead_code)]

pub mod client;
#[path = "../../../session/tests/support/mod.rs"]
pub mod private_bus;
pub mod sound;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write as _;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use icedtea_bus::{Connection, MessageIterator, answered, block_on};
use icedtea_contract::system::{SYSTEM_BUS_NAME, SYSTEM_PATH, SystemError};
use zbus::message::{Header, Message, Type};
use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

#[allow(unused_imports)]
pub(crate) use private_bus::{PrivateBus, SKIP_MARKER, spawn};

pub const LONG: Duration = Duration::from_secs(15);

/// `None` without a `dbus-daemon`, which is said past the test runner's capture.
pub fn world() -> Option<World> {
    let (Some(session), Some(system)) = (private_bus::spawn(), private_bus::spawn()) else {
        // `eprintln!` would be shown for a test that fails only.
        let _ = writeln!(std::io::stderr(), "{SKIP_MARKER} no dbus-daemon");
        return None;
    };
    Some(World {
        daemon: None,
        session,
        system: Some(system),
        runtime: tempfile::tempdir().unwrap(),
    })
}

pub struct World {
    daemon: Option<Child>,
    pub session: PrivateBus,
    pub system: Option<PrivateBus>,
    pub runtime: tempfile::TempDir,
}

impl World {
    pub fn system(&self) -> &str {
        &self.system.as_ref().unwrap().address
    }

    pub fn socket(&self) -> PathBuf {
        self.runtime.path().join("pulse/native")
    }

    /// Start the daemon, which says all it can, and wait for its name.
    pub fn start(&mut self) -> Connection {
        let log = std::fs::File::create(self.runtime.path().join("log")).unwrap();
        let daemon = Command::new(env!("CARGO_BIN_EXE_icedtea-system"))
            .env("DBUS_SESSION_BUS_ADDRESS", &self.session.address)
            .env("DBUS_SYSTEM_BUS_ADDRESS", self.system())
            .env("XDG_RUNTIME_DIR", self.runtime.path())
            .env_remove("PULSE_SERVER")
            .env_remove("PULSE_RUNTIME_PATH")
            .env("USER", "somebody")
            .env("NO_COLOR", "1")
            // As much as anybody could ask for.
            .env("RUST_LOG", "trace,zbus::connection=trace,zbus=trace")
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap();
        self.daemon = Some(daemon);
        let client = self.client();
        self.wait_for_name(&client);
        client
    }

    pub fn wait_for_name(&self, client: &Connection) {
        let bus = block_on(zbus::fdo::DBusProxy::new(client.inner())).unwrap();
        wait("its name", || {
            let name = SYSTEM_BUS_NAME.try_into().unwrap();
            block_on(bus.name_has_owner(name)).unwrap().then_some(())
        });
    }

    pub fn client(&self) -> Connection {
        connect(&self.session.address)
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.runtime.path().join("log")).unwrap()
    }

    /// Wait until the daemon sleeps, and see that it does so for that long, whatever
    /// `happens` ten times a second. It has a second thread that takes a moment to
    /// settle after each wake-up.
    pub fn is_quiet(&mut self, long: Duration, mut happens: impl FnMut()) {
        let process = self.daemon().id();
        let mut watch = |long: Duration| {
            let (began, before) = (Instant::now(), sleeps(process));
            while began.elapsed() < long {
                std::thread::sleep(Duration::from_millis(100));
                happens();
                let woke = sleeps(process) - before;
                if woke > 0 {
                    return Err((began.elapsed(), woke));
                }
            }
            Ok(())
        };
        wait("it to sleep", || watch(Duration::from_millis(900)).ok());
        assert_eq!(watch(long), Ok(()), "it woke");
    }

    pub fn daemon(&mut self) -> &mut Child {
        self.daemon.as_mut().unwrap()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if std::thread::panicking() && self.daemon.is_some() {
            let log = self.log();
            let from = log.len().saturating_sub(6000);
            eprintln!("--- its log\n{}", log.get(from..).unwrap_or(&log));
        }
        if let Some(daemon) = &mut self.daemon {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
    }
}

/// How often the threads of a process have gone to sleep.
pub fn sleeps(process: u32) -> u64 {
    let threads = std::fs::read_dir(format!("/proc/{process}/task")).unwrap();
    threads
        .filter_map(|thread| {
            let status = std::fs::read_to_string(thread.ok()?.path().join("status")).ok()?;
            let sleeps = status
                .lines()
                .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"));
            sleeps?.trim().parse::<u64>().ok()
        })
        .sum()
}

pub fn connect(address: &str) -> Connection {
    icedtea_bus::connect(zbus::connection::Builder::address(address)).unwrap()
}

/// Run the daemon in this process, on the buses of a world. For a file with one
/// test, which does this first.
pub fn run_here(world: &World, options: icedtea_system::daemon::Options) -> Connection {
    private_bus::point_session_bus_at(&world.session.address);
    // SAFETY (icedtea unsafe exception (c)): no other thread yet; see above.
    unsafe {
        std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", world.system());
        std::env::set_var("XDG_RUNTIME_DIR", world.runtime.path());
        std::env::remove_var("PULSE_SERVER");
        std::env::remove_var("PULSE_RUNTIME_PATH");
    }
    std::thread::spawn(move || async_io::block_on(Box::pin(icedtea_system::daemon::run(options))));
    let client = world.client();
    world.wait_for_name(&client);
    client
}

/// Look until there is something to see.
pub fn wait<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(seen) = look() {
            return seen;
        }
        assert!(start.elapsed() < LONG, "waited in vain for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The states that a domain publishes, from now on.
pub fn changes<T>(client: &Connection, iface: &'static str) -> mpsc::Receiver<T>
where
    T: serde::de::DeserializeOwned + zbus::Type + Send + 'static,
{
    signals(client, iface, "Changed")
}

pub fn signals<T>(
    client: &Connection,
    iface: &'static str,
    member: &'static str,
) -> mpsc::Receiver<T>
where
    T: serde::de::DeserializeOwned + zbus::Type + Send + 'static,
{
    let rule = zbus::MatchRule::builder()
        .msg_type(Type::Signal)
        .path(SYSTEM_PATH)
        .interface(iface)
        .member(member)
        .build()
        .unwrap();
    let messages = MessageIterator::for_match_rule(rule, client, NonZeroUsize::new(1024)).unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for message in messages.flatten() {
            if sender.send(message.body().deserialize().unwrap()).is_err() {
                return;
            }
        }
    });
    receiver
}

/// What a refusal says to the user.
pub fn words<T: std::fmt::Debug>(answer: zbus::Result<T>) -> String {
    let err = answer.expect_err("a refusal");
    let (_, why) = answered(&err).unwrap_or_else(|| panic!("{err:?}"));
    why.unwrap_or_default().to_owned()
}

/// The contract's error in a refusal.
pub fn error<T: std::fmt::Debug>(answer: zbus::Result<T>) -> SystemError {
    let err = answer.expect_err("a refusal");
    let (name, _) = answered(&err).unwrap_or_else(|| panic!("{err:?}"));
    SystemError::from_name(&name).unwrap_or_else(|| panic!("{name}"))
}

type Properties = BTreeMap<String, OwnedVariant>;
type Interfaces = BTreeMap<String, Properties>;

pub fn properties(of: &[(&str, Variant<'_>)]) -> Properties {
    of.iter()
        .map(|(name, value)| ((*name).to_owned(), value.try_to_owned().unwrap()))
        .collect()
}

pub fn path(path: &str) -> Variant<'_> {
    Variant::from(ObjectPath::try_from(path).unwrap())
}

/// What a mock says to a call that its tree doesn't answer.
pub enum Reply {
    /// Nothing, but that it is done.
    Done,
    Path(String),
    Paths(Vec<String>),
    Two(String, String),
    /// And a dictionary with nothing in it.
    TwoAnd(String, String),
    Names(HashMap<String, String>),
    Settings(HashMap<String, HashMap<String, OwnedVariant>>),
    Error(&'static str, String),
    /// Never.
    Hang,
}

type Script = Box<dyn Fn(&Stage, &str, &str, &Message) -> Reply + Send>;

/// What a mock's service has.
#[derive(Clone)]
pub struct Stage {
    pub conn: Connection,
    objects: Arc<Mutex<BTreeMap<String, Interfaces>>>,
    calls: Arc<Mutex<Vec<Message>>>,
    /// How long it takes to say what there is.
    slow: Arc<Mutex<Duration>>,
    /// The objects that do something, which ends when they lose their power.
    pub at_work: Arc<Mutex<HashSet<String>>>,
}

/// A service on the system bus: a tree of objects with their properties, and a
/// script for its methods.
pub struct Mock {
    pub stage: Stage,
    name: &'static str,
}

impl std::ops::Deref for Mock {
    type Target = Stage;
    fn deref(&self) -> &Stage {
        &self.stage
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        let _ = self.stage.conn.clone().close();
    }
}

impl Mock {
    /// Without its name yet: first it is given its objects.
    pub fn new(
        address: &str,
        name: &'static str,
        script: impl Fn(&Stage, &str, &str, &Message) -> Reply + Send + 'static,
    ) -> Self {
        let conn = connect(address);
        let stage = Stage {
            conn: conn.clone(),
            objects: Arc::default(),
            calls: Arc::default(),
            slow: Arc::default(),
            at_work: Arc::default(),
        };
        let messages = MessageIterator::from(&conn);
        let actor = stage.clone();
        let script: Script = Box::new(script);
        std::thread::spawn(move || {
            for message in messages.flatten() {
                if message.message_type() == Type::MethodCall {
                    actor.calls.lock().unwrap().push(message.clone());
                    actor.answer(&message, &script);
                }
            }
        });
        Mock { stage, name }
    }

    pub fn appear(&self) {
        self.stage.conn.request_name(self.name).unwrap();
    }

    pub fn vanish(&self) {
        self.stage.conn.release_name(self.name).unwrap();
        self.stage.at_work.lock().unwrap().clear();
    }
}

impl Stage {
    pub fn reply<B>(&self, call: &Header<'_>, body: &B) -> zbus::Result<()>
    where
        B: serde::Serialize + zbus::DynamicType,
    {
        block_on(self.conn.inner().reply(call, body))
    }

    pub fn refuse(&self, call: &Header<'_>, name: &str, text: &str) -> zbus::Result<()> {
        block_on(self.conn.inner().reply_error(call, name, &(text,)))
    }

    fn answer(&self, call: &Message, script: &Script) {
        let header = call.header();
        let path = header.path().unwrap().as_str().to_owned();
        let member = header.member().unwrap().as_str().to_owned();
        let body = call.body();
        let sent = match member.as_str() {
            "GetManagedObjects" => {
                let objects = self.objects.lock().unwrap();
                let all: HashMap<OwnedObjectPath, &Interfaces> = objects
                    .iter()
                    .map(|(path, ifaces)| (path.as_str().try_into().unwrap(), ifaces))
                    .collect();
                let slow = *self.slow.lock().unwrap();
                if !slow.is_zero() {
                    // What it was when it was asked.
                    let reply = Message::method_return(&header).build(&(all,)).unwrap();
                    let conn = self.conn.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(slow);
                        let _ = conn.send(&reply);
                    });
                    return;
                }
                self.reply(&header, &(all,))
            }
            "GetAll" => {
                let iface: String = body.deserialize().unwrap();
                let objects = self.objects.lock().unwrap();
                match objects.get(&path).and_then(|i| i.get(&iface)) {
                    Some(properties) => self.reply(&header, &(properties,)),
                    None => self.refuse(
                        &header,
                        "org.freedesktop.DBus.Error.UnknownObject",
                        "no such object",
                    ),
                }
            }
            "Set" => {
                let (iface, name, value): (String, String, OwnedVariant) =
                    body.deserialize().unwrap();
                self.reply(&header, &()).unwrap();
                self.set(&path, &iface, &[(&name, value.into())]);
                return;
            }
            _ => match script(self, &path, &member, call) {
                Reply::Done => self.reply(&header, &()),
                Reply::Path(path) => self.reply(&header, &(ObjectPath::try_from(path).unwrap(),)),
                Reply::Paths(paths) => {
                    let paths: Vec<OwnedObjectPath> = paths
                        .iter()
                        .map(|p| p.as_str().try_into().unwrap())
                        .collect();
                    self.reply(&header, &(paths,))
                }
                Reply::Two(a, b) => self.reply(
                    &header,
                    &(
                        ObjectPath::try_from(a).unwrap(),
                        ObjectPath::try_from(b).unwrap(),
                    ),
                ),
                Reply::TwoAnd(a, b) => self.reply(
                    &header,
                    &(
                        ObjectPath::try_from(a).unwrap(),
                        ObjectPath::try_from(b).unwrap(),
                        HashMap::<String, OwnedVariant>::new(),
                    ),
                ),
                Reply::Names(names) => self.reply(&header, &(names,)),
                Reply::Settings(settings) => self.reply(&header, &(settings,)),
                Reply::Error(name, text) => self.refuse(&header, name, &text),
                Reply::Hang => return,
            },
        };
        // The test may be over.
        let _ = sent;
    }

    pub fn be_slow(&self, by: Duration) {
        *self.slow.lock().unwrap() = by;
    }

    pub fn has(&self, path: &str) -> bool {
        self.objects.lock().unwrap().contains_key(path)
    }

    pub fn get(&self, path: &str, iface: &str, name: &str) -> Option<OwnedVariant> {
        let objects = self.objects.lock().unwrap();
        let value = objects.get(path)?.get(iface)?.get(name)?;
        Some(value.try_clone().unwrap())
    }

    pub fn is(&self, path: &str, iface: &str, name: &str) -> bool {
        self.get(path, iface, name)
            .is_some_and(|value| bool::try_from(value).unwrap())
    }

    /// Put an object there without a word.
    pub fn put(&self, path: &str, iface: &str, of: &[(&str, Variant<'_>)]) {
        let mut objects = self.objects.lock().unwrap();
        let ifaces = objects.entry(path.to_owned()).or_default();
        ifaces.insert(iface.to_owned(), properties(of));
    }

    /// Change a property without a word.
    pub fn put_value(&self, path: &str, iface: &str, name: &str, value: Variant<'_>) {
        let mut objects = self.objects.lock().unwrap();
        let kept = objects.get_mut(path).unwrap().get_mut(iface).unwrap();
        kept.insert(name.to_owned(), value.try_to_owned().unwrap());
    }

    /// Give an object that is there another interface.
    pub fn put_more(&self, path: &str, iface: &str, of: BTreeMap<String, OwnedVariant>) {
        let mut objects = self.objects.lock().unwrap();
        objects
            .entry(path.to_owned())
            .or_default()
            .insert(iface.to_owned(), of);
    }

    /// Put an object there and tell, as an object manager does.
    pub fn add(&self, path: &str, iface: &str, of: &[(&str, Variant<'_>)]) {
        self.put(path, iface, of);
        let added = BTreeMap::from([(iface.to_owned(), properties(of))]);
        let body = (ObjectPath::try_from(path).unwrap(), added);
        self.manager("InterfacesAdded", &body);
    }

    pub fn remove(&self, path: &str) {
        let Some(object) = self.objects.lock().unwrap().remove(path) else {
            return;
        };
        let ifaces: Vec<String> = object.into_keys().collect();
        let body = (ObjectPath::try_from(path).unwrap(), ifaces);
        self.manager("InterfacesRemoved", &body);
    }

    fn manager<B: serde::Serialize + zbus::DynamicType>(&self, member: &str, body: &B) {
        // The subscription is not for a path.
        self.emit("/", "org.freedesktop.DBus.ObjectManager", member, body);
    }

    pub fn emit<B: serde::Serialize + zbus::DynamicType>(
        &self,
        path: &str,
        iface: &str,
        member: &str,
        body: &B,
    ) {
        let _ = self
            .conn
            .emit_signal(None::<&str>, path, iface, member, body);
    }

    /// Change properties, and tell.
    pub fn set(&self, path: &str, iface: &str, of: &[(&str, Variant<'_>)]) {
        let new = properties(of);
        if new
            .get("Powered")
            .is_some_and(|on| **on == Variant::Bool(false))
        {
            self.at_work.lock().unwrap().remove(path);
        }
        {
            let mut objects = self.objects.lock().unwrap();
            let Some(kept) = objects.get_mut(path).and_then(|i| i.get_mut(iface)) else {
                return;
            };
            for (name, value) in &new {
                kept.insert(name.clone(), value.try_clone().unwrap());
            }
        }
        self.emit(
            path,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(iface, new, Vec::<String>::new()),
        );
    }

    /// The calls of a method so far.
    pub fn called(&self, member: &str) -> Vec<Message> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.header().member().unwrap().as_str() == member)
            .cloned()
            .collect()
    }

    pub fn wait_for(&self, member: &str) -> Message {
        wait(member, || self.called(member).pop())
    }
}
