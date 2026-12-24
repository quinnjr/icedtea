//! Bluetooth, by BlueZ (5.66 and later: that of Debian 12).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use async_io::Timer;
use event_listener::Event;
use futures_util::future::join;
use icedtea_contract::system::{
    BLUETOOTH_IFACE, BluetoothDevice, BluetoothState, DISCOVERY_LASTS, PAIRING_ANSWER_WITHIN,
    PairingRequest, SYSTEM_PATH, SystemError, readable,
};
use zbus::Connection;
use zbus::zvariant::{ObjectPath, Value};

use crate::daemon::PACE;
use crate::fail::{Fail, fail};
use crate::pairing::{AGENT_PATH, Agent, Question, Turn};
use crate::service::{Ask, Door, Secret, left};
use crate::task::{Flag, or, within};
use crate::upstream::{ASK, Layout, Mirror, Spec, Upstream};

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

/// The adapter that is used: one that is on, or else the first.
fn adapter(mirror: &Mirror) -> Option<String> {
    let on = |path: &&str| mirror.get::<bool>(path, ADAPTER, "Powered") == Some(true);
    let path = mirror
        .paths(ADAPTER)
        .find(on)
        .or_else(|| mirror.paths(ADAPTER).next());
    path.map(str::to_owned)
}

fn state(mirror: &Mirror, discovering: bool) -> BluetoothState {
    let Some(adapter) = adapter(mirror) else {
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
    /// The clients that search, and which of its searches each is at.
    searchers: RefCell<BTreeMap<String, u64>>,
    searches: Cell<u64>,
    searchers_changed: Event,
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
    let bluetooth = Bluetooth {
        bluez: Upstream::new(conn, &SPEC, vec![Rc::clone(&dirty)], Box::new(|_, _, _| {})),
        door,
        times,
        searchers: RefCell::default(),
        searches: Cell::new(0),
        searchers_changed: Event::new(),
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
                let discovering = !self.searchers.borrow().is_empty();
                state(&self.bluez.mirror.borrow(), discovering)
            } else {
                // Their search went with BlueZ.
                if !self.searchers.borrow().is_empty() {
                    self.end_searches();
                }
                BluetoothState::default()
            };
            self.door.publish(now).await;
            Timer::after(PACE).await;
        }
    }

    fn adapter(&self) -> Result<String, Fail> {
        adapter(&self.bluez.mirror.borrow())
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
            Command::SetPowered(on) => match self.adapter() {
                Ok(path) => {
                    self.bluez
                        .set(&path, ADAPTER, "Powered", Value::from(*on))
                        .await
                }
                Err(err) => Err(err),
            },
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

    /// Search until the client stops it or leaves, or the time is up.
    async fn search(&self, ask: &Ask<Command>) -> Result<(), Fail> {
        let adapter = self.adapter()?;
        let client = ask.client.as_str();
        let this = self.searches.get() + 1;
        self.searches.set(this);
        let first = {
            let mut searchers = self.searchers.borrow_mut();
            if searchers.len() >= MAX_SEARCHERS && !searchers.contains_key(client) {
                return Err(fail(SystemError::Busy, "too many search already"));
            }
            let first = searchers.is_empty();
            searchers.insert(client.to_owned(), this);
            first
        };
        self.searchers_changed.notify(usize::MAX);
        if first {
            let started = self
                .bluez
                .call((&adapter, ADAPTER, "StartDiscovery"), &(), ASK)
                .await;
            if let Err(err) = started
                && err.error != SystemError::Busy
            {
                self.end_searches();
                return Err(err);
            }
        }
        self.dirty.raise();
        ask.answer(Ok(()));
        let superseded = async {
            loop {
                let next = self.searchers_changed.listen();
                if self.searchers.borrow().get(client) != Some(&this) {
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

    /// There is no search any more, for nobody.
    fn end_searches(&self) {
        self.searchers.borrow_mut().clear();
        self.searchers_changed.notify(usize::MAX);
        self.dirty.raise();
    }

    /// End a client's search: any, or only this one.
    async fn end_search(&self, client: &str, this: Option<u64>) {
        {
            let mut searchers = self.searchers.borrow_mut();
            match searchers.get(client) {
                Some(at) if this.is_none_or(|this| this == *at) => searchers.remove(client),
                _ => return,
            };
            self.searchers_changed.notify(usize::MAX);
            if !searchers.is_empty() {
                return;
            }
        }
        self.dirty.raise();
        let Ok(adapter) = self.adapter() else {
            return;
        };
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
            .set(&path, DEVICE, "Trusted", Value::from(true))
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
