//! A system service as it is now: a mirror of the objects and properties of it
//! that we look at, kept up by its signals.
//!
//! NetworkManager, BlueZ, UPower and power-profiles-daemon all differ only in
//! what a [`Spec`] says. Each is asked for everything once, when it appears on
//! the bus, and never again: from then on it tells what changes. Subscribed
//! before it is asked, and applied in the order of the bus, the signals end at
//! what is, whatever they overtook.
//!
//! The connection's messages are taken off it by [`Upstream::run`] at all times,
//! also while a call is waiting. Left there, they would hold up the replies.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};

use async_io::Timer;
use event_listener::Event;
use futures_util::StreamExt as _;
use icedtea_contract::system::SystemError;
use zbus::message::{Flags, Message, Type};
use zbus::{Connection, MatchRule, MessageStream};
use zbus::{DynamicType, ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

use crate::fail::{Fail, fail, from_upstream};
use crate::task::{Flag, next_pause, or, within};

const BUS: &str = "org.freedesktop.DBus";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const OBJECTS: &str = "org.freedesktop.DBus.ObjectManager";

/// How long a call that only asks may take.
pub const ASK: Duration = Duration::from_secs(10);
/// The longest pause before a service that doesn't answer is asked again.
pub const LONGEST_PAUSE: Duration = Duration::from_secs(300);
/// The most messages that wait to be looked at. With more, everything is asked
/// for again instead.
const MAX_WAITING: usize = 4096;
/// The most objects that are followed.
const MAX_OBJECTS: usize = 2048;
/// Where there were more, and some went, everything is asked for again; but not
/// sooner than this after the last time, however they come and go.
const AGAIN: Duration = Duration::from_secs(10);

/// How to find a service's objects.
pub enum Layout {
    /// It has an object manager here.
    Managed(&'static str),
    /// These are always there, and a list method and two signals tell of more
    /// of the last interface in [`Spec::watched`].
    Listed {
        fixed: &'static [(&'static str, &'static str)],
        list: Option<(&'static str, &'static str, &'static str)>,
        added: &'static str,
        removed: &'static str,
    },
}

pub struct Spec {
    pub name: &'static str,
    pub layout: Layout,
    /// The interfaces that are followed, and the properties of each. Nothing
    /// else is subscribed to or kept.
    pub watched: &'static [(&'static str, &'static [&'static str])],
    /// More signals, by interface and member, for the owner of this.
    pub signals: &'static [(&'static str, &'static str)],
    /// Have the bus start it, once, if it is not there.
    pub start: bool,
}

type Properties = BTreeMap<&'static str, OwnedVariant>;
type Interfaces = BTreeMap<&'static str, Properties>;

/// The objects of a service, by path.
#[derive(Default)]
pub struct Mirror {
    objects: BTreeMap<String, Interfaces>,
    /// There are more than fit.
    more: bool,
}

impl Mirror {
    pub fn paths(&self, iface: &str) -> impl Iterator<Item = &str> {
        self.objects
            .iter()
            .filter(move |(_, ifaces)| ifaces.contains_key(iface))
            .map(|(path, _)| path.as_str())
    }

    pub fn has(&self, path: &str, iface: &str) -> bool {
        self.objects
            .get(path)
            .is_some_and(|i| i.contains_key(iface))
    }

