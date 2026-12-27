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
//!
//! In GNOME's settings are also the themes, the pointer and the font that the user has chosen in
//! ours. What they have not is left as it is there. One that is taken back, or not installed any
//! more, gives way to what the user had there before: see [`Kept`].

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{ErrorKind, Write as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use icedtea_bus::{Connection, block_on};
use icedtea_registry_schema::theme::channels;
use icedtea_registry_schema::{ColorScheme, Palette, Themes};
use icedtea_ui::icons::installed::{ThemeDirs, is_theme_name};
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
    gsettings: Option<Sender<Told>>,
}

/// What GTK programs are to have.
#[derive(Clone, Debug, PartialEq)]
struct Wish {
    scheme: ColorScheme,
    themes: Themes,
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
            let (tx, told) = mpsc::channel();
            spawn("look-gsettings", move || keep_gsettings(&told));
            let installed = tx.clone();
            spawn("look-installed", move || {
                crate::watch::roots(|| installed.send(Told::Installed).is_ok());
            });
            tx
        });
        Apps { portal, gsettings }
    }

    /// Tell them of `look` and the `themes` that are chosen, those that ask from now on and those
    /// that are running. It does not wait for that.
    pub fn tell(&self, look: &Look, themes: &Themes) {
        let _ = self.portal.send(News::Look(look.clone()));
        if let Some(gsettings) = &self.gsettings {
            let _ = gsettings.send(Told::Wish(Wish {
                scheme: look.scheme,
                themes: themes.clone(),
            }));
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

/// What the thread for GNOME's settings is woken for.
enum Told {
    Wish(Wish),
    /// Some theme may have come or gone.
    Installed,
}

/// Have GNOME's settings be the last of what is `told`, as far as it is installed.
fn keep_gsettings(told: &Receiver<Told>) {
    let mut wish = None;
    let mut is_set = None;
    let mut kept = Kept::new(Kept::usual_file());
    while let Ok(first) = told.recv() {
        for one in [first].into_iter().chain(told.try_iter()) {
            if let Told::Wish(one) = one {
                wish = Some(one);
            }
        }
        let Some(wish) = &wish else {
            continue;
        };
        let wanted = Wanted::of(wish, &ThemeDirs::from_env());
        if is_set.as_ref() == Some(&wanted) {
            continue;
        }
        is_set = match wanted.set(&mut kept) {
            Ok(()) => Some(wanted),
            Err(err) => {
                tracing::warn!(err, "GTK programs do not hear of all that is chosen");
                None
            }
        };
    }
}

const SCHEMA: &str = "org.gnome.desktop.interface";
const THEME: &str = "gtk-theme";
/// Which buttons a program has that draws its own title bar: by itself no more than one to close.
/// As in our own they are on the right. One to minimize would do nothing: the compositor does not
/// hear of it.
const BUTTONS: &str = "button-layout";
const USUAL_BUTTONS: &str = "'appmenu:close'";
const OUR_BUTTONS: &str = "':maximize,close'";

/// Where `key` is.
fn schema_of(key: &str) -> &'static str {
    if key == BUTTONS {
        "org.gnome.desktop.wm.preferences"
    } else {
        SCHEMA
    }
}

/// What [`SCHEMA`] is to have.
#[derive(PartialEq)]
struct Wanted {
    scheme: ColorScheme,
    /// The theme for the mode.
    theme: Option<String>,
    /// The rest by its keys. As the theme it is as it is read there, and nothing where nothing is
    /// chosen, or what is not installed.
    others: [(&'static str, Option<String>); 4],
}

impl Wanted {
    fn of(wish: &Wish, dirs: &ThemeDirs) -> Wanted {
        let Wish { scheme, themes } = wish;
        let is_dark = *scheme == ColorScheme::Dark;
        let theme = themes.gtk.as_deref();
        let theme = theme.and_then(|theme| dirs.in_mode(theme, is_dark));
        let icons = themes.icons.as_deref();
        let icons = icons.filter(|name| dirs.icon_theme(name).is_some());
        let cursor = themes.cursor.as_deref();
        let cursor = cursor.filter(|name| dirs.cursor_theme(name).is_some());
        let font = themes.font.as_deref().filter(|font| is_theme_name(font));
        let font = font.map(|font| quoted(&font_name(font, themes.font_size)));
        Wanted {
            scheme: *scheme,
            theme: theme.map(|theme| quoted(&theme)),
            others: [
                ("icon-theme", icons.map(quoted)),
                ("cursor-theme", cursor.map(quoted)),
                (
                    "cursor-size",
                    themes.cursor_size.map(|size| size.to_string()),
                ),
                ("font-name", font),
            ],
        }
    }

    /// `gsettings` is part of GLib, and what it writes every GTK program is told of.
    /// What cannot be done holds up nothing else, and the first of that is the error.
    fn set(&self, kept: &mut Kept) -> Result<(), String> {
        let (scheme, usual) = match self.scheme {
            ColorScheme::Dark => ("prefer-dark", "Adwaita-dark"),
            ColorScheme::Light => ("prefer-light", "Adwaita"),
        };
        gsettings(&["set", SCHEMA, "color-scheme", scheme])?;
        let now = || gsettings(&["get", SCHEMA, THEME]);
        let mut done = match &self.theme {
            Some(theme) => kept.set(THEME, theme).or_else(|err| {
                if is_own_of_gtk(&now()?) {
                    gsettings(&["set", SCHEMA, THEME, usual])?;
                }
                Err(err)
            }),
            None => kept.without(THEME).or_else(|_| now()).and_then(|it| {
                if is_own_of_gtk(&it) {
                    gsettings(&["set", SCHEMA, THEME, usual])?;
                    kept.forget(THEME)
                } else {
                    kept.give_back(THEME)
                }
            }),
        };
        for (key, value) in &self.others {
            done = done.and(match value {
                Some(value) => kept.set(key, value),
                None => kept.give_back(key),
            });
        }
        done.and(kept.set_buttons())
    }
}

/// Whether the theme `name`, as it is read, is GTK's own, which goes with the mode.
fn is_own_of_gtk(name: &str) -> bool {
    matches!(name.trim_matches('\''), "Adwaita" | "Adwaita-dark")
}

/// What was there before we set a key.
#[derive(Debug, Default, PartialEq)]
struct Own {
    /// The user's value, if it is another than the key has by itself.
    had: Option<String>,
    /// What we set. While that is not sure to have been done it is what we had set as well.
    ours: Vec<String>,
}

/// The values that are the user's own, in a file: whoever takes a choice back gets them again,
/// also if the shell was not there then.
struct Kept {
    file: Option<PathBuf>,
    /// By key. Nothing until the file is read.
    all: Option<BTreeMap<String, Own>>,
    /// What was set since the start.
    told: HashMap<&'static str, String>,
}

impl Kept {
    fn new(file: Option<PathBuf>) -> Kept {
        Kept {
            file,
            all: None,
            told: HashMap::new(),
        }
    }

    fn usual_file() -> Option<PathBuf> {
        let dir = |name: &str| std::env::var_os(name).filter(|dir| !dir.is_empty());
        let state = dir("XDG_STATE_HOME").map(PathBuf::from);
        let state = state.or_else(|| Some(PathBuf::from(dir("HOME")?).join(".local/state")));
        Some(state?.join("icedtea/gsettings"))
    }

    fn all(&mut self) -> Result<&mut BTreeMap<String, Own>, String> {
        let all = match self.all.take() {
            Some(all) => all,
            None => self.read()?,
        };
        Ok(self.all.insert(all))
    }

    /// Each line has a key, what there was, and what is ours, with a tab between: in what
    /// `gsettings` writes there is neither. As long as there is a file that cannot be read,
    /// nothing is set that may be in it: the user's own value would be lost.
    fn read(&self) -> Result<BTreeMap<String, Own>, String> {
        let Some(file) = &self.file else {
            return Ok(BTreeMap::new());
        };
        let text = match std::fs::read(file) {
            Ok(text) => String::from_utf8_lossy(&text).into_owned(),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(err) => return Err(format!("{}: {err}", file.display())),
        };
        let own = |line: &str| {
            let mut parts = line.split('\t').map(str::to_owned);
            let (key, had) = (parts.next()?, parts.next()?);
            let had = (!had.is_empty()).then_some(had);
            let ours = parts.collect();
            Some((key, Own { had, ours }))
        };
        Ok(text.lines().filter_map(own).collect())
    }

    fn write(&mut self) -> Result<(), String> {
        let file = self.file.clone().ok_or("there is no home to keep it in")?;
        let line = |(key, own): (&String, &Own)| {
            let had = own.had.as_deref().unwrap_or_default();
            format!("{key}\t{had}\t{}\n", own.ours.join("\t"))
        };
        let text: String = self.all()?.iter().map(line).collect();
        let write = || {
            std::fs::create_dir_all(file.parent().unwrap_or(&file))?;
            let new = file.with_extension("new");
            let mut to = File::create(&new)?;
            to.write_all(text.as_bytes())?;
            to.sync_all()?;
            std::fs::rename(new, &file)
        };
        write().map_err(|err: std::io::Error| format!("{}: {err}", file.display()))
    }

    /// Set `key` to `value`, and keep what there was, unless that is ours.
    fn set(&mut self, key: &'static str, value: &str) -> Result<(), String> {
        if self.told.get(key).is_some_and(|told| told == value) {
            return Ok(());
        }
        let now = gsettings(&["get", schema_of(key), key])?;
        let had = match self.all()?.remove(key) {
            Some(own) if own.ours.contains(&now) => own.had,
            _ => Some(now.clone()).filter(|now| usual(key).as_ref().ok() != Some(now)),
        };
        let ours = vec![value.to_owned(), now.clone()];
        let own = Own { had, ours };
        // Not before that is safe: there is nothing else that knows it.
        self.all()?.insert(key.to_owned(), own);
        self.write()?;
        if now != value {
            gsettings(&["set", schema_of(key), key, value])?;
        }
        if let Some(own) = self.all()?.get_mut(key) {
            own.ours.truncate(1);
        }
        self.told.insert(key, value.to_owned());
        self.write()
    }

    /// Have programs show our buttons in their own title bars, unless the user has chosen others.
    /// Once and for all: who has the usual ones after that wants those.
    fn set_buttons(&mut self) -> Result<(), String> {
        // With more than ours in it, it is not sure to have been done.
        let is_done = |own: &Own| own.ours.len() == 1;
        if self.told.contains_key(BUTTONS) || self.all()?.get(BUTTONS).is_some_and(is_done) {
            return Ok(());
        }
        let now = gsettings(&["get", schema_of(BUTTONS), BUTTONS])?;
        if now == USUAL_BUTTONS {
            return self.set(BUTTONS, OUR_BUTTONS);
        }
        self.told.insert(BUTTONS, now);
        Ok(())
    }

    /// What `key` would be without us.
    fn without(&mut self, key: &'static str) -> Result<String, String> {
        let now = gsettings(&["get", schema_of(key), key])?;
        match self.all()?.get(key) {
            Some(own) if own.ours.contains(&now) => own.had.clone().map_or_else(|| usual(key), Ok),
            _ => Ok(now),
        }
    }

    /// Have `key` be what it was before us, if it is ours.
    fn give_back(&mut self, key: &'static str) -> Result<(), String> {
        let Some(own) = self.all()?.get(key) else {
            return Ok(());
        };
        if own
            .ours
            .contains(&gsettings(&["get", schema_of(key), key])?)
        {
            match &own.had {
                Some(had) => gsettings(&["set", schema_of(key), key, had])?,
                None => gsettings(&["reset", schema_of(key), key])?,
            };
        }
        self.forget(key)
    }

    fn forget(&mut self, key: &'static str) -> Result<(), String> {
        self.told.remove(key);
        match self.all()?.remove(key) {
            Some(_) => self.write(),
            None => Ok(()),
        }
    }
}

/// What `key` is where nobody has set it.
fn usual(key: &str) -> Result<String, String> {
    let mut command = Command::new("gsettings");
    command.args(["get", schema_of(key), key]);
    // A store of its own, with nothing in it.
    said(command.env("GSETTINGS_BACKEND", "memory"))
}

/// `text` as GVariant writes it. In quotes it is no option either, whatever it begins with.
fn quoted(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut quoted = String::from(quote);
    for c in text.chars() {
        if c == '\\' || c == quote {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push(quote);
    quoted
}

/// The font as Pango is told of it. A family that ends in what may be a style is closed off by a
/// comma, or its last word would be taken for that.
fn font_name(family: &str, size: u32) -> String {
    /// Every word that Pango knows of a font, but for hyphens, which it passes over.
    const STYLES: &str = "normal roman oblique italic \
        smallcaps allsmallcaps petitecaps allpetitecaps unicase titlecaps \
        thin ultralight extralight light semilight demilight book regular medium semibold demibold \
        bold ultrabold extrabold heavy black ultraheavy extraheavy ultrablack extrablack \
        ultracondensed extracondensed condensed semicondensed \
        semiexpanded expanded extraexpanded ultraexpanded \
        notrotated south upsidedown north rotatedleft east rotatedright west";
    let last = family.rsplit(' ').next().unwrap_or_default();
    let last = last.to_lowercase().replace('-', "");
    let is_style = STYLES.split(' ').any(|style| style == last);
    let end = if is_style || last.parse::<f64>().is_ok() {
        ","
    } else {
        ""
    };
    format!("{family}{end} {size}")
}

/// What `gsettings` says, which has to be done within [`CALL_TIMEOUT`]: it waits for a service.
fn gsettings(args: &[&str]) -> Result<String, String> {
    said(Command::new("gsettings").args(args))
}

fn said(command: &mut Command) -> Result<String, String> {
    const LOOK_AGAIN: Duration = Duration::from_millis(20);
    command.stdin(Stdio::null());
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

#[cfg(test)]
mod tests {
    use super::*;

    // Mutation checks: leave a quote or a backslash as it is; leave the comma out, or always
    // have it.
    #[test]
    fn a_name_is_told_as_it_is() {
        for (name, is) in [
            ("Arc", "'Arc'"),
            ("-r", "'-r'"),
            ("Pat's", "\"Pat's\""),
            (r#"a'b"c"#, r#"'a\'b"c'"#),
            (r"a\b", r"'a\\b'"),
        ] {
            assert_eq!(quoted(name), is);
        }
        for (family, is) in [
            ("Inter", "Inter 11"),
            ("Noto Sans Black", "Noto Sans Black, 11"),
            ("Exo SemiBold", "Exo SemiBold, 11"),
            ("Exo Semi-Expanded", "Exo Semi-Expanded, 11"),
            ("Old West", "Old West, 11"),
            ("Old Upside-Down", "Old Upside-Down, 11"),
            ("Exo 2", "Exo 2, 11"),
        ] {
            assert_eq!(font_name(family, 11), is);
        }
    }
}
