//! Tells the programs that are not ours whether the user wants it light or dark, and the accent.
//!
//! There are two places where they look, and both tell them at once when it changes:
//!
//! - The settings portal, `org.freedesktop.appearance`: Firefox, Chromium, Qt from 6.5 on,
//!   libadwaita, and all that is in a sandbox. `xdg-desktop-portal` asks a backend for it, which
//!   is [`Portal`]; `session/launch/portal` has the files that say so.
//! - GNOME's settings: GTK outside of a sandbox. GTK 4 goes by `color-scheme`. GTK 3 only knows
//!   themes by their names, so with its own one it gets that or its dark version, and with any
//!   other the user has chosen that.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use icedtea_bus::{Connection, block_on};
use icedtea_registry_schema::theme::channels;
use icedtea_registry_schema::{ColorScheme, Palette};
use zbus::connection::Builder;
use zbus::object_server::SignalEmitter;
use zbus::{OwnedVariant, Variant};

use crate::bus_link::{CALL_TIMEOUT, next_pause};
use crate::style::Look;

/// The portal's name for a backend of this desktop.
pub const NAME: &str = "org.freedesktop.impl.portal.desktop.icedtea";
pub const PATH: &str = "/org/freedesktop/portal/desktop";
const NAMESPACE: &str = "org.freedesktop.appearance";
const SCHEME: &str = "color-scheme";
const ACCENT: &str = "accent-color";

/// The unit of the shell sets it: only in a session of ours are GNOME's settings ours to change.
pub const SETS_GSETTINGS: &str = "ICEDTEA_SETS_GSETTINGS";

/// What the portal says of `look`.
fn values(look: &Look) -> [(&'static str, Variant<'static>); 2] {
    let Palette { accent, .. } = look.palette.shown(look.scheme);
    let [r, g, b] = channels(&accent)
        .unwrap_or_default()
        .map(|channel| f64::from(channel) / 255.0);
    let scheme: u32 = match look.scheme {
        ColorScheme::Dark => 1,
        ColorScheme::Light => 2,
    };
    [(SCHEME, scheme.into()), (ACCENT, (r, g, b).into())]
}

type Values = HashMap<String, OwnedVariant>;

fn owned(value: Variant<'_>) -> zbus::fdo::Result<OwnedVariant> {
    let value = OwnedVariant::try_from(value);
    value.map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
}

/// The backend for `org.freedesktop.portal.Settings`.
struct Portal {
    look: Look,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Settings")]
impl Portal {
    /// Each of `namespaces` may end in `*`; none at all, or an empty one, is for everything.
    fn read_all(&self, namespaces: Vec<String>) -> zbus::fdo::Result<HashMap<String, Values>> {
        let is_asked_for = |name: &String| match name.strip_suffix('*') {
            Some(prefix) => NAMESPACE.starts_with(prefix),
            None => name.is_empty() || name == NAMESPACE,
        };
        if !namespaces.is_empty() && !namespaces.iter().any(is_asked_for) {
            return Ok(HashMap::new());
        }
        let all = values(&self.look).map(|(key, value)| Ok((key.to_string(), owned(value)?)));
        let all = all.into_iter().collect::<zbus::fdo::Result<Values>>()?;
        Ok(HashMap::from([(NAMESPACE.to_string(), all)]))
    }

    fn read(&self, namespace: &str, key: &str) -> zbus::fdo::Result<OwnedVariant> {
        let mut all = values(&self.look).into_iter();
        let found = all.find(|(name, _)| namespace == NAMESPACE && *name == key);
        let Some((_, value)) = found else {
            let what = format!("no {key} in {namespace}");
            return Err(zbus::fdo::Error::UnknownProperty(what));
        };
        owned(value)
    }

    #[zbus(signal)]
    async fn setting_changed(
        emitter: &SignalEmitter<'_>,
        namespace: &str,
        key: &str,
        value: Variant<'_>,
    ) -> zbus::Result<()>;

    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

/// Tells the other programs, each kind on a thread of its own: neither the bus nor `gsettings`
/// may hold up what the shell itself looks like.
pub struct Apps {
    portal: Sender<News>,
    gsettings: Option<Sender<ColorScheme>>,
}

/// What the portal's thread is woken for.
enum News {
    Look(Look),
    /// The connection is gone.
    Closed,
}

impl Apps {
    #[must_use]
    pub fn start() -> Self {
        let (portal, news) = mpsc::channel();
        let closed = portal.clone();
        spawn("look-portal", move || keep_portal(&news, &closed));
        let gsettings = std::env::var_os(SETS_GSETTINGS).map(|_| {
            let (tx, wishes) = mpsc::channel();
            spawn("look-gsettings", move || keep_gsettings(&wishes));
            tx
        });
        Apps { portal, gsettings }
    }