    pub fn get<'a, T>(&'a self, path: &str, iface: &str, property: &str) -> Option<T>
    where
        T: TryFrom<&'a Variant<'a>>,
        <T as TryFrom<&'a Variant<'a>>>::Error: Into<zbus::Error>,
    {
        let value = self.objects.get(path)?.get(iface)?.get(property)?;
        value.downcast_ref::<T>().ok()
    }

    pub fn text(&self, path: &str, iface: &str, property: &str) -> &str {
        self.get::<&str>(path, iface, property).unwrap_or_default()
    }

    /// An object that a property names; none for `/`, which stands for that.
    pub fn object(&self, path: &str, iface: &str, property: &str) -> Option<String> {
        self.get::<&ObjectPath<'_>>(path, iface, property)
            .map(|p| p.to_string())
            .filter(|p| p != "/")
    }

    /// The objects that a property names; `None` if it is not known.
    pub fn objects(&self, path: &str, iface: &str, property: &str) -> Option<Vec<String>> {
        let value = self.objects.get(path)?.get(iface)?.get(property)?;
        let all: Vec<OwnedObjectPath> = value.try_clone().ok()?.try_into().ok()?;
        Some(all.iter().map(ToString::to_string).collect())
    }

    /// Whether all that there is did fit.
    pub fn is_whole(&self) -> bool {
        !self.more
    }

    pub fn bytes(&self, path: &str, iface: &str, property: &str) -> Vec<u8> {
        let Some(value) = self
            .objects
            .get(path)
            .and_then(|i| i.get(iface))
            .and_then(|p| p.get(property))
        else {
            return Vec::new();
        };
        bytes(value)
    }

    fn put(
        &mut self,
        spec: &Spec,
        path: &str,
        iface: &str,
        properties: HashMap<String, OwnedVariant>,
        fresh: bool,
    ) {
        let Some((iface, names)) = spec.watched.iter().find(|(name, _)| *name == iface) else {
            return;
        };
        if fresh {
            if self.objects.len() >= MAX_OBJECTS && !self.objects.contains_key(path) {
                self.more = true;
                return;
            }
            self.objects
                .entry(path.to_owned())
                .or_default()
                .insert(iface, Properties::new());
        }
        // Changes to one that is not there tell nothing: it comes with them.
        let Some(kept) = self.objects.get_mut(path).and_then(|i| i.get_mut(iface)) else {
            return;
        };
        for (name, value) in properties {
            if let Some(name) = names.iter().find(|known| **known == name) {
                kept.insert(name, value);
            }
        }
    }

    /// Whether some that did not fit would now.
    fn has_room_for_more(&self) -> bool {
        self.more && self.objects.len() < MAX_OBJECTS
    }

    fn forget(&mut self, path: &str, ifaces: &[String]) {
        if let Some(object) = self.objects.get_mut(path) {
            object.retain(|iface, _| !ifaces.iter().any(|gone| gone == iface));
            if object.is_empty() {
                self.objects.remove(path);
            }
        }
    }
}

/// An array of bytes, whatever else a value may be.
pub fn bytes(value: &Variant<'_>) -> Vec<u8> {
    let Variant::Array(array) = value else {
        return Vec::new();
    };
    array.iter().filter_map(|b| u8::try_from(b).ok()).collect()
}

/// What happened, for those to whom it matters even if it is undone a moment
/// later, when nothing can be seen of it in the mirror.
pub enum Heard<'a> {
    /// The service went, or does not answer: what it did for us, it may have ended.
    Lost,
    /// It said this: the object's path, the member, the message.
    Signal(&'a str, &'a str, &'a Message),
}

