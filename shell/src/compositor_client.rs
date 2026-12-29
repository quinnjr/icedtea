//! The `org.icedtea.Compositor` client. A worker thread receives the compositor's
//! signals (seeded by a `GetState` snapshot) and pushes [`CompositorUpdate`]s onto the
//! panel's loop thread through its inbox; [`CompositorProxy`] issues commands
//! (focus/close/workspace) with a separate blocking connection.

use async_channel::Sender;
use icedtea_contract::{
    COMPOSITOR_BUS_NAME, COMPOSITOR_CONTRACT_VERSION, COMPOSITOR_IFACE, COMPOSITOR_PATH,
    ScreenLayout, Snapshot, WindowInfo, WindowUpdate, WorkspaceInfo,
};

use icedtea_registry::signals::Signals;

use crate::taskbar::CompositorUpdate;

/// Wire member for `CompositorCommands::spawn_app`, kept as a named
/// constant (rather than an inline literal at the call) so the unit test
/// below can pin it against the compositor's
/// `CompositorInterface::spawn_app` (see `compositor/src/dbus.rs`'s
/// `spawn_app_is_exposed_as_spawn_app_with_string_in_bool_out`).
///
/// A reminder, not a guard — the real pin is that compositor introspection
/// test: if the literals disagree, the proxy call reaches no method and
/// every launch silently reports `false`.
const SPAWN_APP_MEMBER: &str = "SpawnApp";
/// The same for `CompositorCommands::open_settings`.
const OPEN_SETTINGS_MEMBER: &str = "OpenSettings";

/// Spawn the signal worker. It seeds with `GetState`, then forwards every
/// `org.icedtea.Compositor` signal as a [`CompositorUpdate`] until the bus drops.
///
/// Review finding F7 -- why this kills the process instead of returning:
/// the compositor and this shell marshal the contract types independently,
/// so a compositor upgrade that changes a signature (`GetState`'s reply
/// gaining `WindowInfo.attention`) makes an *older* shell's typed call fail
/// with `zbus::Error::SignatureMismatch`. Logging and letting this worker
/// thread end leaves the panel running with a permanently empty, permanently
/// stale taskbar -- and, because the process is still alive and healthy as
/// far as the service manager can tell, `Restart=on-failure` never fires and the
/// upgraded shell binary is never picked up. A non-zero exit is the only
/// signal that actually gets the session restarted onto the matching build,
/// so any error out of `run` takes the process down with it.
pub fn spawn(tx: Sender<CompositorUpdate>) {
    std::thread::spawn(move || {
        icedtea_bus::block_on(async move {
            if let Err(err) = run(tx, None).await {
                tracing::error!(
                    %err,
                    "org.icedtea.Compositor client failed; exiting so the service manager \
                     restarts this shell against the running compositor"
                );
                std::process::exit(1);
            }
        });
    });
}

/// Compare the compositor's advertised contract revision against the one
/// this binary was compiled with, returning a description of the mismatch
/// or `None` when they agree.
///
/// `remote` is `None` when the compositor does not expose the `Version`
/// property at all -- an older build, predating it -- which is itself a
/// mismatch worth naming.
///
/// A free function purely so this half of finding F7 is unit-testable: the
/// call path around it needs a live session bus and a running compositor.
pub fn version_mismatch(remote: Option<u32>, local: u32) -> Option<String> {
    match remote {
        Some(v) if v == local => None,
        Some(v) => Some(format!(
            "compositor speaks org.icedtea.Compositor contract v{v}, this shell was built for \
             v{local}; restart whichever side is stale"
        )),
        None => Some(format!(
            "compositor exposes no org.icedtea.Compositor `Version` property (a build older than \
             contract v{local}); restart it"
        )),
    }
}

