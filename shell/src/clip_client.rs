//! The `org.icedtea.Clipboard` client: a worker re-fetches `get_history` on each
//! `history_changed` and pushes it onto the panel's inbox; [`ClipProxy`] issues
//! activate/pin/remove/clear.

use std::time::Instant;

use async_channel::Sender;
use futures_util::StreamExt as _;
use icedtea_contract::{CLIP_BUS_NAME, CLIP_PATH, ClipEntry};
use icedtea_registry::bus::{BACKOFF_MAX, backoff};

use crate::clipboard::ClipUpdate;
use crate::compositor_client::connect;

const CLIP_IFACE: &str = "org.icedtea.Clipboard";

/// The clipboard command surface — abstracted so a test can inject a mock.
pub trait ClipCommands {
    fn activate(&self, id: u64);
    fn pin(&self, id: u64, on: bool);
    fn remove(&self, id: u64);
    fn clear(&self);
}

/// Spawn the history worker: seed with `get_history`, then re-fetch on each
/// `history_changed`. If the bus drops it, it begins anew.
pub fn spawn(tx: Sender<ClipUpdate>) {
    std::thread::spawn(move || follow(&tx, None));
}

/// What [`spawn`] does, on the bus at `address`, or on that of the session, until the panel
/// is gone.
pub fn follow(tx: &Sender<ClipUpdate>, address: Option<&str>) {
    let mut failures = 0;
    loop {
        let began = Instant::now();
        let Err(err) = zbus::block_on(run(tx, address)) else {
            return;
        };
        if began.elapsed() > BACKOFF_MAX {
            failures = 0;
        }
        let wait = backoff(failures);
        failures += 1;
        tracing::error!(%err, ?wait, "org.icedtea.Clipboard client stopped; starting it again");
        std::thread::sleep(wait);
    }
}

/// `Ok` once the panel is gone.
async fn run(tx: &Sender<ClipUpdate>, address: Option<&str>) -> zbus::Result<()> {
    let conn = connect(address).await?;
    let proxy = zbus::Proxy::new(&conn, CLIP_BUS_NAME, CLIP_PATH, CLIP_IFACE).await?;

    // zbus #[interface] exposes methods in PascalCase: GetHistory, not get_history.
    let seed: Vec<ClipEntry> = proxy.call("GetHistory", &()).await?;
    if tx.send(ClipUpdate::History(seed)).await.is_err() {
        return Ok(());
    }

    let mut changed = proxy.receive_signal("history_changed").await?;
    while (changed.next().await).is_some() {
        if let Ok(history) = proxy.call::<_, _, Vec<ClipEntry>>("GetHistory", &()).await
            && tx.send(ClipUpdate::History(history)).await.is_err()
        {
            return Ok(()); // The panel exited.
        }
    }
    Err(zbus::Error::Failure("the bus dropped it".to_string()))
}

/// Issues `org.icedtea.Clipboard` commands from the panel's loop thread.
pub struct ClipProxy {
    conn: zbus::blocking::Connection,
}

impl ClipProxy {
    pub fn new() -> zbus::Result<Self> {
        Ok(ClipProxy {
            conn: zbus::blocking::Connection::session()?,
        })
    }

    /// The one that all commands go over.
    pub fn connection(&self) -> zbus::blocking::Connection {
        self.conn.clone()
    }
}

impl ClipCommands for ClipProxy {
    fn activate(&self, id: u64) {
        let _ = self.conn.call_method(
            Some(CLIP_BUS_NAME),
            CLIP_PATH,
            Some(CLIP_IFACE),
            "Activate",
            &(id,),
        );
    }
    fn pin(&self, id: u64, on: bool) {
        let _ = self.conn.call_method(
            Some(CLIP_BUS_NAME),
            CLIP_PATH,
            Some(CLIP_IFACE),
            "Pin",
            &(id, on),
        );
    }
    fn remove(&self, id: u64) {
        let _ = self.conn.call_method(
            Some(CLIP_BUS_NAME),
            CLIP_PATH,
            Some(CLIP_IFACE),
            "Remove",
            &(id,),
        );
    }
    fn clear(&self) {
        let _ = self.conn.call_method(
            Some(CLIP_BUS_NAME),
            CLIP_PATH,
            Some(CLIP_IFACE),
            "Clear",
            &(),
        );
    }
}
