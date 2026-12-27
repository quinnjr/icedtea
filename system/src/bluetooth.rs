//! Bluetooth, by BlueZ (5.66 and later: that of Debian 12).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::Duration;

use async_io::Timer;
use event_listener::Event;
use futures_util::future::join;
use icedtea_contract::system::{
    BLUETOOTH_IFACE, BluetoothDevice, BluetoothState, DISCOVERY_LASTS, PAIRING_ANSWER_WITHIN,
    PairingRequest, SYSTEM_PATH, SystemError, readable,
};
use zbus::{Connection, ObjectPath, Variant};

use crate::daemon::PACE;
use crate::fail::{Fail, fail};
use crate::pairing::{AGENT_PATH, Agent, Question, Turn};
use crate::service::{Ask, Door, Secret, left};
use crate::task::{Flag, or, within};
use crate::upstream::{ASK, Heard, Layout, Mirror, Spec, Upstream};

pub const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const BATTERY: &str = "org.bluez.Battery1";
const AGENTS: (&str, &str) = ("/org/bluez", "org.bluez.AgentManager1");

static SPEC: Spec = Spec {
    name: BLUEZ,
    layout: Layout::Managed("/"),
    watched: &[
        (ADAPTER, &["Powered"]),
        (
            DEVICE,
            &[
                "Address",
                "Alias",
                "Name",
                "Icon",
                "Paired",
                "Connected",
                "Adapter",
            ],
        ),
        (BATTERY, &["Percentage"]),
    ],
    signals: &[],
    start: true,
};

/// How long a device may take to answer.
const CONNECT: Duration = Duration::from_secs(45);
/// How long pairing may take, with all its questions.
const PAIR: Duration = Duration::from_secs(150);
/// The most clients that search at once.
const MAX_SEARCHERS: usize = 8;

/// How long things may last that are up to the user.
#[derive(Debug, Clone, Copy)]
pub struct Times {
    pub answer: Duration,
    pub discovery: Duration,
}