/// Seed with the state of the compositor on the bus at `address`, or on that of the session,
/// then send what it signals, and what nobody else does, until the bus is gone.
///
/// # Errors
///
/// When the bus or the compositor cannot be asked, or does not speak our contract, or when
/// the bus drops the connection. It is only `Ok` once the panel is gone.
pub async fn run(tx: Sender<CompositorUpdate>, address: Option<&str>) -> zbus::Result<()> {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(COMPOSITOR_BUS_NAME)
        .interface(COMPOSITOR_IFACE)
        .path(COMPOSITOR_PATH)
        .build()?;
    // Before the state is asked for, so that nothing is missed in between.
    let conn = connect(address).await?;
    let mut signals = Signals::subscribe(conn, COMPOSITOR_BUS_NAME, rule, None).await?;
    let conn = connect(address).await?;
    let proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(&conn)
        .destination(COMPOSITOR_BUS_NAME)
        .path(COMPOSITOR_PATH)
        .interface(COMPOSITOR_IFACE)
        // It is read once, and news of it would be taken from anyone.
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;

    // Read (never enforce) the contract revision first: a mismatch is
    // reported by name here, and the typed `GetState` immediately below is
    // what actually fails -- loudly, all the way to `spawn`'s
    // `process::exit` -- when the signatures have genuinely diverged. Not
    // fatal on its own: a missing property must not stop a shell whose
    // signatures still line up from running.
    let remote_version: Option<u32> = proxy.get_property("Version").await.ok();
    if let Some(complaint) = version_mismatch(remote_version, COMPOSITOR_CONTRACT_VERSION) {
        tracing::error!("{complaint}");
    }

    let (mut owner, mut seen) = seed(&proxy, &tx).await?;
    while let Some(signal) = signals.next().await {
        let signal = match signal {
            Ok(signal) => signal,
            Err(err) => {
                tracing::warn!(%err, "cannot make out a signal of the compositor");
                continue;
            }
        };
        let sender = signal.header().sender().map(ToString::to_string);
        if sender != owner {
            // Another compositor, which counts anew.
            (owner, seen) = seed(&proxy, &tx).await?;
            if sender != owner {
                continue;
            }
        }
        let Some((seq, update)) = update_of(&signal) else {
            continue;
        };
        // The snapshot tells nothing of gestures, the lid and the lock.
        let is_signal_only = matches!(
            update,
            CompositorUpdate::GestureBegan
                | CompositorUpdate::GestureEnded
                | CompositorUpdate::SwitchToggled { .. }
                | CompositorUpdate::Locked
                | CompositorUpdate::PressedOutside
                | CompositorUpdate::StartMenuRequested(_)
                | CompositorUpdate::TrayRequested(_)
                | CompositorUpdate::StartMenuDismissed(_)
        );
        if seq <= seen && !is_signal_only {
            continue;
        }
        if tx.send(update).await.is_err() {
            return Ok(()); // The panel exited.
        }
    }
    Err(zbus::Error::Failure("the bus dropped it".to_string()))
}

/// End the process once this connection is gone, as for the one of the signals: what goes over
/// it would fail from then on, and nobody would know.
pub fn end_with(conn: icedtea_bus::Connection, to: &'static str) {
    std::thread::spawn(move || {
        conn.closed();
        tracing::error!("lost the connection to {to}; exiting so the service manager restarts it");
        std::process::exit(1);
    });
}

pub(crate) async fn connect(address: Option<&str>) -> zbus::Result<zbus::Connection> {
    icedtea_bus::build_shared(match address {
        Some(address) => zbus::connection::Builder::address(address),
        None => zbus::connection::Builder::session(),
    })
    .await
}

/// Send the snapshot. Returns whose it is, and the last signal that is in it. A
/// `SignatureMismatch` here is the upgrade-skew case finding F7 is about: it takes the
/// process with it.
async fn seed(
    proxy: &zbus::Proxy<'_>,
    tx: &Sender<CompositorUpdate>,
) -> zbus::Result<(Option<String>, u64)> {
    let reply = proxy.call_method("GetState", &()).await?;
    let snapshot: Snapshot = reply.body().deserialize()?;
    let seen = snapshot.seq;
    let _ = tx.send(CompositorUpdate::Snapshot(snapshot)).await;
    Ok((reply.header().sender().map(ToString::to_string), seen))
}

