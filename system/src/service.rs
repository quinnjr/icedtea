//! The four interfaces of [`SYSTEM_PATH`], and the [`Door`] between each and
//! its domain: the state goes out, the commands come in.
//!
//! The interfaces hold no logic. `GetState` answers from the last state that was
//! published, so it never waits for an upstream; a command is put in the
//! domain's queue, and its reply is the domain's.

use std::collections::HashMap;
use std::future::Future;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::sync::{Arc, Mutex, PoisonError};

use async_channel::{Receiver, Sender};
use async_io::Async;
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use icedtea_contract::system::{
    AUDIO_IFACE, AudioState, BLUETOOTH_IFACE, BluetoothState, Bound, COMMAND_LASTS, NETWORK_IFACE,
    NetworkState, POWER_IFACE, PowerState, SYSTEM_BUS_NAME, SYSTEM_PATH, SystemError, WifiSecurity,
};
use zbus::address::Address;
use zbus::address::transport::{Transport, UnixSocket};
use zbus::connection::Builder;
use zbus::message::Header;
use zbus::{Connection, interface};

use crate::audio;
use crate::bluetooth;
use crate::fail::{Fail, fail};
use crate::network;
use crate::power;
use crate::task::{or, within};

/// The most commands of a domain that wait, and that are being carried out.
const MAX_COMMANDS: usize = 32;

/// Text that is to be seen by nobody but the upstream it is for.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("(secret)")
    }
}

/// A command, who gave it, and where its answer goes.
pub struct Ask<C> {
    pub command: C,
    /// The client's own name on the bus.
    pub client: String,
    reply: Sender<Result<(), Fail>>,
}

impl<C> Ask<C> {
    /// Only the first answer counts.
    pub fn answer(&self, answer: Result<(), Fail>) {
        let _ = self.reply.try_send(answer);
    }
}

/// The interface's side of a [`Door`].
#[derive(Clone)]
struct Outside<T, C> {
    state: Arc<Mutex<T>>,
    commands: Sender<Ask<C>>,
}