    /// Tell them of `look`, those that ask from now on and those that are running. It does not
    /// wait for that.
    pub fn tell(&self, look: &Look) {
        let _ = self.portal.send(News::Look(look.clone()));
        if let Some(gsettings) = &self.gsettings {
            let _ = gsettings.send(look.scheme);
        }
    }
}

fn spawn(name: &str, body: impl FnOnce() + Send + 'static) {
    if let Err(err) = std::thread::Builder::new().name(name.into()).spawn(body) {
        tracing::warn!(%err, name, "other programs do not hear of the mode");
    }
}

/// Have the backend on the bus say the last look there is news of, and be there again when the
/// bus is.
fn keep_portal(news: &Receiver<News>, closed: &Sender<News>) {
    let mut look = None;
    let mut bus: Option<Connection> = None;
    let mut pause = Duration::ZERO;
    loop {
        // Without a connection there is nothing to wait on: it tries again.
        let first = match pause {
            Duration::ZERO => news.recv().map_err(|_| RecvTimeoutError::Disconnected),
            _ => news.recv_timeout(pause),
        };
        if matches!(first, Err(RecvTimeoutError::Disconnected)) {
            return;
        }
        for one in first.into_iter().chain(news.try_iter()) {
            if let News::Look(one) = one {
                look = Some(one);
            }
        }
        let Some(look) = &look else {
            continue;
        };
        match tell_portal(&mut bus, look, closed) {
            Ok(()) => pause = Duration::ZERO,
            Err(err) => {
                if pause.is_zero() {
                    tracing::warn!(%err, "programs that ask the portal do not hear of the mode");
                }
                if let Some(bus) = bus.take() {
                    let _ = bus.close();
                }
                pause = next_pause(pause);
            }
        }
    }
}

fn tell_portal(
    bus: &mut Option<Connection>,
    look: &Look,
    closed: &Sender<News>,
) -> zbus::Result<()> {
    let there = bus.take().filter(|bus| !bus.is_closed());
    let is_new = there.is_none();
    let bus = match there {
        Some(there) => bus.insert(there),
        None => {
            let portal = Portal { look: look.clone() };
            let builder = Builder::session().method_timeout(CALL_TIMEOUT);
            let there = icedtea_bus::connect(builder.serve_at(PATH, portal).name(NAME))?;
            let (watched, closed) = (there.clone(), closed.clone());
            spawn("look-bus", move || {
                watched.closed();
                let _ = closed.send(News::Closed);
            });
            bus.insert(there)
        }
    };
    let portal = bus.interface::<_, Portal>(PATH)?;
    let had = std::mem::replace(&mut block_on(portal.get_mut()).look, look.clone());
    let had = values(&had);
    for (had, (key, value)) in had.into_iter().zip(values(look)) {
        // The portal may have been there before this, and asked in vain.
        if is_new || had.1 != value {
            let told = Portal::setting_changed(portal.signal_emitter(), NAMESPACE, key, value);
            bus.wait(told)?;
        }
    }
    Ok(())
}

/// Set GNOME's settings to the last of `wishes`, unless they are there.
fn keep_gsettings(wishes: &Receiver<ColorScheme>) {
    let mut is_set = None;
    while let Ok(wish) = wishes.recv() {
        let wish = wishes.try_iter().last().unwrap_or(wish);
        if is_set == Some(wish) {
            continue;
        }
        is_set = match set_gsettings(wish) {
            Ok(()) => Some(wish),
            Err(err) => {
                tracing::warn!(err, "GTK programs do not hear of the mode");
                None
            }
        };
    }
}

/// `gsettings` is part of GLib, and what it writes every GTK program is told of.
fn set_gsettings(scheme: ColorScheme) -> Result<(), String> {
    const SCHEMA: &str = "org.gnome.desktop.interface";
    let (wanted, theme) = match scheme {
        ColorScheme::Dark => ("prefer-dark", "Adwaita-dark"),
        ColorScheme::Light => ("prefer-light", "Adwaita"),
    };
    gsettings(&["set", SCHEMA, "color-scheme", wanted])?;
    let had = gsettings(&["get", SCHEMA, "gtk-theme"])?;
    if matches!(had.trim_matches('\''), "Adwaita" | "Adwaita-dark") {
        gsettings(&["set", SCHEMA, "gtk-theme", theme])?;
    }
    Ok(())
}

/// What `gsettings` says, which has to be done within [`CALL_TIMEOUT`]: it waits for a service.
fn gsettings(args: &[&str]) -> Result<String, String> {
    const LOOK_AGAIN: Duration = Duration::from_millis(20);
    let mut command = Command::new("gsettings");
    command.args(args).stdin(Stdio::null());
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|err| err.to_string())?;
    let begun = Instant::now();
    // It says a line at most, for which nobody has to read along.
    while child.try_wait().map_err(|err| err.to_string())?.is_none() {
        if begun.elapsed() > CALL_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err("gsettings does not end".to_string());
        }
        std::thread::sleep(LOOK_AGAIN);
    }
    let output = child.wait_with_output().map_err(|err| err.to_string())?;
    let (of, is_well) = match output.status.success() {
        true => (output.stdout, true),
        false => (output.stderr, false),
    };
    let said = String::from_utf8_lossy(&of).trim().to_string();
    if is_well { Ok(said) } else { Err(said) }
}