/// What a signal tells, and its number. A body that is none of ours is dropped.
fn update_of(signal: &zbus::Message) -> Option<(u64, CompositorUpdate)> {
    let header = signal.header();
    let body = signal.body();
    Some(match header.member()?.as_str() {
        "WindowOpened" => {
            let (seq, window) = body.deserialize::<(u64, WindowInfo)>().ok()?;
            (seq, CompositorUpdate::Opened(window))
        }
        "WindowClosed" => {
            let (seq, id) = body.deserialize::<(u64, u32)>().ok()?;
            (seq, CompositorUpdate::Closed(id))
        }
        "WindowUpdated" => {
            let (seq, id, update) = body.deserialize::<(u64, u32, WindowUpdate)>().ok()?;
            (seq, CompositorUpdate::Updated { id, update })
        }
        "WorkspaceSet" => {
            let (seq, id, active) = body.deserialize::<(u64, u32, bool)>().ok()?;
            (seq, CompositorUpdate::WorkspaceSet { id, active })
        }
        "WorkspaceList" => {
            let (seq, workspaces) = body.deserialize::<(u64, Vec<WorkspaceInfo>)>().ok()?;
            (seq, CompositorUpdate::WorkspaceList(workspaces))
        }
        // M7: the phase of a gesture is the member name.
        "GestureBegan" => (body.deserialize().ok()?, CompositorUpdate::GestureBegan),
        "GestureEnded" => (body.deserialize().ok()?, CompositorUpdate::GestureEnded),
        "PressedOutside" => (body.deserialize().ok()?, CompositorUpdate::PressedOutside),
        "StartMenuRequested" => {
            let seq = body.deserialize().ok()?;
            (seq, CompositorUpdate::StartMenuRequested(seq))
        }
        "TrayRequested" => {
            let seq = body.deserialize().ok()?;
            (seq, CompositorUpdate::TrayRequested(seq))
        }
        "StartMenuDismissed" => {
            let seq = body.deserialize().ok()?;
            (seq, CompositorUpdate::StartMenuDismissed(seq))
        }
        "SwitchToggled" => {
            let (seq, lid_closed) = body.deserialize::<(u64, bool)>().ok()?;
            (seq, CompositorUpdate::SwitchToggled { lid_closed })
        }
        "SessionLockChanged" => {
            let (seq, is_locked) = body.deserialize::<(u64, bool)>().ok()?;
            (seq, is_locked.then_some(CompositorUpdate::Locked)?)
        }
        "ShortcutsInhibited" => {
            let (seq, are_they) = body.deserialize::<(u64, bool)>().ok()?;
            (seq, CompositorUpdate::ShortcutsInhibited(are_they))
        }
        "ScreensChanged" => (body.deserialize().ok()?, CompositorUpdate::ScreensChanged),
        _ => return None,
    })
}

/// Ask the compositor where the screens and windows are, on a thread of its own: it may hang.
/// `reply` gets nothing from one that does not know, or when there is no thread, and is not
/// called before there is an answer.
pub fn ask_layout(
    conn: icedtea_bus::Connection,
    reply: impl FnOnce(Option<ScreenLayout>) + Clone + Send + 'static,
) {
    let ask = move || {
        let answer = conn.call_method(
            Some(COMPOSITOR_BUS_NAME),
            COMPOSITOR_PATH,
            Some(COMPOSITOR_IFACE),
            "ScreenLayout",
            &(),
        );
        let layout = answer.and_then(|answer| answer.body().deserialize::<ScreenLayout>());
        layout.map_err(|err| without_layout(&err)).ok()
    };
    let thread = std::thread::Builder::new().name("screen-layout".into());
    answer_from(thread, ask, reply);
}

