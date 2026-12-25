//! The five interfaces of [`SYSTEM_PATH`], and the [`Door`] between each and
//! its domain: the state goes out, the commands come in.
//!
//! The interfaces hold no logic. `GetState` answers from the last state that was
//! published, so it never waits for an upstream; a command is put in the
//! domain's queue, and its reply is the domain's.

use std::cell::{Cell, OnceCell};
use std::collections::HashMap;
use std::future::Future;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use async_io::Async;
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use icedtea_contract::system::{
    AUDIO_IFACE, AudioState, BLUETOOTH_IFACE, BRIGHTNESS_IFACE, BluetoothState, Bound,
    BrightnessState, COMMAND_LASTS, NETWORK_IFACE, NetworkState, POWER_IFACE, PowerState,
    SYSTEM_BUS_NAME, SYSTEM_PATH, SystemError, WifiSecurity,
};
use zbus::address::Address;
use zbus::address::transport::{Transport, UnixSocket};
use zbus::connection::Builder;
use zbus::message::Header;
use zbus::{Connection, interface};

use crate::audio;
use crate::bluetooth;
use crate::brightness;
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
    /// Whose commands are carried out: this user's.
    owner: u32,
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

    async fn ask(&self, command: C, header: &Header<'_>, session: &Connection) -> Result<(), Fail> {
        let client = header.sender().map(ToString::to_string).unwrap_or_default();
        if !may(user_of(session, &client).await, self.owner) {
            tracing::warn!(client, "a command of another user was turned down");
            return Err(fail(
                SystemError::Refused,
                "for the user of the session only",
            ));
        }
        let (reply, answer) = async_channel::bounded(1);
        let ask = Ask {
            command,
            client,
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

/// Whether a client may give commands: as with the other daemons, only one of the
/// same user, and none of whom that is not known. This keeps no program of the
/// user's out: a sandboxed one must not be given this name on the bus at all.
fn may(client: Option<u32>, owner: u32) -> bool {
    client == Some(owner)
}

async fn user_of(session: &Connection, client: &str) -> Option<u32> {
    let bus = "org.freedesktop.DBus";
    let body = (client,);
    let call = session.call_method(
        Some(bus),
        "/org/freedesktop/DBus",
        Some(bus),
        "GetConnectionUnixUser",
        &body,
    );
    let reply = within(Duration::from_secs(10), call).await?.ok()?;
    reply.body().deserialize().ok()
}

fn gone() -> Fail {
    fail(SystemError::NotAvailable, "the service is not running")
}

/// The domain's side.
pub struct Door<T, C> {
    state: Arc<Mutex<T>>,
    /// Whether the clients may not know of it: it was not told to the end.
    untold: Cell<bool>,
    commands: Receiver<Ask<C>>,
    iface: &'static str,
    pub session: OnceCell<Connection>,
}

impl<T, C> Door<T, C>
where
    T: Bound + Clone + Default + PartialEq + zbus::zvariant::Type + serde::Serialize,
{
    fn new(iface: &'static str, owner: u32) -> (Self, Outside<T, C>) {
        let (sender, commands) = async_channel::bounded(MAX_COMMANDS);
        let state = Arc::new(Mutex::new(T::default()));
        let outside = Outside {
            owner,
            state: Arc::clone(&state),
            commands: sender,
        };
        let door = Door {
            state,
            untold: Cell::new(false),
            commands,
            iface,
            session: OnceCell::new(),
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
    pub async fn publish(&self, state: T) {
        self.publish_by(state, async |state| {
            let Some(session) = self.session.get() else {
                return true;
            };
            let sent = session
                .emit_signal(None::<&str>, SYSTEM_PATH, self.iface, "Changed", &(state,))
                .await;
            if let Err(err) = &sent {
                tracing::warn!(iface = self.iface, %err, "could not tell of a change");
            }
            sent.is_ok()
        })
        .await;
    }

    /// `tell` may be dropped halfway, with all that waits for an upstream that
    /// went. Then the next state is told even if it is the same.
    async fn publish_by(&self, mut state: T, tell: impl AsyncFnOnce(T) -> bool) {
        state.bound();
        {
            let mut last = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if *last == state && !self.untold.get() {
                return;
            }
            last.clone_from(&state);
        }
        self.untold.set(true);
        if tell(state).await {
            self.untold.set(false);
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
pub struct Brightness(Outside<BrightnessState, brightness::Command>);

#[interface(name = "org.icedtea.System.Audio")]
impl Audio {
    fn get_state(&self) -> AudioState {
        self.0.state()
    }

    async fn set_output_volume(
        &self,
        name: String,
        percent: u32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let of = audio::Target::Output(name);
        self.0
            .ask(audio::Command::Volume(of, percent), &header, session)
            .await
    }

    async fn set_output_mute(
        &self,
        name: String,
        mute: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let of = audio::Target::Output(name);
        self.0
            .ask(audio::Command::Mute(of, mute), &header, session)
            .await
    }

    async fn set_default_output(
        &self,
        name: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let of = audio::Target::Output(name);
        self.0
            .ask(audio::Command::Default(of), &header, session)
            .await
    }

    async fn set_input_volume(
        &self,
        name: String,
        percent: u32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let of = audio::Target::Input(name);
        self.0
            .ask(audio::Command::Volume(of, percent), &header, session)
            .await
    }

    async fn set_input_mute(
        &self,
        name: String,
        mute: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let of = audio::Target::Input(name);
        self.0
            .ask(audio::Command::Mute(of, mute), &header, session)
            .await
    }

    async fn set_default_input(
        &self,
        name: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let of = audio::Target::Input(name);
        self.0
            .ask(audio::Command::Default(of), &header, session)
            .await
    }

    async fn set_stream_volume(
        &self,
        index: u32,
        percent: u32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let of = audio::Target::Stream(index);
        self.0
            .ask(audio::Command::Volume(of, percent), &header, session)
            .await
    }

    async fn set_stream_mute(
        &self,
        index: u32,
        mute: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let of = audio::Target::Stream(index);
        self.0
            .ask(audio::Command::Mute(of, mute), &header, session)
            .await
    }
}

#[interface(name = "org.icedtea.System.Network")]
impl Network {
    fn get_state(&self) -> NetworkState {
        self.0.state()
    }

    async fn scan(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        self.0.ask(network::Command::Scan, &header, session).await
    }

    /// Join a network, with the passphrase if it needs one that is not saved.
    async fn connect_wifi(
        &self,
        ssid: Vec<u8>,
        security: WifiSecurity,
        passphrase: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let passphrase = Secret(passphrase);
        let command = network::Command::ConnectWifi {
            ssid,
            security,
            passphrase,
        };
        self.0.ask(command, &header, session).await
    }

    /// The same for one that hides its name, by the name that the user typed. How
    /// it is secured is seen when it answers.
    async fn connect_hidden_wifi(
        &self,
        ssid: Vec<u8>,
        passphrase: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let passphrase = Secret(passphrase);
        let command = network::Command::ConnectHidden { ssid, passphrase };
        self.0.ask(command, &header, session).await
    }

    async fn activate(
        &self,
        uuid: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        self.0
            .ask(network::Command::Activate(uuid), &header, session)
            .await
    }

    async fn deactivate(
        &self,
        uuid: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        self.0
            .ask(network::Command::Deactivate(uuid), &header, session)
            .await
    }

    async fn forget(
        &self,
        uuid: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        self.0
            .ask(network::Command::Forget(uuid), &header, session)
            .await
    }

    async fn set_wifi_enabled(
        &self,
        on: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        self.0
            .ask(network::Command::SetWifi(on), &header, session)
            .await
    }

    async fn set_networking_enabled(
        &self,
        on: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        self.0
            .ask(network::Command::SetNetworking(on), &header, session)
            .await
    }
}

#[interface(name = "org.icedtea.System.Bluetooth")]
impl Bluetooth {
    fn get_state(&self) -> BluetoothState {
        self.0.state()
    }

    async fn set_powered(
        &self,
        on: bool,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        self.0
            .ask(bluetooth::Command::SetPowered(on), &header, session)
            .await
    }

    /// Search until `StopDiscovery`, until the caller leaves the bus, or for
    /// `DISCOVERY_LASTS`. Another call by the same client starts that anew.
    async fn start_discovery(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let command = bluetooth::Command::StartDiscovery;
        self.0.ask(command, &header, session).await
    }

    async fn stop_discovery(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let command = bluetooth::Command::StopDiscovery;
        self.0.ask(command, &header, session).await
    }

    async fn pair(
        &self,
        address: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let command = bluetooth::Command::Pair(address);
        self.0.ask(command, &header, session).await
    }

    async fn answer_pairing(
        &self,
        id: u64,
        yes: bool,
        code: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let code = Secret(code);
        let command = bluetooth::Command::Answer { id, yes, code };
        self.0.ask(command, &header, session).await
    }

    async fn cancel_pairing(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let command = bluetooth::Command::CancelPairing;
        self.0.ask(command, &header, session).await
    }

    async fn connect(
        &self,
        address: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        self.0
            .ask(bluetooth::Command::Connect(address), &header, session)
            .await
    }

    async fn disconnect(
        &self,
        address: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let command = bluetooth::Command::Disconnect(address);
        self.0.ask(command, &header, session).await
    }

    async fn remove(
        &self,
        address: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        self.0
            .ask(bluetooth::Command::Remove(address), &header, session)
            .await
    }
}

#[interface(name = "org.icedtea.System.Power")]
impl Power {
    fn get_state(&self) -> PowerState {
        self.0.state()
    }

    async fn set_profile(
        &self,
        profile: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        self.0
            .ask(power::Command::SetProfile(profile), &header, session)
            .await
    }
}

#[interface(name = "org.icedtea.System.Brightness")]
impl Brightness {
    fn get_state(&self) -> BrightnessState {
        self.0.state()
    }

    async fn set_brightness(
        &self,
        percent: u32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] session: &Connection,
    ) -> Result<(), Fail> {
        let command = brightness::Command(percent);
        self.0.ask(command, &header, session).await
    }
}

/// The doors of all domains.
pub struct Doors {
    pub audio: Door<AudioState, audio::Command>,
    pub network: Door<NetworkState, network::Command>,
    pub bluetooth: Door<BluetoothState, bluetooth::Command>,
    pub power: Door<PowerState, power::Command>,
    pub brightness: Door<BrightnessState, brightness::Command>,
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
pub async fn serve(owner: u32) -> Result<(Connection, Doors), ServeError> {
    let (audio, audio_side) = Door::new(AUDIO_IFACE, owner);
    let (network, network_side) = Door::new(NETWORK_IFACE, owner);
    let (bluetooth, bluetooth_side) = Door::new(BLUETOOTH_IFACE, owner);
    let (power, power_side) = Door::new(POWER_IFACE, owner);
    let (brightness, brightness_side) = Door::new(BRIGHTNESS_IFACE, owner);
    // `serve_at`, so that no call is lost that comes right after the name.
    let session = connect(Address::session())
        .await?
        .serve_at(SYSTEM_PATH, Audio(audio_side))?
        .serve_at(SYSTEM_PATH, Network(network_side))?
        .serve_at(SYSTEM_PATH, Bluetooth(bluetooth_side))?
        .serve_at(SYSTEM_PATH, Power(power_side))?
        .serve_at(SYSTEM_PATH, Brightness(brightness_side))?
        .build()
        .await?;
    let doors = Doors {
        audio,
        network,
        bluetooth,
        power,
        brightness,
    };
    let _ = doors.audio.session.set(session.clone());
    let _ = doors.network.session.set(session.clone());
    let _ = doors.bluetooth.session.set(session.clone());
    let _ = doors.power.session.set(session.clone());
    let _ = doors.brightness.session.set(session.clone());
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Mutation check: let in one whose user is not known, or anybody.
    #[test]
    fn only_the_same_user_may() {
        assert!(may(Some(1000), 1000));
        assert!(!may(Some(1001), 1000));
        assert!(!may(Some(0), 1000));
        assert!(!may(None, 0));
    }

    /// Mutation check: compare with the last state alone.
    #[test]
    fn what_was_not_told_to_the_end_is_told_again() {
        let (door, _outside) = Door::<PowerState, power::Command>::new(POWER_IFACE, 0);
        let state = PowerState {
            available: true,
            ..PowerState::default()
        };
        let told = Cell::new(0);
        let publish = |ends: bool| {
            let telling = door.publish_by(state.clone(), async |_| {
                told.set(told.get() + 1);
                if !ends {
                    std::future::pending::<()>().await;
                }
                true
            });
            let _ = futures_util::FutureExt::now_or_never(telling);
        };
        publish(false);
        assert_eq!(told.get(), 1);
        publish(true);
        assert_eq!(told.get(), 2, "the first was dropped");
        publish(true);
        assert_eq!(told.get(), 2, "and nothing is new");
    }
}
