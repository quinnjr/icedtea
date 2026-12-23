//! The `org.icedtea.Compositor` client. A worker thread receives the compositor's
//! signals (seeded by a `GetState` snapshot) and pushes [`CompositorUpdate`]s onto the
//! panel's loop thread through its inbox; [`CompositorProxy`] issues commands
//! (focus/close/workspace) with a separate blocking connection.

use async_channel::Sender;
use icedtea_contract::{
    COMPOSITOR_BUS_NAME, COMPOSITOR_CONTRACT_VERSION, COMPOSITOR_IFACE, COMPOSITOR_PATH, Snapshot,
    WindowInfo, WindowUpdate, WorkspaceInfo,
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

/// Wire member for `CompositorCommands::quit`, kept as a named constant for
/// the same reason as [`SPAWN_APP_MEMBER`].
///
/// A reminder, not a guard — the real pin is the compositor introspection
/// test (`quit_is_exposed_as_quit_with_no_arguments`): if the literals
/// disagree, the logout call reaches no method and the session never ends.
const QUIT_MEMBER: &str = "Quit";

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
        zbus::block_on(async move {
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
        .sender(COMPOSITOR_BUS_NAME)?
        .interface(COMPOSITOR_IFACE)?
        .path(COMPOSITOR_PATH)?
        .build();
    // Before the state is asked for, so that nothing is missed in between.
    let conn = connect(address).await?;
    let mut signals = Signals::subscribe(conn, COMPOSITOR_BUS_NAME, rule, None).await?;
    let conn = connect(address).await?;
    let proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(&conn)
        .destination(COMPOSITOR_BUS_NAME)?
        .path(COMPOSITOR_PATH)?
        .interface(COMPOSITOR_IFACE)?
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
        // The snapshot tells nothing of gestures and the lid.
        let is_signal_only = matches!(
            update,
            CompositorUpdate::GestureBegan
                | CompositorUpdate::GestureEnded
                | CompositorUpdate::SwitchToggled { .. }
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
pub fn end_with(conn: zbus::blocking::Connection, to: &'static str) {
    std::thread::spawn(move || {
        conn.closed();
        tracing::error!("lost the connection to {to}; exiting so the service manager restarts it");
        std::process::exit(1);
    });
}

pub(crate) async fn connect(address: Option<&str>) -> zbus::Result<zbus::Connection> {
    match address {
        Some(address) => {
            let builder = zbus::connection::Builder::address(address)?;
            builder.build().await
        }
        None => zbus::Connection::session().await,
    }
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
        "SwitchToggled" => {
            let (seq, lid_closed) = body.deserialize::<(u64, bool)>().ok()?;
            (seq, CompositorUpdate::SwitchToggled { lid_closed })
        }
        _ => return None,
    })
}

/// The taskbar's command surface — abstracted so a test can inject a recording
/// mock in place of the real D-Bus proxy.
pub trait CompositorCommands {
    fn focus_window(&self, id: u32);
    fn close_window(&self, id: u32);
    fn set_workspace(&self, id: u32);
    /// Launch one allowlisted app by `.desktop` id via the compositor's
    /// `SpawnApp` method. Returns the compositor's reply (`false` for an
    /// unknown id, an unparseable `Exec`, a spawn failure, or a dead bus) --
    /// never panics: this runs on the panel's loop thread.
    fn spawn_app(&self, app_id: &str) -> bool;
    /// End the session through the compositor's `Quit` path (the launcher
    /// power row's log-out). Returns whether the call was issued: a dead
    /// bus means the session is already going away (`false`), never a
    /// panic on the panel's loop thread.
    fn quit(&self) -> bool;
}

/// Issues `org.icedtea.Compositor` commands from the panel's loop thread.
/// Method calls are no-reply and sub-millisecond, so a blocking connection here is fine.
pub struct CompositorProxy {
    conn: zbus::blocking::Connection,
}

impl CompositorProxy {
    pub fn new() -> zbus::Result<Self> {
        Ok(CompositorProxy {
            conn: zbus::blocking::Connection::session()?,
        })
    }

    /// The one that all commands go over.
    pub fn connection(&self) -> zbus::blocking::Connection {
        self.conn.clone()
    }
}

impl CompositorCommands for CompositorProxy {
    // zbus's #[interface] exposes Rust methods in PascalCase, so the wire
    // members are FocusWindow/CloseWindow/SetWorkspace (matching GetState).
    fn focus_window(&self, id: u32) {
        let _ = self.conn.call_method(
            Some(COMPOSITOR_BUS_NAME),
            COMPOSITOR_PATH,
            Some(COMPOSITOR_IFACE),
            "FocusWindow",
            &(id,),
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
    // The logout path: `Quit` ends the session through the same
    // `CompositorInterface` the other commands call into (see
    // `compositor/src/dbus.rs`'s `quit`). The bool is whether the call
    // was issued, so the launcher can tell a dead bus (already going
    // away) from a delivered logout.
    fn quit(&self) -> bool {
        self.conn
            .call_method(
                Some(COMPOSITOR_BUS_NAME),
                COMPOSITOR_PATH,
                Some(COMPOSITOR_IFACE),
                QUIT_MEMBER,
                &(),
            )
            .is_ok()
    }
    // The wire member is `SpawnApp` (see `focus_window`'s comment), and
    // unlike the fire-and-forget commands above this one reads the reply:
    // every failure -- no bus, rejected call, bad body -- is `false`, never
    // a panic on this foreign (panel loop) thread. Each collapse is logged
    // with its kind first, so a silent `false` never hides which leg failed.
    fn spawn_app(&self, app_id: &str) -> bool {
        let msg = match self.conn.call_method(
            Some(COMPOSITOR_BUS_NAME),
            COMPOSITOR_PATH,
            Some(COMPOSITOR_IFACE),
            SPAWN_APP_MEMBER,
            &(app_id,),
        ) {
            Ok(msg) => msg,
            Err(err) => {
                tracing::warn!(?err, app_id, "SpawnApp call failed; collapsing to false");
                return false;
            }
        };
        match msg.body().deserialize::<bool>() {
            Ok(ok) => ok,
            Err(err) => {
                tracing::warn!(
                    ?err,
                    app_id,
                    "SpawnApp reply decode failed; collapsing to false"
                );
                false
            }
        }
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
    }

    /// Pins the `Quit` wire member the logout path calls: it must stay
    /// identical to the member `compositor/src/dbus.rs`'s `quit` exposes
    /// (`fn quit` → `Quit`, the same zbus PascalCase rule as `SpawnApp`).
    #[test]
    fn quit_member_matches_the_compositor_interface() {
        assert_eq!(QUIT_MEMBER, "Quit");
    }
}