/// Have `reply` get what `ask` finds out on `thread`, or nothing if that does not start.
fn answer_from<T>(
    thread: std::thread::Builder,
    ask: impl FnOnce() -> Option<T> + Send + 'static,
    reply: impl FnOnce(Option<T>) + Clone + Send + 'static,
) {
    let failed = reply.clone();
    if let Err(err) = thread.spawn(move || reply(ask())) {
        without_layout(&err);
        failed(None);
    }
}

/// Say why the workspaces' popup has icons alone. It asks with each change that it sees, and an
/// older compositor never has an answer: once is enough.
fn without_layout(err: &dyn std::error::Error) {
    static WAS_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WAS_SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!(%err, "no preview of the workspaces");
    }
}

/// The taskbar's command surface — abstracted so a test can inject a recording
/// mock in place of the real D-Bus proxy.
pub trait CompositorCommands {
    fn focus_window(&self, id: u32);
    fn minimize_window(&self, id: u32);
    fn close_window(&self, id: u32);
    fn set_workspace(&self, id: u32);
    /// Launch one allowlisted app by `.desktop` id via the compositor's
    /// `SpawnApp` method. Returns the compositor's reply (`false` for an
    /// unknown id, an unparseable `Exec`, a spawn failure, or a dead bus) --
    /// never panics: this runs on the panel's loop thread.
    fn spawn_app(&self, app_id: &str) -> bool;
    /// Launch the settings app on the page of this name, or on none in particular for an empty
    /// one, via the compositor's `OpenSettings`. The answer is as `spawn_app`'s.
    fn open_settings(&self, page: &str) -> bool;
    /// What came of the [`CompositorUpdate::StartMenuRequested`] of this number: the menu is on
    /// screen, or it closes. The same for a [`CompositorUpdate::TrayRequested`]. Without a compositor nobody asks.
    fn start_menu_is(&self, _event: u64, _is_open: bool) {}
}

/// Issues `org.icedtea.Compositor` commands from the panel's loop thread.
/// Method calls are no-reply and sub-millisecond, so a blocking connection here is fine.
pub struct CompositorProxy {
    conn: icedtea_bus::Connection,
}

impl CompositorProxy {
    pub fn new() -> zbus::Result<Self> {
        Ok(CompositorProxy {
            conn: icedtea_bus::Connection::session()?,
        })
    }

    /// Call a `member` that starts something, and says whether it did. Every failure -- no bus,
    /// rejected call, bad body -- is `false`, never a panic on this foreign (panel loop) thread,
    /// and is logged with its kind first.
    fn launch(&self, member: &str, what: &str) -> bool {
        let answer = self.conn.call_method(
            Some(COMPOSITOR_BUS_NAME),
            COMPOSITOR_PATH,
            Some(COMPOSITOR_IFACE),
            member,
            &(what,),
        );
        let msg = match answer {
            Ok(msg) => msg,
            Err(err) => {
                tracing::warn!(?err, member, what, "the call failed; collapsing to false");
                return false;
            }
        };
        msg.body().deserialize::<bool>().unwrap_or_else(|err| {
            tracing::warn!(?err, member, what, "no such answer; collapsing to false");
            false
        })
    }

    /// The one that all commands go over.
    pub fn connection(&self) -> icedtea_bus::Connection {
        self.conn.clone()
    }
}