impl Default for Times {
    fn default() -> Self {
        Times {
            answer: PAIRING_ANSWER_WITHIN,
            discovery: DISCOVERY_LASTS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    SetPowered(bool),
    StartDiscovery,
    StopDiscovery,
    Pair(String),
    Answer { id: u64, yes: bool, code: Secret },
    CancelPairing,
    Connect(String),
    Disconnect(String),
    Remove(String),
}

/// The adapter that is used: the one that searches, or one that is on, or else
/// the first.
fn adapter(mirror: &Mirror, searching: Option<&str>) -> Option<String> {
    if let Some(path) = searching
        && mirror.has(path, ADAPTER)
    {
        return Some(path.to_owned());
    }
    let on = |path: &&str| mirror.get::<bool>(path, ADAPTER, "Powered") == Some(true);
    let path = mirror
        .paths(ADAPTER)
        .find(on)
        .or_else(|| mirror.paths(ADAPTER).next());
    path.map(str::to_owned)
}

fn state(mirror: &Mirror, searching: Option<&str>) -> BluetoothState {
    let discovering = searching.is_some();
    let Some(adapter) = adapter(mirror, searching) else {
        return BluetoothState {
            available: true,
            ..BluetoothState::default()
        };
    };
    let mut devices: Vec<BluetoothDevice> = devices_of(mirror, &adapter)
        .filter_map(|path| {
            let flag = |name| mirror.get::<bool>(path, DEVICE, name).unwrap_or(false);
            let (paired, connected) = (flag("Paired"), flag("Connected"));
            // Those around that were not asked for, and those that only have a number.
            let named = !mirror.text(path, DEVICE, "Name").is_empty();
            if !(paired || connected || (discovering && named)) {
                return None;
            }
            let battery = mirror.get::<u8>(path, BATTERY, "Percentage");
            Some(BluetoothDevice {
                address: mirror.text(path, DEVICE, "Address").to_owned(),
                name: readable(mirror.text(path, DEVICE, "Alias")),
                icon: readable(mirror.text(path, DEVICE, "Icon")),
                paired,
                connected,
                has_battery: battery.is_some(),
                battery: battery.map_or(0, |p| u32::from(p).min(100)),
            })
        })
        .collect();
    devices.sort_by(|a, b| {
        let key = |d: &BluetoothDevice| (!d.paired, d.name.to_lowercase(), d.address.clone());
        key(a).cmp(&key(b))
    });
    let powered = mirror.get(&adapter, ADAPTER, "Powered").unwrap_or(false);
    BluetoothState {
        available: true,
        has_adapter: true,
        powered,
        discovering: discovering && powered,
        devices,
    }
}

fn devices_of<'a>(mirror: &'a Mirror, adapter: &'a str) -> impl Iterator<Item = &'a str> {
    mirror
        .paths(DEVICE)
        .filter(move |path| mirror.object(path, DEVICE, "Adapter").as_deref() == Some(adapter))
}

/// The search that BlueZ makes for us: one, for all clients that want it.
struct Search {
    /// Those clients, and which of its searches each is at.
    clients: RefCell<BTreeMap<String, u64>>,
    count: Cell<u64>,
    changed: Event,
    /// Held by whoever starts or stops it: BlueZ turns down the one while the
    /// other is under way.
    turn: async_lock::Mutex<()>,
    /// The adapter that was told to search, and whether it does by now.
    on: RefCell<Option<(String, bool)>>,
    dirty: Rc<Flag>,
}

impl Search {
    fn new(dirty: &Rc<Flag>) -> Rc<Self> {
        Rc::new(Search {
            clients: RefCell::default(),
            count: Cell::new(0),
            changed: Event::new(),
            turn: async_lock::Mutex::new(()),
            on: RefCell::default(),
            dirty: Rc::clone(dirty),
        })
    }

    /// The adapter that searches.
    fn adapter(&self) -> Option<String> {
        let on = self.on.borrow();
        on.as_ref()
            .filter(|(_, does)| *does)
            .map(|(path, _)| path.clone())
    }

    fn is(&self, client: &str, this: u64) -> bool {
        self.clients.borrow().get(client) == Some(&this)
    }

    /// It could not be started for this client.
    fn give_up(&self, client: &str) {
        self.clients.borrow_mut().remove(client);
        *self.on.borrow_mut() = None;
    }

    /// There is none any more, for nobody.
    fn end(&self) {
        self.clients.borrow_mut().clear();
        *self.on.borrow_mut() = None;
        self.changed.notify(usize::MAX);
        self.dirty.raise();
    }

    /// BlueZ forgets all searches of an adapter that goes, or goes off, and does
    /// not take them up again when it is back.
    fn hear(&self, what: &Heard<'_>) {
        let (path, member, msg) = match what {
            Heard::Lost => return self.end(),
            Heard::Signal(path, member, msg) => (*path, *member, msg),
        };
        if self.on.borrow().as_ref().is_none_or(|(on, _)| on != path) {
            return;
        }
        let body = msg.body();
        let over = match member {
            "PropertiesChanged" => {
                type Changed<'a> = (&'a str, HashMap<&'a str, Variant<'a>>, Vec<&'a str>);
                body.deserialize::<Changed<'_>>()
                    .is_ok_and(|(iface, new, _)| {
                        iface == ADAPTER && new.get("Powered") == Some(&Variant::Bool(false))
                    })
            }
            "InterfacesRemoved" => body
                .deserialize::<(ObjectPath<'_>, Vec<&str>)>()
                .is_ok_and(|(_, ifaces)| ifaces.contains(&ADAPTER)),
            _ => false,
        };
        if over {
            self.end();
        }
    }
}

/// The pairing that is going on.
struct Pairing {
    client: String,
    /// The number of the last question, and where its answer goes.
    open: Option<(u64, Question)>,
    /// The client doesn't want it any more.
    cancel: Rc<Event>,
}

struct Bluetooth<'a> {
    bluez: Rc<Upstream>,
    door: &'a Door<BluetoothState, Command>,
    times: Times,
    search: Rc<Search>,
    turn: Turn,
    questions: async_channel::Receiver<Question>,
    pairing: RefCell<Option<Pairing>>,
    next_question: Cell<u64>,
    dirty: Rc<Flag>,
}

pub async fn run(conn: &Connection, door: &Door<BluetoothState, Command>, times: Times) {
    let dirty = Rc::new(Flag::default());
    let (asked, questions) = async_channel::bounded(4);
    let turn = Turn::default();
    let agent = Agent::new(turn.clone(), asked);
    if let Err(err) = conn.object_server().at(AGENT_PATH, agent).await {
        tracing::warn!(%err, "no Bluetooth device can be paired");
    }
    let search = Search::new(&dirty);
    let hear = {
        let search = Rc::clone(&search);
        move |what: &Heard<'_>| search.hear(what)
    };
    let bluetooth = Bluetooth {
        bluez: Upstream::new(conn, &SPEC, vec![Rc::clone(&dirty)], Box::new(hear)),
        door,
        times,
        search,
        turn,
        questions,
        pairing: RefCell::new(None),
        next_question: Cell::new(1),
        dirty,
    };
    or(bluetooth.bluez.run(), async {
        let commands = door.serve(|ask| bluetooth.carry_out(ask));
        join(bluetooth.publish(), commands).await;
    })
    .await;
}

impl Bluetooth<'_> {
    async fn publish(&self) {
        loop {
            self.dirty.taken().await;
            let now = if self.bluez.ready() {
                let mirror = self.bluez.mirror.borrow();
                // The word of it may have been among more signals than are kept.
                if let Some(on) = self.search.adapter()
                    && mirror.get::<bool>(&on, ADAPTER, "Powered") != Some(true)
                {
                    self.search.end();
                }
                state(&mirror, self.search.adapter().as_deref())
            } else {
                BluetoothState::default()
            };
            self.door.publish(now).await;
            Timer::after(PACE).await;
        }
    }

    fn adapter(&self) -> Result<String, Fail> {
        let searching = self.search.adapter();
        adapter(&self.bluez.mirror.borrow(), searching.as_deref())
            .ok_or_else(|| fail(SystemError::NotFound, "there is no Bluetooth adapter"))
    }

    fn device(&self, address: &str) -> Result<String, Fail> {
        let adapter = self.adapter()?;
        let mirror = self.bluez.mirror.borrow();
        devices_of(&mirror, &adapter)
            .find(|path| mirror.text(path, DEVICE, "Address") == address)
            .map(str::to_owned)
            .ok_or_else(|| fail(SystemError::NotFound, "there is no such device"))
    }

    async fn carry_out(&self, ask: Ask<Command>) {
        if !self.bluez.ready() {
            ask.answer(Err(fail(SystemError::NotAvailable, "BlueZ is not running")));
            return;
        }
        let answer = match &ask.command {
            Command::SetPowered(on) => self.power(*on).await,
            Command::StartDiscovery => self.search(&ask).await,
            Command::StopDiscovery => {
                self.end_search(&ask.client, None).await;
                Ok(())
            }
            Command::Pair(address) => self.pair(&ask, address).await,
            Command::Answer { id, yes, code } => self.answer(&ask.client, *id, *yes, code),
            Command::CancelPairing => {
                if let Some(pairing) = &*self.pairing.borrow()
                    && pairing.client == ask.client
                {
                    pairing.cancel.notify(usize::MAX);
                }
                Ok(())
            }
            Command::Connect(address) => self.tell(address, "Connect", CONNECT).await,
            Command::Disconnect(address) => self.tell(address, "Disconnect", ASK).await,
            Command::Remove(address) => self.remove(address).await,
        };
        ask.answer(answer);
    }

    async fn tell(&self, address: &str, member: &str, limit: Duration) -> Result<(), Fail> {
        let path = self.device(address)?;
        self.bluez.call((&path, DEVICE, member), &(), limit).await?;
        Ok(())
    }

    async fn remove(&self, address: &str) -> Result<(), Fail> {
        let (adapter, device) = (self.adapter()?, self.device(address)?);
        let device = ObjectPath::try_from(device)
            .map_err(|_| fail(SystemError::NotFound, "there is no such device"))?;
        self.bluez
            .call((&adapter, ADAPTER, "RemoveDevice"), &(device,), ASK)
            .await?;
        Ok(())
    }

    /// Turn one adapter on, or all of them off: off is what the user sees then.
    async fn power(&self, on: bool) -> Result<(), Fail> {
        let one = self.adapter()?;
        let adapters: Vec<String> = if on {
            vec![one]
        } else {
            let mirror = self.bluez.mirror.borrow();
            mirror
                .paths(ADAPTER)
                .filter(|path| mirror.get::<bool>(path, ADAPTER, "Powered") != Some(false))
                .map(str::to_owned)
                .collect()
        };
        let mut done = Ok(());
        for path in adapters {
            let value = Variant::from(on);
            // One that can't be is no reason to leave the others.
            done = done.and(self.bluez.set(&path, ADAPTER, "Powered", value).await);
        }
        done
    }

    /// Search until the client stops it or leaves, or the time is up.
    async fn search(&self, ask: &Ask<Command>) -> Result<(), Fail> {
        self.adapter()?;
        let client = ask.client.as_str();
        let this = self.search.count.get() + 1;
        self.search.count.set(this);
        {
            let mut clients = self.search.clients.borrow_mut();
            if clients.len() >= MAX_SEARCHERS && !clients.contains_key(client) {
                return Err(fail(SystemError::Busy, "too many search already"));
            }
            clients.insert(client.to_owned(), this);
        }
        self.search.changed.notify(usize::MAX);
        self.start_search(client, this).await?;
        ask.answer(Ok(()));
        let superseded = async {
            loop {
                let next = self.search.changed.listen();
                if !self.search.is(client, this) {
                    return;
                }
                next.await;
            }
        };
        let session = self.door.session.get();
        or(superseded, async {
            within(self.times.discovery, async {
                match session {
                    Some(session) => left(session, client).await,
                    None => std::future::pending().await,
                }
            })
            .await;
        })
        .await;
        self.end_search(client, Some(this)).await;
        Ok(())
    }

    /// Have BlueZ search, if it doesn't yet.
    async fn start_search(&self, client: &str, this: u64) -> Result<(), Fail> {
        let _turn = self.search.turn.lock().await;
        match self.search.clients.borrow().get(client) {
            Some(now) if *now == this => {}
            // It asked again, and that one is at it.
            Some(_) => return Ok(()),
            None => return Err(fail(SystemError::Failed, "the search was ended")),
        }
        // Another client may have begun it.
        if self.search.on.borrow().is_some() {
            return Ok(());
        }
        let adapter = self
            .adapter()
            .inspect_err(|_| self.search.give_up(client))?;
        *self.search.on.borrow_mut() = Some((adapter.clone(), false));
        let tell = async |member| {
            let asked = self.bluez.call((&adapter, ADAPTER, member), &(), ASK).await;
            asked.map(|_| ())
        };
        let mut started = tell("StartDiscovery").await;
        if started
            .as_ref()
            .is_err_and(|e| e.error == SystemError::Busy)
        {
            // One of ours that we gave up on, which may be at its end.
            let _ = tell("StopDiscovery").await;
            started = tell("StartDiscovery").await;
        }
        // Whoever waits for its turn tries for itself.
        started.inspect_err(|_| self.search.give_up(client))?;
        match &mut *self.search.on.borrow_mut() {
            Some((_, does)) => *does = true,
            None => return Err(fail(SystemError::Failed, "the adapter went off")),
        }
        self.dirty.raise();
        Ok(())
    }

    /// End a client's search: any, or only this one.
    async fn end_search(&self, client: &str, this: Option<u64>) {
        {
            let mut clients = self.search.clients.borrow_mut();
            match clients.get(client) {
                Some(at) if this.is_none_or(|this| this == *at) => clients.remove(client),
                _ => return,
            };
        }
        self.search.changed.notify(usize::MAX);
        let _turn = self.search.turn.lock().await;
        // Another may want one by now, and has it.
        if !self.search.clients.borrow().is_empty() {
            return;
        }
        // That adapter, whichever is used by now.
        let Some((adapter, _)) = self.search.on.borrow_mut().take() else {
            return;
        };
        self.dirty.raise();
        let stopped = self
            .bluez
            .call((&adapter, ADAPTER, "StopDiscovery"), &(), ASK)
            .await;
        if let Err(err) = stopped {
            tracing::debug!(%err, "the search had ended already");
        }
    }

    /// Pair the device that the client chose. For as long as that takes, and
    /// not a moment longer, there is an agent for BlueZ to ask.
    async fn pair(&self, ask: &Ask<Command>, address: &str) -> Result<(), Fail> {
        let path = self.device(address)?;
        if self.pairing.borrow().is_some() {
            return Err(fail(SystemError::Busy, "another device is being paired"));
        }
        let cancel = Rc::new(Event::new());
        *self.pairing.borrow_mut() = Some(Pairing {
            client: ask.client.clone(),
            open: None,
            cancel: Rc::clone(&cancel),
        });
        // However it ends.
        let done = self
            .pair_with_agent(&ask.client, address, &path, &cancel)
            .await;
        // No question is put after this, so none is left for the next pairing.
        self.turn.end();
        *self.pairing.borrow_mut() = None;
        while self.questions.try_recv().is_ok() {}
        let agent = ObjectPath::from_static_str_unchecked(AGENT_PATH);
        let (manager, iface) = AGENTS;
        let _ = self
            .bluez
            .call((manager, iface, "UnregisterAgent"), &(agent,), ASK)
            .await;
        done?;
        // So that it can connect by itself from now on, as the user expects.
        self.bluez
            .set(&path, DEVICE, "Trusted", Variant::from(true))
            .await?;
        ask.answer(Ok(()));
        // Most connect with this. The pairing holds if this one doesn't.
        let _ = self
            .bluez
            .call((&path, DEVICE, "Connect"), &(), CONNECT)
            .await;
        Ok(())
    }

    async fn pair_with_agent(
        &self,
        client: &str,
        address: &str,
        path: &str,
        cancel: &Event,
    ) -> Result<(), Fail> {
        let cancelled = cancel.listen();
        self.turn
            .begin(path, &self.bluez.owner().unwrap_or_default());
        let agent = ObjectPath::from_static_str_unchecked(AGENT_PATH);
        let (manager, iface) = AGENTS;
        self.bluez
            .call(
                (manager, iface, "RegisterAgent"),
                &(agent, "KeyboardDisplay"),
                ASK,
            )
            .await?;
        let name = readable(self.bluez.mirror.borrow().text(path, DEVICE, "Alias"));
        let paired = async {
            let done = self.bluez.call((path, DEVICE, "Pair"), &(), PAIR).await;
            done.map(|_| ())
        };
        let session = self.door.session.get();
        let stopped = async {
            or(cancelled, async {
                match session {
                    Some(session) => left(session, client).await,
                    None => std::future::pending().await,
                }
            })
            .await;
            Err(fail(SystemError::Refused, "the pairing was cancelled"))
        };
        let questions = async {
            loop {
                self.put_questions(client, address, &name).await;
            }
        };
        let done = or(paired, or(stopped, questions)).await;
        let over = done
            .as_ref()
            .is_err_and(|err| matches!(err.error, SystemError::Refused | SystemError::TimedOut));
        if over {
            // Of no use if it was BlueZ that ended it.
            let _ = self
                .bluez
                .call((path, DEVICE, "CancelPairing"), &(), ASK)
                .await;
        }
        done
    }

    /// Pass one question on, and see to it that it is answered in time.
    async fn put_questions(&self, client: &str, address: &str, name: &str) {
        let Ok(mut question) = self.questions.recv().await else {
            return std::future::pending().await;
        };
        loop {
            let id = self.next_question.get();
            self.next_question.set(id + 1);
            let request = PairingRequest {
                id,
                address: address.to_owned(),
                name: name.to_owned(),
                kind: question.kind,
                code: question.code.clone(),
            };
            if let Some(pairing) = &mut *self.pairing.borrow_mut() {
                // What was open is dropped with this, which means no.
                pairing.open = Some((id, question));
            }
            if let Some(session) = self.door.session.get() {
                // To this client alone: there is a code in it.
                let sent = session
                    .emit_signal(
                        Some(client),
                        SYSTEM_PATH,
                        BLUETOOTH_IFACE,
                        "PairingRequest",
                        &(request,),
                    )
                    .await;
                if let Err(err) = sent {
                    tracing::warn!(%err, "could not ask about a pairing");
                }
            }
            match within(self.times.answer, self.questions.recv()).await {
                Some(Ok(next)) => question = next,
                Some(Err(_)) => return std::future::pending().await,
                None => break,
            }
        }
        if let Some(pairing) = &mut *self.pairing.borrow_mut() {
            pairing.open = None;
        }
    }

    fn answer(&self, client: &str, id: u64, yes: bool, code: &Secret) -> Result<(), Fail> {
        let mut pairing = self.pairing.borrow_mut();
        let open = pairing
            .as_mut()
            .filter(|pairing| pairing.client == client)
            .and_then(|pairing| pairing.open.take_if(|(open, _)| *open == id));
        match open {
            Some((_, question)) => question.answer(yes, code),
            None => Err(fail(SystemError::NotFound, "nobody asks that any more")),
        }
    }
}