impl<T: Clone, C> Outside<T, C> {
    fn state(&self) -> T {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn ask(&self, command: C, header: Option<&Header<'_>>) -> Result<(), Fail> {
        let (reply, answer) = async_channel::bounded(1);
        let client = header.and_then(|h| h.sender()).map(ToString::to_string);
        let ask = Ask {
            command,
            client: client.unwrap_or_default(),
            reply,
        };
        if self.commands.try_send(ask).is_err() {
            return Err(fail(SystemError::Busy, "too much at once"));
        }
        match within(COMMAND_LASTS, answer.recv()).await {
            Some(Ok(answer)) => answer,
            Some(Err(_)) => Err(gone()),
            None => Err(fail(SystemError::TimedOut, "it took too long")),
        }
    }
}

fn gone() -> Fail {
    fail(SystemError::NotAvailable, "the service is not running")
}

/// The domain's side.
pub struct Door<T, C> {
    state: Arc<Mutex<T>>,
    commands: Receiver<Ask<C>>,
    iface: &'static str,
    pub session: std::cell::OnceCell<Connection>,
}

impl<T, C> Door<T, C>
where
    T: Bound + Clone + Default + PartialEq + zbus::zvariant::Type + serde::Serialize,
{
    fn new(iface: &'static str) -> (Self, Outside<T, C>) {
        let (sender, commands) = async_channel::bounded(MAX_COMMANDS);
        let state = Arc::new(Mutex::new(T::default()));
        let outside = Outside {
            state: Arc::clone(&state),
            commands: sender,
        };
        let door = Door {
            state,
            commands,
            iface,
            session: std::cell::OnceCell::new(),
        };
        (door, outside)
    }

    /// The last state that was published.
    pub fn last(&self) -> T {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Tell what is now, if that is anything new.
    pub async fn publish(&self, mut state: T) {
        state.bound();
        {
            let mut last = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if *last == state {
                return;
            }
            last.clone_from(&state);
        }
        let Some(session) = self.session.get() else {
            return;
        };
        let sent = session
            .emit_signal(None::<&str>, SYSTEM_PATH, self.iface, "Changed", &(state,))
            .await;
        if let Err(err) = sent {
            tracing::warn!(iface = self.iface, %err, "could not tell of a change");
        }
    }

    pub async fn next(&self) -> Ask<C> {
        match self.commands.recv().await {
            Ok(ask) => ask,
            // The interface is there for as long as the process.
            Err(_) => std::future::pending().await,
        }
    }

    /// Carry out the commands, several at a time.
    pub async fn serve<F: Future<Output = ()>>(&self, carry_out: impl Fn(Ask<C>) -> F) {
        let mut running = FuturesUnordered::new();
        loop {
            let ask = or(async { Some(self.next().await) }, async {
                if running.next().await.is_none() {
                    std::future::pending::<()>().await;
                }
                None
            })
            .await;
            match ask {
                Some(ask) if running.len() >= MAX_COMMANDS => {
                    ask.answer(Err(fail(SystemError::Busy, "too much at once")));
                }
                Some(ask) => running.push(carry_out(ask)),
                None => {}
            }
        }
    }

    /// Without the upstream: say so to all, for ever.
    pub async fn closed(&self) {
        self.publish(T::default()).await;
        loop {
            self.next().await.answer(Err(gone()));
        }
    }
}

pub struct Audio(Outside<AudioState, audio::Command>);
pub struct Network(Outside<NetworkState, network::Command>);
pub struct Bluetooth(Outside<BluetoothState, bluetooth::Command>);
pub struct Power(Outside<PowerState, power::Command>);

#[interface(name = "org.icedtea.System.Audio")]
impl Audio {
    fn get_state(&self) -> AudioState {
        self.0.state()
    }

    async fn set_output_volume(&self, name: String, percent: u32) -> Result<(), Fail> {
        let of = audio::Target::Output(name);
        self.0.ask(audio::Command::Volume(of, percent), None).await
    }

    async fn set_output_mute(&self, name: String, mute: bool) -> Result<(), Fail> {
        let of = audio::Target::Output(name);
        self.0.ask(audio::Command::Mute(of, mute), None).await
    }

    async fn set_default_output(&self, name: String) -> Result<(), Fail> {
        let of = audio::Target::Output(name);
        self.0.ask(audio::Command::Default(of), None).await
    }

    async fn set_input_volume(&self, name: String, percent: u32) -> Result<(), Fail> {
        let of = audio::Target::Input(name);
        self.0.ask(audio::Command::Volume(of, percent), None).await
    }

    async fn set_input_mute(&self, name: String, mute: bool) -> Result<(), Fail> {
        let of = audio::Target::Input(name);
        self.0.ask(audio::Command::Mute(of, mute), None).await
    }

    async fn set_default_input(&self, name: String) -> Result<(), Fail> {
        let of = audio::Target::Input(name);
        self.0.ask(audio::Command::Default(of), None).await
    }

    async fn set_stream_volume(&self, index: u32, percent: u32) -> Result<(), Fail> {
        let of = audio::Target::Stream(index);
        self.0.ask(audio::Command::Volume(of, percent), None).await
    }

    async fn set_stream_mute(&self, index: u32, mute: bool) -> Result<(), Fail> {
        let of = audio::Target::Stream(index);
        self.0.ask(audio::Command::Mute(of, mute), None).await
    }
}

#[interface(name = "org.icedtea.System.Network")]
impl Network {
    fn get_state(&self) -> NetworkState {
        self.0.state()
    }

    async fn scan(&self) -> Result<(), Fail> {
        self.0.ask(network::Command::Scan, None).await
    }

    /// Join a network, with the passphrase if it needs one that is not saved.
    async fn connect_wifi(
        &self,
        ssid: Vec<u8>,
        security: WifiSecurity,
        passphrase: String,
    ) -> Result<(), Fail> {
        let passphrase = Secret(passphrase);
        let command = network::Command::ConnectWifi {
            ssid,
            security,
            passphrase,
        };
        self.0.ask(command, None).await
    }

    async fn activate(&self, uuid: String) -> Result<(), Fail> {
        self.0.ask(network::Command::Activate(uuid), None).await
    }

    async fn deactivate(&self, uuid: String) -> Result<(), Fail> {
        self.0.ask(network::Command::Deactivate(uuid), None).await
    }

    async fn forget(&self, uuid: String) -> Result<(), Fail> {
        self.0.ask(network::Command::Forget(uuid), None).await
    }

    async fn set_wifi_enabled(&self, on: bool) -> Result<(), Fail> {
        self.0.ask(network::Command::SetWifi(on), None).await
    }

    async fn set_networking_enabled(&self, on: bool) -> Result<(), Fail> {
        self.0.ask(network::Command::SetNetworking(on), None).await
    }
}

#[interface(name = "org.icedtea.System.Bluetooth")]
impl Bluetooth {
    fn get_state(&self) -> BluetoothState {
        self.0.state()
    }

    async fn set_powered(&self, on: bool) -> Result<(), Fail> {
        self.0.ask(bluetooth::Command::SetPowered(on), None).await
    }

    /// Search until `StopDiscovery`, until the caller leaves the bus, or for
    /// `DISCOVERY_LASTS`. Another call by the same client starts that anew.
    async fn start_discovery(&self, #[zbus(header)] header: Header<'_>) -> Result<(), Fail> {
        let command = bluetooth::Command::StartDiscovery;
        self.0.ask(command, Some(&header)).await
    }

    async fn stop_discovery(&self, #[zbus(header)] header: Header<'_>) -> Result<(), Fail> {
        let command = bluetooth::Command::StopDiscovery;
        self.0.ask(command, Some(&header)).await
    }

    async fn pair(&self, address: String, #[zbus(header)] header: Header<'_>) -> Result<(), Fail> {
        let command = bluetooth::Command::Pair(address);
        self.0.ask(command, Some(&header)).await
    }

    async fn answer_pairing(
        &self,
        id: u64,
        yes: bool,
        code: String,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), Fail> {
        let code = Secret(code);
        let command = bluetooth::Command::Answer { id, yes, code };
        self.0.ask(command, Some(&header)).await
    }

    async fn cancel_pairing(&self, #[zbus(header)] header: Header<'_>) -> Result<(), Fail> {
        let command = bluetooth::Command::CancelPairing;
        self.0.ask(command, Some(&header)).await
    }

    async fn connect(&self, address: String) -> Result<(), Fail> {
        self.0.ask(bluetooth::Command::Connect(address), None).await
    }

    async fn disconnect(&self, address: String) -> Result<(), Fail> {
        let command = bluetooth::Command::Disconnect(address);
        self.0.ask(command, None).await
    }

    async fn remove(&self, address: String) -> Result<(), Fail> {
        self.0.ask(bluetooth::Command::Remove(address), None).await
    }
}

#[interface(name = "org.icedtea.System.Power")]
impl Power {
    fn get_state(&self) -> PowerState {
        self.0.state()
    }

    async fn set_profile(&self, profile: String) -> Result<(), Fail> {
        self.0.ask(power::Command::SetProfile(profile), None).await
    }
}

/// The doors of all four domains.
pub struct Doors {
    pub audio: Door<AudioState, audio::Command>,
    pub network: Door<NetworkState, network::Command>,
    pub bluetooth: Door<BluetoothState, bluetooth::Command>,
    pub power: Door<PowerState, power::Command>,
}

/// Why the daemon can't serve.
#[derive(Debug)]
pub enum ServeError {
    /// Another one does already.
    NameTaken,
    Bus(zbus::Error),
}

impl From<zbus::Error> for ServeError {
    fn from(err: zbus::Error) -> Self {
        ServeError::Bus(err)
    }
}

/// A connection to a bus, which does nothing unless its executor is run.
///
/// The socket is opened here, as zbus would do that on a thread of the `blocking`
/// crate, which since 1.7 never ends and wakes up twice a second.
pub async fn connect(address: zbus::Result<Address>) -> zbus::Result<Builder<'static>> {
    let address = address?;
    let stream = match address.transport() {
        Transport::Unix(unix) => match unix.path() {
            UnixSocket::File(path) => Some(Async::<UnixStream>::connect(path).await?.into_inner()?),
            UnixSocket::Abstract(name) => {
                let name = SocketAddr::from_abstract_name(name.as_encoded_bytes())?;
                Some(UnixStream::connect_addr(&name)?)
            }
            _ => None,
        },
        _ => None,
    };
    let builder = match stream {
        Some(stream) => Builder::async_io_unix_stream(stream),
        None => Builder::address(address)?,
    };
    Ok(builder.internal_executor(false))
}

/// Serve on the session bus. Nothing here waits for an upstream: until one has
/// said anything, its domain is not available. The connection does nothing
/// unless its executor is run.
pub async fn serve() -> Result<(Connection, Doors), ServeError> {
    let (audio, audio_side) = Door::new(AUDIO_IFACE);
    let (network, network_side) = Door::new(NETWORK_IFACE);
    let (bluetooth, bluetooth_side) = Door::new(BLUETOOTH_IFACE);
    let (power, power_side) = Door::new(POWER_IFACE);
    // `serve_at`, so that no call is lost that comes right after the name.
    let session = connect(Address::session())
        .await?
        .serve_at(SYSTEM_PATH, Audio(audio_side))?
        .serve_at(SYSTEM_PATH, Network(network_side))?
        .serve_at(SYSTEM_PATH, Bluetooth(bluetooth_side))?
        .serve_at(SYSTEM_PATH, Power(power_side))?
        .build()
        .await?;
    let doors = Doors {
        audio,
        network,
        bluetooth,
        power,
    };
    let _ = doors.audio.session.set(session.clone());
    let _ = doors.network.session.set(session.clone());
    let _ = doors.bluetooth.session.set(session.clone());
    let _ = doors.power.session.set(session.clone());
    let flags = zbus::fdo::RequestNameFlags::DoNotQueue.into();
    let claim = session.request_name_with_flags(SYSTEM_BUS_NAME, flags);
    match or(claim, run(&session)).await {
        Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => Ok((session, doors)),
        Ok(_) | Err(zbus::Error::NameTaken) => Err(ServeError::NameTaken),
        Err(err) => Err(ServeError::Bus(err)),
    }
}

/// Do a connection's own work, on this thread. Never done.
pub async fn run<T>(conn: &Connection) -> T {
    loop {
        conn.executor().tick().await;
    }
}

/// Wait until a client has left the session bus.
pub async fn left(session: &Connection, client: &str) {
    let gone = async {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")?
            .interface("org.freedesktop.DBus")?
            .member("NameOwnerChanged")?
            .arg(0, client)?
            .arg(2, "")?
            .build();
        let mut watch = zbus::MessageStream::for_match_rule(rule, session, None).await?;
        // It may have been gone before the watch was on.
        let bus = zbus::fdo::DBusProxy::new(session).await?;
        if bus.name_has_owner(client.try_into()?).await? {
            watch.next().await;
        }
        Ok::<_, zbus::Error>(())
    };
    if let Err(err) = gone.await {
        tracing::warn!(%err, "cannot tell when a client leaves");
        std::future::pending::<()>().await;
    }
}

/// The properties of a dictionary call, by name.
pub type Dict<'a> = HashMap<&'a str, zbus::zvariant::Value<'a>>;