impl CompositorCommands for CompositorProxy {
    // zbus's #[interface] exposes Rust methods in PascalCase, so the wire
    // members are FocusWindow/MinimizeWindow/CloseWindow/SetWorkspace (matching GetState).
    fn focus_window(&self, id: u32) {
        let _ = self.conn.call_method(
            Some(COMPOSITOR_BUS_NAME),
            COMPOSITOR_PATH,
            Some(COMPOSITOR_IFACE),
            "FocusWindow",
            &(id,),
        );
    }
    fn minimize_window(&self, id: u32) {
        let _ = self.conn.call_method(
            Some(COMPOSITOR_BUS_NAME),
            COMPOSITOR_PATH,
            Some(COMPOSITOR_IFACE),
            "MinimizeWindow",
            &(id, true),
        );
    }
    fn close_window(&self, id: u32) {
        let _ = self.conn.call_method(
            Some(COMPOSITOR_BUS_NAME),
            COMPOSITOR_PATH,
            Some(COMPOSITOR_IFACE),
            "CloseWindow",
            &(id,),
        );
    }
    fn set_workspace(&self, id: u32) {
        let _ = self.conn.call_method(
            Some(COMPOSITOR_BUS_NAME),
            COMPOSITOR_PATH,
            Some(COMPOSITOR_IFACE),
            "SetWorkspace",
            &(id,),
        );
    }
    fn start_menu_is(&self, event: u64, is_open: bool) {
        let _ = self.conn.call_method(
            Some(COMPOSITOR_BUS_NAME),
            COMPOSITOR_PATH,
            Some(COMPOSITOR_IFACE),
            "StartMenuIs",
            &(event, is_open),
        );
    }
    fn spawn_app(&self, app_id: &str) -> bool {
        self.launch(SPAWN_APP_MEMBER, app_id)
    }
    fn open_settings(&self, page: &str) -> bool {
        self.launch(OPEN_SETTINGS_MEMBER, page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Finding F7: the version comparison itself, isolated from the bus.
    #[test]
    fn version_mismatch_names_both_skew_directions_and_stays_quiet_when_matched() {
        assert_eq!(
            version_mismatch(
                Some(COMPOSITOR_CONTRACT_VERSION),
                COMPOSITOR_CONTRACT_VERSION
            ),
            None
        );
        let newer = version_mismatch(Some(99), 2).expect("a newer compositor is a mismatch");
        assert!(newer.contains("v99") && newer.contains("v2"), "{newer}");
        let older = version_mismatch(Some(1), 2).expect("an older compositor is a mismatch");
        assert!(older.contains("v1") && older.contains("v2"), "{older}");
        let absent = version_mismatch(None, 2).expect("no property at all is a mismatch");
        assert!(absent.contains("Version"), "{absent}");
    }

    /// Pins the `SpawnApp` wire member the proxy calls: it must stay
    /// identical to the member `compositor/src/dbus.rs` exposes (pinned on
    /// that side by `spawn_app_is_exposed_as_spawn_app_with_string_in_bool_out`).
    #[test]
    fn spawn_app_member_matches_the_compositor_interface() {
        assert_eq!(SPAWN_APP_MEMBER, "SpawnApp");
        assert_eq!(OPEN_SETTINGS_MEMBER, "OpenSettings");
    }

    /// Without a thread there is an answer all the same, or nobody would be asked again. Why is
    /// said once, not with each change of an open popup.
    // Mutation check: do not reply; say it each time.
    #[test]
    fn a_question_that_cannot_be_asked_is_answered_with_nothing() {
        let log = std::sync::Arc::<std::sync::Mutex<Vec<u8>>>::default();
        let sink = std::sync::Arc::clone(&log);
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || Sink(std::sync::Arc::clone(&sink)))
            .finish();
        let (tx, answers) = std::sync::mpsc::channel();
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..2 {
                let tx = tx.clone();
                // More than there is.
                let thread = std::thread::Builder::new().stack_size(1 << 60);
                super::answer_from(
                    thread,
                    || Some(1),
                    move |answer| {
                        let _ = tx.send(answer);
                    },
                );
            }
        });
        assert_eq!(answers.try_iter().collect::<Vec<_>>(), [None, None]);
        let said = String::from_utf8(log.lock().unwrap().clone()).unwrap();
        assert_eq!(said.matches("no preview").count(), 1, "{said}");
    }

    struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}
