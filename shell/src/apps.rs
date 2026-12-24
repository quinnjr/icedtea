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
use std::process::Command;

use icedtea_registry_schema::theme::channels;
use icedtea_registry_schema::{ColorScheme, Palette};
use zbus::blocking::Connection;
use zbus::blocking::connection::Builder;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Value};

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
fn values(look: &Look) -> [(&'static str, Value<'static>); 2] {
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

type Values = HashMap<String, OwnedValue>;

fn owned(value: Value<'_>) -> zbus::fdo::Result<OwnedValue> {
    let value = OwnedValue::try_from(value);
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

    fn read(&self, namespace: &str, key: &str) -> zbus::fdo::Result<OwnedValue> {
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
        value: Value<'_>,
    ) -> zbus::Result<()>;

    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

/// Tells the other programs.
#[derive(Default)]
pub struct Apps {
    bus: Option<Connection>,
}

impl Apps {
    /// Tell them of `look`, those that ask from now on and those that are running.
    pub fn tell(&mut self, look: &Look) {
        if let Err(err) = self.tell_portal(look) {
            tracing::warn!(%err, "programs that ask the portal do not hear of the mode");
            self.bus = None;
        }
        if std::env::var_os(SETS_GSETTINGS).is_some() {
            set_gsettings(look.scheme);
        }
    }

    fn tell_portal(&mut self, look: &Look) -> zbus::Result<()> {
        let bus = self.bus.take().filter(|bus| !bus.inner().is_closed());
        let Some(bus) = bus else {
            let portal = Portal { look: look.clone() };
            let bus = Builder::session()?.serve_at(PATH, portal)?.name(NAME)?;
            self.bus = Some(bus.build()?);
            return Ok(());
        };
        let portal = bus.object_server().interface::<_, Portal>(PATH)?;
        let had = values(&std::mem::replace(&mut portal.get_mut().look, look.clone()));
        for (had, (key, value)) in had.into_iter().zip(values(look)) {
            if had.1 != value {
                let told = Portal::setting_changed(portal.signal_emitter(), NAMESPACE, key, value);
                zbus::block_on(told)?;
            }
        }
        self.bus = Some(bus);
        Ok(())
    }
}

/// `gsettings` is part of GLib, and what it writes every GTK program is told of.
fn set_gsettings(scheme: ColorScheme) {
    const SCHEMA: &str = "org.gnome.desktop.interface";
    let run = |args: &[&str]| -> Result<String, String> {
        let output = Command::new("gsettings").args(args).output();
        let output = output.map_err(|err| err.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        } else {
            let said = String::from_utf8_lossy(&output.stderr);
            Err(said.trim().to_string())
        }
    };
    let (wanted, theme) = match scheme {
        ColorScheme::Dark => ("prefer-dark", "Adwaita-dark"),
        ColorScheme::Light => ("prefer-light", "Adwaita"),
    };
    let set = run(&["set", SCHEMA, "color-scheme", wanted]).and_then(|_| {
        let had = run(&["get", SCHEMA, "gtk-theme"])?;
        match had.trim_matches('\'') {
            "Adwaita" | "Adwaita-dark" => run(&["set", SCHEMA, "gtk-theme", theme]),
            _ => Ok(had),
        }
    });
    if let Err(err) = set {
        tracing::warn!(err, "GTK programs do not hear of the mode");
    }
}