type Hear = Box<dyn Fn(&Heard<'_>)>;

pub struct Upstream {
    conn: Connection,
    pub spec: &'static Spec,
    pub mirror: RefCell<Mirror>,
    /// Whether the mirror is of the service that is there now.
    ready: Cell<bool>,
    /// Whether something was missed since: everything is to be asked for again.
    stale: Cell<bool>,
    owner: RefCell<Option<String>>,
    /// The bus said that it has another owner, which waits to be looked at.
    moved: Event,
    /// That owner, empty for nobody. It is known even if the signal didn't fit.
    newest: RefCell<Option<String>>,
    changed: Event,
    /// Raised with each change.
    dirty: Vec<Rc<Flag>>,
    hear: Hear,
}

impl Upstream {
    pub fn new(
        conn: &Connection,
        spec: &'static Spec,
        dirty: Vec<Rc<Flag>>,
        hear: Hear,
    ) -> Rc<Self> {
        Rc::new(Upstream {
            conn: conn.clone(),
            spec,
            mirror: RefCell::default(),
            ready: Cell::new(false),
            stale: Cell::new(false),
            owner: RefCell::default(),
            moved: Event::new(),
            newest: RefCell::default(),
            changed: Event::new(),
            dirty,
            hear,
        })
    }

    /// The service's own name on the bus, if it is there.
    pub fn owner(&self) -> Option<String> {
        self.owner.borrow().clone()
    }

    /// Whether the service is there, and has told all.
    pub fn ready(&self) -> bool {
        self.ready.get()
    }

    /// Follow the service until the bus is gone.
    pub async fn run(&self) {
        let (waiting, messages) = async_channel::bounded(MAX_WAITING);
        let mut stream = MessageStream::from(&self.conn);
        let pump = async {
            while let Some(Ok(msg)) = stream.next().await {
                if msg.message_type() != Type::Signal {
                    continue;
                }
                let new = self.new_owner(&msg);
                let moved = new.is_some();
                if moved {
                    *self.newest.borrow_mut() = new;
                }
                if waiting.try_send(msg).is_err() {
                    self.stale.set(true);
                }
                if moved {
                    self.moved.notify(usize::MAX);
                }
            }
        };
        or(pump, self.follow(&messages)).await;
        self.lost();
        *self.owner.borrow_mut() = None;
    }

    async fn follow(&self, messages: &async_channel::Receiver<Message>) {
        if let Err(err) = self.subscribe().await {
            tracing::warn!(service = self.spec.name, %err, "cannot watch for the service");
            return std::future::pending().await;
        }
        let mut pause = Duration::ZERO;
        let mut asked = Instant::now();
        loop {
            if self.stale.get() {
                self.catch_up(messages);
            }
            let owned = self.owner.borrow().is_some();
            if owned && (!self.ready.get() || self.stale.get()) {
                self.stale.set(false);
                asked = Instant::now();
                let moved = self.moved.listen();
                let load = within(ASK, self.load());
                let said = or(async { Some(load.await) }, async {
                    moved.await;
                    None
                });
                let Some(said) = said.await else {
                    // Whom we ask is gone. The answer would not come.
                    self.ready.set(false);
                    while let Ok(msg) = messages.try_recv() {
                        self.apply(&msg);
                    }
                    continue;
                };
                match said {
                    Some(Ok(())) => {
                        pause = Duration::ZERO;
                        self.ready.set(true);
                        self.tell();
                    }
                    said => {
                        // It may have gone in the meantime, which is no trouble.
                        let err = said.map_or("no answer".to_owned(), |r| {
                            r.err().map(|e| e.to_string()).unwrap_or_default()
                        });
                        tracing::debug!(service = self.spec.name, err, "it does not say what is");
                        self.lost();
                        if pause.is_zero() {
                            tracing::warn!(service = self.spec.name, "it does not answer");
                        }
                        pause = next_pause(pause, LONGEST_PAUSE);
                        // Until it is another one, or it has had some time.
                        let before = self.owner.borrow().clone();
                        within(pause, async {
                            while *self.owner.borrow() == before {
                                let Ok(msg) = messages.recv().await else {
                                    return std::future::pending().await;
                                };
                                self.apply(&msg);
                            }
                        })
                        .await;
                        if *self.owner.borrow() != before {
                            pause = Duration::ZERO;
                        }
                    }
                }
                continue;
            }
            let room = self.mirror.borrow().has_room_for_more();
            let again = async {
                if !room {
                    std::future::pending::<()>().await;
                }
                Timer::at(asked + AGAIN).await;
                None
            };
            // In this order, as there may always be a message.
            let Some(msg) = or(again, async { Some(messages.recv().await) }).await else {
                self.stale.set(true);
                continue;
            };
            let Ok(msg) = msg else {
                return;
            };
            if self.apply(&msg) {
                self.tell();
            }
        }
    }

    /// After signals were missed: what waits is old, and one of those that did
    /// not fit may have told of another owner.
    fn catch_up(&self, messages: &async_channel::Receiver<Message>) {
        while let Ok(msg) = messages.try_recv() {
            self.apply(&msg);
        }
        let Some(newest) = self.newest.borrow().clone() else {
            return;
        };
        let newest = (!newest.is_empty()).then_some(newest);
        if *self.owner.borrow() != newest {
            *self.owner.borrow_mut() = newest;
            self.lost();
        }
    }

    fn lost(&self) {
        *self.mirror.borrow_mut() = Mirror::default();
        self.ready.set(false);
        (self.hear)(&Heard::Lost);
        self.tell();
    }

    fn tell(&self) {
        for flag in &self.dirty {
            flag.raise();
        }
        self.changed.notify(usize::MAX);
    }

    async fn subscribe(&self) -> zbus::Result<()> {
        let bus = zbus::fdo::DBusProxy::new(&self.conn).await?;
        let from = |iface, member| {
            MatchRule::builder()
                .msg_type(Type::Signal)
                .sender(self.spec.name)
                .interface(iface)
                .member(member)
        };
        let mut rules = vec![
            MatchRule::builder()
                .msg_type(Type::Signal)
                .sender(BUS)
                .interface(BUS)
                .member("NameOwnerChanged")
                .arg(0, self.spec.name)
                .build()?,
        ];
        for (iface, _) in self.spec.watched {
            rules.push(
                from(PROPERTIES, "PropertiesChanged")
                    .arg(0, *iface)
                    .build()?,
            );
        }
        match &self.spec.layout {
            Layout::Managed(_) => {
                for member in ["InterfacesAdded", "InterfacesRemoved"] {
                    rules.push(from(OBJECTS, member).build()?);
                }
            }
            Layout::Listed {
                list: Some((_, iface, _)),
                added,
                removed,
                ..
            } => {
                for member in [added, removed] {
                    rules.push(from(iface, member).build()?);
                }
            }
            Layout::Listed { list: None, .. } => {}
        }
        for (iface, member) in self.spec.signals {
            rules.push(from(iface, member).build()?);
        }
        for rule in rules {
            bus.add_match_rule(rule).await?;
        }
        let name = zbus::names::BusName::try_from(self.spec.name)?;
        match bus.get_name_owner(name).await {
            Ok(owner) => *self.owner.borrow_mut() = Some(owner.to_string()),
            Err(zbus::fdo::Error::NameHasNoOwner(_)) if self.spec.start => {
                // Whether it could, the bus tells with `NameOwnerChanged`.
                let start = Message::method_call("/org/freedesktop/DBus", "StartServiceByName")
                    .destination(BUS)
                    .interface(BUS)
                    .with_flags(Flags::NO_REPLY_EXPECTED)
                    .build(&(self.spec.name, 0u32))?;
                self.conn.send(&start).await?;
            }
            Err(zbus::fdo::Error::NameHasNoOwner(_)) => {}
            Err(err) => return Err(err.into()),
        }
        Ok(())
    }

    /// Ask for everything.
    async fn load(&self) -> zbus::Result<()> {
        let mut mirror = Mirror::default();
        match &self.spec.layout {
            Layout::Managed(root) => {
                type Managed =
                    HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedVariant>>>;
                let reply = self.send(root, OBJECTS, "GetManagedObjects", &()).await?;
                for (path, ifaces) in reply.body().deserialize::<Managed>()? {
                    for (iface, properties) in ifaces {
                        mirror.put(self.spec, &path, &iface, properties, true);
                    }
                }
            }
            Layout::Listed { fixed, list, .. } => {
                for (path, iface) in *fixed {
                    let properties = self.all(path, iface).await?;
                    mirror.put(self.spec, path, iface, properties, true);
                }
                if let Some((path, iface, member)) = list {
                    let reply = self.send(path, iface, member, &()).await?;
                    let of = self.listed();
                    for path in reply.body().deserialize::<Vec<OwnedObjectPath>>()? {
                        // One that has gone since is not a failure.
                        if let Ok(properties) = self.all(&path, of).await {
                            mirror.put(self.spec, &path, of, properties, true);
                        }
                    }
                }
            }
        }
        *self.mirror.borrow_mut() = mirror;
        Ok(())
    }

    fn listed(&self) -> &'static str {
        self.spec.watched.last().map_or("", |(iface, _)| iface)
    }

    async fn all(&self, path: &str, iface: &str) -> zbus::Result<HashMap<String, OwnedVariant>> {
        let reply = self.send(path, PROPERTIES, "GetAll", &(iface,)).await?;
        reply.body().deserialize()
    }

    /// Who has the service's name now, if that is what a message tells: empty
    /// for nobody.
    fn new_owner(&self, msg: &Message) -> Option<String> {
        let header = msg.header();
        if header.sender()?.as_str() != BUS || header.member()?.as_str() != "NameOwnerChanged" {
            return None;
        }
        let body = msg.body();
        let (name, _, new) = body.deserialize::<(&str, &str, &str)>().ok()?;
        (name == self.spec.name).then(|| new.to_owned())
    }

    /// Whether anything that is known may be different now.
    fn apply(&self, msg: &Message) -> bool {
        let header = msg.header();
        let (Some(sender), Some(iface), Some(member), Some(path)) = (
            header.sender(),
            header.interface(),
            header.member(),
            header.path(),
        ) else {
            return false;
        };
        let (iface, member, path) = (iface.as_str(), member.as_str(), path.as_str());
        let body = msg.body();
        if let Some(new) = self.new_owner(msg) {
            tracing::debug!(
                service = self.spec.name,
                there = !new.is_empty(),
                "it changed"
            );
            *self.owner.borrow_mut() = (!new.is_empty()).then_some(new);
            self.lost();
            return false;
        }
        // The other services' signals come over the same connection.
        if self.owner.borrow().as_deref() != Some(sender.as_str()) {
            return false;
        }
        let mut mirror = self.mirror.borrow_mut();
        match (iface, member) {
            (PROPERTIES, "PropertiesChanged") => {
                type Changed = (String, HashMap<String, OwnedVariant>, Vec<String>);
                let Ok((iface, changed, _)) = body.deserialize::<Changed>() else {
                    return false;
                };
                mirror.put(self.spec, path, &iface, changed, false);
                drop(mirror);
                (self.hear)(&Heard::Signal(path, member, msg));
                return true;
            }
            (OBJECTS, "InterfacesAdded") => {
                type Added = (
                    OwnedObjectPath,
                    HashMap<String, HashMap<String, OwnedVariant>>,
                );
                let Ok((path, ifaces)) = body.deserialize::<Added>() else {
                    return false;
                };
                for (iface, properties) in ifaces {
                    mirror.put(self.spec, &path, &iface, properties, true);
                }
                return true;
            }
            (OBJECTS, "InterfacesRemoved") => {
                let Ok((path, ifaces)) = body.deserialize::<(OwnedObjectPath, Vec<String>)>()
                else {
                    return false;
                };
                mirror.forget(&path, &ifaces);
                drop(mirror);
                (self.hear)(&Heard::Signal(&path, member, msg));
                return true;
            }
            _ => {}
        }
        if let Layout::Listed { added, removed, .. } = &self.spec.layout {
            if member == *removed {
                if let Ok(path) = body.deserialize::<OwnedObjectPath>() {
                    mirror.objects.remove(path.as_str());
                }
                return true;
            }
            if member == *added {
                // Rare, and it says no more than the path: ask for all again.
                self.stale.set(true);
                return false;
            }
        }
        drop(mirror);
        (self.hear)(&Heard::Signal(path, member, msg));
        true
    }

    async fn send<B>(
        &self,
        path: &str,
        iface: &str,
        member: &str,
        body: &B,
    ) -> zbus::Result<Message>
    where
        B: serde_body::Body,
    {
        // By its own name: the bus would start a service for a call to the
        // well-known one, and the answer is to be from the one we follow.
        let owner = self.owner.borrow().clone();
        self.conn
            .call_method(owner.as_deref(), path, Some(iface), member, body)
            .await
    }

    /// Call the service, for `limit` at most.
    pub async fn call<B>(
        &self,
        (path, iface, member): (&str, &str, &str),
        body: &B,
        limit: Duration,
    ) -> Result<Message, Fail>
    where
        B: serde_body::Body,
    {
        self.call_with(path, iface, member, body, limit, false)
            .await
    }

    /// The same for one with a secret in it.
    pub async fn call_with<B>(
        &self,
        path: &str,
        iface: &str,
        member: &str,
        body: &B,
        limit: Duration,
        secret: bool,
    ) -> Result<Message, Fail>
    where
        B: serde_body::Body,
    {
        if self.owner.borrow().is_none() {
            return Err(fail(
                SystemError::NotAvailable,
                "the service is not running",
            ));
        }
        match within(limit, self.send(path, iface, member, body)).await {
            Some(Ok(reply)) => Ok(reply),
            Some(Err(err)) => Err(from_upstream(&err, secret)),
            None => Err(fail(SystemError::TimedOut, "the service did not answer")),
        }
    }

    pub async fn set(
        &self,
        path: &str,
        iface: &str,
        property: &str,
        value: Variant<'_>,
    ) -> Result<(), Fail> {
        self.call((path, PROPERTIES, "Set"), &(iface, property, value), ASK)
            .await?;
        Ok(())
    }

    /// Wait for what is, or comes to be, for `limit` at most.
    pub async fn until<T>(
        &self,
        limit: Duration,
        mut look: impl FnMut(&Mirror) -> Option<T>,
    ) -> Option<T> {
        within(limit, async {
            loop {
                let next = self.changed.listen();
                let found = look(&self.mirror.borrow());
                if let Some(found) = found {
                    return found;
                }
                next.await;
            }
        })
        .await
    }
}

/// What can be the body of a call.
pub mod serde_body {
    use super::DynamicType;

    pub trait Body: serde::Serialize + DynamicType {}
    impl<T: serde::Serialize + DynamicType> Body for T {}
}

/// The last few of something, by key: what an object said before it went. Each
/// has a number, by which to tell it from what the same object said before.
#[derive(Default)]
pub struct Recent {
    kept: RefCell<VecDeque<(String, u32, u64)>>,
    count: Cell<u64>,
}

impl Recent {
    pub fn put(&self, key: &str, value: u32) {
        self.count.set(self.count.get() + 1);
        let mut kept = self.kept.borrow_mut();
        kept.retain(|(k, _, _)| k != key);
        if kept.len() >= 16 {
            kept.pop_front();
        }
        kept.push_back((key.to_owned(), value, self.count.get()));
    }

    /// The number of the last one.
    pub fn now(&self) -> u64 {
        self.count.get()
    }

    /// What was said after that number.
    pub fn since(&self, number: u64, key: &str) -> Option<u32> {
        let kept = self.kept.borrow();
        kept.iter()
            .find(|(k, _, n)| k == key && *n > number)
            .map(|(_, v, _)| *v)
    }
}
