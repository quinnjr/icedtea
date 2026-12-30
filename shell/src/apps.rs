//! Tells the programs that are not ours whether the user wants it light or dark, and the accent.
//!
//! There are three places where they look, and all tell them at once when it changes:
//!
//! - The settings portal, `org.freedesktop.appearance`: Firefox, Chromium, Qt from 6.5 on,
//!   libadwaita, and all that is in a sandbox. `xdg-desktop-portal` asks a backend for it, which
//!   is [`Portal`]; `session/launch/portal` has the files that say so.
//! - GNOME's settings: GTK outside of a sandbox. GTK 4 goes by `color-scheme`. GTK 3 only knows
//!   themes by their names, so with its own one it gets that or its dark version, and with any
//!   other the user has chosen that.
//! - A file for terminals: see [`crate::terminals`].
//!
//! In GNOME's settings are also the themes, the pointer and the font that the user has chosen in
//! ours. What they have not is left as it is there. One that is taken back, or not installed any
//! more, gives way to what the user had there before: see [`Kept`].

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{ErrorKind, Read, Write as _};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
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

/// The unit of the shell sets it: only in a session of ours are GNOME's settings ours to change,
/// and the user's terminals.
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
/// nor a disk may hold up what the shell itself looks like.
pub struct Apps {
    portal: Sender<News>,
    gsettings: Option<Sender<Told>>,
    terminals: Option<Sender<ColorScheme>>,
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
        let is_ours = std::env::var_os(SETS_GSETTINGS).is_some();
        let gsettings = is_ours.then(|| {
            let (tx, told) = mpsc::channel();
            spawn("look-gsettings", move || {
                keep_gsettings(&told, Kept::usual_file(), LIMITS)
            });
            let installed = tx.clone();
            spawn("look-installed", move || {
                crate::watch::roots(|| installed.send(Told::Installed).is_ok());
            });
            tx
        });
        let terminals = is_ours.then(|| {
            let (tx, told) = mpsc::channel();
            spawn("look-terminals", move || crate::terminals::keep(&told));
            tx
        });
        Apps {
            portal,
            gsettings,
            terminals,
        }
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
        if let Some(terminals) = &self.terminals {
            let _ = terminals.send(look.scheme);
        }
    }
}

/// Have `file` be `text`, or stay as it is.
pub(crate) fn replace(file: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(file.parent().unwrap_or(file))?;
    let new = file.with_extension("new");
    let mut to = File::create(&new)?;
    to.write_all(text.as_bytes())?;
    to.sync_all()?;
    std::fs::rename(new, file)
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

/// How long things may take.
#[derive(Clone, Copy)]
struct Limits {
    /// One call of `gsettings`, which waits for a service that writes to the disk.
    call: Duration,
    /// The pause after what failed, and the longest it gets while that goes on.
    pause: Duration,
    longest: Duration,
}

const LIMITS: Limits = Limits {
    call: CALL_TIMEOUT,
    pause: Duration::from_secs(1),
    longest: Duration::from_secs(300),
};

/// Have GNOME's settings be the last of what is `told`, as far as it is installed. What fails is
/// tried again, less and less often, and at once if there is news. Once all is done, or refused
/// for long enough, it waits.
fn keep_gsettings(told: &Receiver<Told>, file: Option<PathBuf>, limits: Limits) {
    let mut wish = None;
    let mut is_set = None;
    let mut kept = Kept::new(file, limits.call);
    let mut pause = None;
    loop {
        let first = match pause {
            None => told.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(pause) => told.recv_timeout(pause),
        };
        if matches!(first, Err(RecvTimeoutError::Disconnected)) {
            return;
        }
        for one in first.into_iter().chain(told.try_iter()) {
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
            Ok(()) => {
                if pause.take().is_some() {
                    tracing::info!("GTK programs have heard of all that is chosen");
                }
                Some(wanted)
            }
            Err(err) => {
                pause = match pause {
                    // Another try after so long is only for what may be slow. What is refused, or
                    // not there, will be with the next news.
                    Some(last) if last >= limits.longest && !kept.program.is_stuck.get() => {
                        tracing::warn!(err, "GTK programs are not told before the next change");
                        None
                    }
                    Some(last) => Some((last * 2).min(limits.longest)),
                    None => {
                        tracing::warn!(err, "GTK programs do not hear of all that is chosen yet");
                        Some(limits.pause)
                    }
                };
                None
            }
        };
    }
}

const SCHEMA: &str = "org.gnome.desktop.interface";
const THEME: &str = "gtk-theme";
/// Which buttons a program has that draws its own title bar: by itself no more than one to close.
/// As in our own they are on the right.
const BUTTONS: &str = "button-layout";
const USUAL_BUTTONS: &str = "'appmenu:close'";
const OUR_BUTTONS: &str = "':minimize,maximize,close'";
/// Ours before a window could be minimized.
const OLD_BUTTONS: &str = "':maximize,close'";

/// Where `key` is.
fn schema_of(key: &str) -> &'static str {
    if key == BUTTONS {
        "org.gnome.desktop.wm.preferences"
    } else {
        SCHEMA
    }
}

/// What [`SCHEMA`] is to have. The buttons go by nothing that is chosen.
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
        kept.program.is_stuck.set(false);
        // Either schema may be missing without the other.
        self.set_look(kept).and(kept.set_buttons())
    }

    fn set_look(&self, kept: &mut Kept) -> Result<(), String> {
        let (scheme, usual) = match self.scheme {
            ColorScheme::Dark => ("prefer-dark", "'Adwaita-dark'"),
            ColorScheme::Light => ("prefer-light", "'Adwaita'"),
        };
        kept.program.run(&["set", SCHEMA, "color-scheme", scheme])?;
        let mut done = match &self.theme {
            Some(theme) => kept.set(THEME, theme).or_else(|err| {
                if is_own_of_gtk(&kept.program.get(THEME)?) {
                    kept.put(THEME, Some(usual))?;
                }
                Err(err)
            }),
            None => {
                let it = kept.without(THEME).or_else(|_| kept.program.get(THEME));
                it.and_then(|it| {
                    if is_own_of_gtk(&it) {
                        kept.put(THEME, Some(usual))?;
                        kept.forget(THEME)
                    } else {
                        kept.give_back(THEME)
                    }
                })
            }
        };
        for (key, value) in &self.others {
            done = done.and(match value {
                Some(value) => kept.set(key, value),
                None => kept.give_back(key),
            });
        }
        done
    }
}

/// Whether the theme `name`, as it is read, is GTK's own, which goes with the mode.
fn is_own_of_gtk(name: &str) -> bool {
    matches!(name.trim_matches('\''), "Adwaita" | "Adwaita-dark")
}

/// What was there before we set a key.
#[derive(Clone, Debug, Default, PartialEq)]
struct Own {
    /// The user's value, if it is another than the key has by itself.
    had: Option<String>,
    /// What we set. While that is not sure to have been done it is also all that may be there
    /// instead: a call that is given up may still be served, later.
    ours: Vec<String>,
}

impl Own {
    /// `value` may be there as well from now on. The first one stands for itself: with another
    /// after it, be it the same, it is not sure.
    fn may_be(&mut self, value: String) {
        if !self.ours.iter().skip(1).any(|one| *one == value) {
            self.ours.push(value);
        }
    }

    fn is_sure(&self) -> bool {
        self.ours.len() <= 1
    }
}

/// The values that are the user's own, in a file: whoever takes a choice back gets them again,
/// also if the shell was not there then.
struct Kept {
    program: Gsettings,
    file: Option<PathBuf>,
    /// By key. Nothing until the file is read.
    all: Option<BTreeMap<String, Own>>,
    /// What is sure to have been set since the start.
    told: HashMap<&'static str, String>,
}

impl Kept {
    fn new(file: Option<PathBuf>, limit: Duration) -> Kept {
        let program = Gsettings {
            limit,
            is_stuck: Cell::new(false),
        };
        Kept {
            program,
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
        replace(&file, &text).map_err(|err| format!("{}: {err}", file.display()))
    }

    /// Set `key` to `value`, and keep what there was, unless that is ours.
    fn set(&mut self, key: &'static str, value: &str) -> Result<(), String> {
        if self.told.get(key).is_some_and(|told| told == value) {
            return Ok(());
        }
        self.told.remove(key);
        let now = self.program.get(key)?;
        self.set_from(key, value, now)
    }

    /// [`Kept::set`] for a key that is `now` that.
    fn set_from(&mut self, key: &'static str, value: &str, now: String) -> Result<(), String> {
        let own = self.all()?.remove(key);
        // What was given up before may still come.
        let maybe = own.as_ref().filter(|own| !own.is_sure());
        let maybe = maybe.map(|own| own.ours.clone()).unwrap_or_default();
        let is_sure = maybe.is_empty();
        let had = match own {
            Some(own) if own.ours.contains(&now) => own.had,
            _ => self.theirs(key, &now),
        };
        let ours = vec![value.to_owned()];
        let mut own = Own { had, ours };
        for one in maybe.into_iter().chain([now.clone()]) {
            own.may_be(one);
        }
        // Not before that is safe: there is nothing else that knows it.
        self.all()?.insert(key.to_owned(), own);
        self.write()?;
        // One after the other is served: after this, nothing from before comes any more.
        if now != value || !is_sure {
            self.program.run(&["set", schema_of(key), key, value])?;
        }
        if let Some(own) = self.all()?.get_mut(key) {
            own.ours.truncate(1);
        }
        self.told.insert(key, value.to_owned());
        self.write()
    }

    /// `now` as what the user has set, or nothing if `key` has that by itself.
    fn theirs(&self, key: &str, now: &str) -> Option<String> {
        let is_usual = self.program.usual(key).is_ok_and(|usual| usual == now);
        (!is_usual).then(|| now.to_owned())
    }

    /// Have `key` be `value`, which is not ours, or what it is by itself.
    fn put(&mut self, key: &'static str, value: Option<&str>) -> Result<(), String> {
        self.told.remove(key);
        // If the file cannot be read, nothing is ours.
        let own = self.all().ok().and_then(|all| all.get_mut(key));
        if let Some(own) = own {
            // Until it is sure to be done, either may be there.
            let value = value.map(str::to_owned);
            if let Some(value) = value.or_else(|| own.ours.first().cloned()) {
                own.may_be(value);
            }
            self.write()?;
        }
        let done = match value {
            Some(value) => self.program.run(&["set", schema_of(key), key, value]),
            None => self.program.run(&["reset", schema_of(key), key]),
        };
        done.map(drop)
    }

    /// What `key` is, and what is kept of it. What somebody has set since a call that was given up
    /// is theirs from now on: it has to be put there once more, after what may still come of that,
    /// and is then no longer told from what is ours.
    fn look(&mut self, key: &'static str) -> Result<(String, Option<Own>), String> {
        let now = self.program.get(key)?;
        let own = self.all()?.get(key);
        if own.is_some_and(|own| !own.is_sure() && !own.ours.contains(&now)) {
            let had = self.theirs(key, &now);
            if let Some(own) = self.all()?.get_mut(key) {
                own.had = had;
            }
        }
        let own = self.all()?.get(key).cloned();
        Ok((now, own))
    }

    /// Have programs show our buttons in their own title bars, unless the user has chosen others.
    /// Once and for all: who has the usual ones after that wants those. It is not done before a
    /// call is through, and the first of `ours` is what the next one is for. Who still has our old
    /// ones gets the new ones.
    fn set_buttons(&mut self) -> Result<(), String> {
        let own = self.all()?.get(BUTTONS).cloned();
        // A user who has chosen just those has them in `had` as well.
        let is_old = own.as_ref().is_some_and(|own| {
            let first = own.ours.first();
            first.is_some_and(|it| it == OLD_BUTTONS) && own.had.as_ref() != first
        });
        let is_sure = own.as_ref().is_some_and(Own::is_sure);
        if is_sure && !is_old {
            return Ok(());
        }
        let now = self.program.get(BUTTONS)?;
        let value = match own {
            Some(own) if own.ours.contains(&now) => match is_old {
                true => OUR_BUTTONS.to_owned(),
                false => own.ours[0].clone(),
            },
            // They have others by now, and keep them, also if they choose the old ones after that.
            Some(mut own) if is_sure => {
                own.ours = vec![now];
                self.all()?.insert(BUTTONS.to_owned(), own);
                return self.write();
            }
            // Set by the user since a call that was given up. It is put there once more, after
            // what may still come of that.
            Some(mut own) => {
                let given_up = own.ours[0].clone();
                // If the last call was not for those, and they are there again, it is by the user.
                own.ours.retain(|one| one != USUAL_BUTTONS);
                own.may_be(given_up);
                self.all()?.insert(BUTTONS.to_owned(), own);
                now.clone()
            }
            None if now == USUAL_BUTTONS => OUR_BUTTONS.to_owned(),
            // Theirs from the start. That is on record too, or the usual ones after them would be
            // taken for untouched.
            None => {
                let own = Own {
                    had: Some(now.clone()),
                    ours: vec![now],
                };
                self.all()?.insert(BUTTONS.to_owned(), own);
                return self.write();
            }
        };
        self.set_from(BUTTONS, &value, now)
    }

    /// What `key` would be without us.
    fn without(&mut self, key: &'static str) -> Result<String, String> {
        match self.look(key)? {
            (now, Some(own)) if own.ours.contains(&now) => match own.had {
                Some(had) => Ok(had),
                None => self.program.usual(key),
            },
            (now, _) => Ok(now),
        }
    }

    /// Have `key` be what it was before us, if it is ours or may still become so.
    fn give_back(&mut self, key: &'static str) -> Result<(), String> {
        if !self.all()?.contains_key(key) {
            return Ok(());
        }
        let (now, own) = self.look(key)?;
        if let Some(own) = own
            && (own.ours.contains(&now) || !own.is_sure())
        {
            self.put(key, own.had.as_deref())?;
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

/// The program of that name, which has to be done within the `limit`: it waits for a service.
struct Gsettings {
    limit: Duration,
    /// It was not, and nobody waits for it again before the next try.
    is_stuck: Cell<bool>,
}

impl Gsettings {
    fn get(&self, key: &str) -> Result<String, String> {
        self.run(&["get", schema_of(key), key])
    }

    /// What `key` is where nobody has set it.
    fn usual(&self, key: &str) -> Result<String, String> {
        let mut command = Command::new("gsettings");
        command.args(["get", schema_of(key), key]);
        // A store of its own, with nothing in it.
        self.said(command.env("GSETTINGS_BACKEND", "memory"))
    }

    fn run(&self, args: &[&str]) -> Result<String, String> {
        let said = self.said(Command::new("gsettings").args(args));
        said.map_err(|err| format!("gsettings {}: {err}", args.join(" ")))
    }

    fn said(&self, command: &mut Command) -> Result<String, String> {
        if self.is_stuck.get() {
            return Err("it did not end before".to_string());
        }
        let said = said(command, self.limit).map_err(|err| err.to_string())?;
        said.unwrap_or_else(|| {
            self.is_stuck.set(true);
            Err("it does not end".to_string())
        })
    }
}

/// What `command` says, or its complaint. Nothing if it does not end within the `limit`.
fn said(command: &mut Command, limit: Duration) -> std::io::Result<Option<Result<String, String>>> {
    const LOOK_AGAIN: Duration = Duration::from_millis(20);
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let begun = Instant::now();
    // It says a line at most, for which nobody has to read along.
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        #[cfg(test)]
        let limit = tests::limit_of(&child, begun, limit);
        if begun.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(LOOK_AGAIN);
    };
    Ok(Some(match status.success() {
        true => Ok(there_is(child.stdout.take())?),
        false => Err(there_is(child.stderr.take())?),
    }))
}

/// What is in `pipe` by now. Its end may never come: whoever the program has started may have the
/// other end as well.
fn there_is(pipe: Option<impl Read + AsFd>) -> std::io::Result<String> {
    const MOST: usize = 64 << 10;
    let mut said = Vec::new();
    if let Some(mut pipe) = pipe {
        rustix::fs::fcntl_setfl(&pipe, rustix::fs::OFlags::NONBLOCK)?;
        let mut some = [0; 4096];
        while said.len() < MOST {
            match pipe.read(&mut some) {
                Ok(0) => break,
                Ok(read) => said.extend_from_slice(&some[..read]),
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
    }
    Ok(String::from_utf8_lossy(&said).trim().to_string())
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

    /// Notes what it is asked for, and when, and keeps a value for each key in a file beside it.
    /// What a call does about one of the files `*.stuck` that is there it does until that is gone.
    const FAKE: &str = r#"#!/bin/sh
case $3 in
    button-layout) schema=org.gnome.desktop.wm.preferences;;
    *) schema=org.gnome.desktop.interface;;
esac
if [ "$2" != "$schema" ]; then echo "No such key" >&2; exit 1; fi
if [ "$GSETTINGS_BACKEND" = memory ]; then
    if [ "$3" = button-layout ]; then echo "'appmenu:close'"; else echo "'Usual'"; fi
    exit
fi
# Before it is noted: whoever has read that may take the file away.
stuck=
if mv "$0.once.stuck" "$0.was" 2> /dev/null; then stuck=before; fi
if [ -e "$0.all.stuck" ]; then stuck=before; fi
case "$1 $3" in
    "set button-layout") if [ -e "$0.buttons.stuck" ]; then stuck=before; fi;;
    "set gtk-theme") if [ -e "$0.theme.stuck" ]; then stuck=before; fi;;
esac
# It is served though nobody waits for that any more.
case "$1 $3" in "set gtk-theme" | "reset gtk-theme")
    if [ -e "$0.late.stuck" ]; then stuck=after; fi;;
esac
echo "$@" >> "$0.asked"
date +%s%N >> "$0.times"
if [ "$stuck" = before ]; then : > "$0.$$.sleeps"; exec sleep 1000; fi
if [ -e "$0.no.stuck" ]; then echo "No such schema" >&2; exit 1; fi
if [ -e "$0.$2.stuck" ]; then echo "No such schema" >&2; exit 1; fi
case $1 in
    get) cat "$0.$3";;
    set) printf '%s\n' "$4" > "$0.$3";;
    reset) echo "'Usual'" > "$0.$3";;
esac
if [ "$stuck" = after ]; then : > "$0.$$.sleeps"; exec sleep 1000; fi
"#;

    struct Fake {
        home: tempfile::TempDir,
        tell: Sender<Told>,
        thread: std::thread::JoinHandle<()>,
    }

    const WAIT: Duration = Duration::from_secs(20);
    /// A pause that no test waits for.
    const NEVER: Duration = Duration::from_secs(3600);

    /// When the call of `child`, which has `begun` then, is given up. The `limit` counts from where
    /// the stand-in is stuck. Until then it has all the time there is: it may be slow to start.
    pub(super) fn limit_of(
        child: &std::process::Child,
        begun: Instant,
        limit: Duration,
    ) -> Duration {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let sleeps = home.join(format!("bin/gsettings.{}.sleeps", child.id()));
        let since = std::fs::metadata(sleeps).and_then(|it| it.modified());
        match since {
            Ok(since) => {
                (begun.elapsed() + limit).saturating_sub(since.elapsed().unwrap_or_default())
            }
            Err(_) => limit.max(WAIT),
        }
    }

    impl Fake {
        /// With the file `stuck` there from the start, and buttons that the user has chosen. A call
        /// that is stuck is given up after `call` ms.
        fn start(stuck: &str, call: u64, pause: Duration, longest: Duration) -> Fake {
            Fake::with_buttons("'close:'", stuck, call, pause, longest)
        }

        fn with_buttons(
            buttons: &str,
            stuck: &str,
            call: u64,
            pause: Duration,
            longest: Duration,
        ) -> Fake {
            use std::os::unix::fs::PermissionsExt as _;
            let home = tempfile::tempdir().expect("a directory");
            let at = |path: &str| home.path().join(path);
            let bin = at("bin");
            std::fs::create_dir(&bin).expect("a dir");
            std::fs::write(bin.join("gsettings"), FAKE).expect("the program");
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(bin.join("gsettings"), mode).expect("it can be run");
            for theme in ["Arc", "Arc-Dark"] {
                let dir = at(&format!("data/themes/{theme}/gtk-3.0"));
                std::fs::create_dir_all(&dir).expect("a dir");
                std::fs::write(dir.join("gtk.css"), "").expect("a sheet");
            }
            let path = std::env::var("PATH").unwrap_or_default();
            // SAFETY: each test has a process of its own, and this one no other thread now.
            unsafe {
                std::env::set_var("PATH", format!("{}:{path}", bin.display()));
                std::env::set_var("HOME", home.path());
                std::env::set_var("XDG_DATA_HOME", at("data"));
                std::env::set_var("XDG_DATA_DIRS", at("none"));
                std::env::remove_var("GSETTINGS_BACKEND");
            }
            let (tell, told) = mpsc::channel();
            let (kept, limits) = (
                at("kept"),
                Limits {
                    call: Duration::from_millis(call),
                    pause,
                    longest,
                },
            );
            let file = |name: &str| bin.join(format!("gsettings.{name}"));
            std::fs::write(file("gtk-theme"), "'Own'\n").expect("a value");
            std::fs::write(file("font-name"), "'Usual'\n").expect("a value");
            std::fs::write(file("button-layout"), format!("{buttons}\n")).expect("a value");
            if !stuck.is_empty() {
                std::fs::write(file(stuck), "").expect("a file");
            }
            let thread = std::thread::Builder::new().name("keeps".into());
            let thread = thread.spawn(move || keep_gsettings(&told, Some(kept), limits));
            let thread = thread.expect("a thread");
            Fake { home, tell, thread }
        }

        fn file(&self, name: &str) -> PathBuf {
            self.home.path().join(format!("bin/gsettings.{name}"))
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.file(name)).unwrap_or_default()
        }

        fn wish(&self, scheme: ColorScheme, gtk: Option<&str>, font: Option<&str>) {
            let themes = Themes {
                gtk: gtk.map(str::to_owned),
                font: font.map(str::to_owned),
                ..Themes::default()
            };
            let wish = Wish { scheme, themes };
            self.tell.send(Told::Wish(wish)).expect("it listens");
        }

        fn wait(&self, name: &str, is_it: impl Fn(&str) -> bool) {
            let begun = Instant::now();
            while !is_it(&self.read(name)) {
                let all = self.read("asked");
                assert!(begun.elapsed() < WAIT, "{name}: {}\n{all}", self.read(name));
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn wait_kept(&self, is_it: impl Fn(&str) -> bool) {
            let begun = Instant::now();
            let kept = || std::fs::read_to_string(self.home.path().join("kept"));
            while !is_it(&kept().unwrap_or_default()) {
                assert!(begun.elapsed() < WAIT, "{kept:?}", kept = kept());
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn is(&self, key: &str, wanted: &str) {
            self.wait(key, |is| is.trim() == wanted);
        }

        /// Wait until nothing is ours any more but the buttons, which are on record for good.
        fn is_theirs(&self, key: &str, wanted: &str) {
            self.wait_kept(|kept| kept.lines().all(|line| line.starts_with(BUTTONS)));
            self.is(key, wanted);
        }

        /// How often its thread has gone to sleep.
        fn sleeps(&self) -> String {
            let threads = std::fs::read_dir("/proc/self/task").expect("the threads");
            let of = |name: &str, dir: &std::path::Path| std::fs::read_to_string(dir.join(name));
            let mut threads = threads.flatten().map(|it| it.path());
            let own = threads.find(|it| of("comm", it).is_ok_and(|name| name == "keeps\n"));
            let status = of("status", &own.expect("its thread")).expect("its status");
            let count = status.lines().find(|it| it.starts_with("voluntary_ctxt"));
            count.expect("a count").to_owned()
        }

        /// How often it was `asked` that.
        fn count(&self, asked: &str) -> usize {
            self.read("asked").matches(asked).count()
        }

        fn wait_asked(&self, asked: &str, times: usize) {
            self.wait("asked", |all| all.matches(asked).count() >= times);
        }

        /// Before another one: the variables are for all of the process.
        fn end(self) {
            drop(self.tell);
            self.thread.join().expect("it ended");
        }

        fn free(&self, stuck: &str) {
            std::fs::remove_file(self.file(stuck)).expect("it is there");
        }
    }

    // Mutation checks: wait for news after a failure; try again though all is done.
    #[test]
    fn what_fails_once_is_tried_again_and_then_no_more() {
        let pause = Duration::from_millis(100);
        let fake = Fake::start("once.stuck", 1000, pause, pause);
        fake.wish(ColorScheme::Dark, None, Some("Inter"));
        fake.is("font-name", "'Inter 11'");
        assert!(fake.count("prefer-dark") >= 2);
        // The buttons are the last.
        fake.wait_kept(|kept| kept.contains(BUTTONS));
        // All that is still to come of it.
        std::thread::sleep(Duration::from_millis(500));
        let before = (fake.read("asked"), fake.sleeps());
        std::thread::sleep(pause * 10);
        assert_eq!((fake.read("asked"), fake.sleeps()), before);
    }

    // Mutation checks: do not have the pause grow; have it grow for ever; do not look whether
    // anybody is there in a pause.
    #[test]
    fn what_always_fails_is_tried_less_and_less_often() {
        let ms = Duration::from_millis;
        let fake = Fake::start("all.stuck", 100, ms(100), ms(400));
        fake.wish(ColorScheme::Dark, Some("Arc"), Some("Inter"));
        fake.wait("times", |all| all.lines().count() >= 9);
        let times = fake.read("times");
        let times: Vec<u64> = times
            .lines()
            .map(|it| it.parse().expect("a time"))
            .collect();
        let gaps = times
            .windows(2)
            .map(|two| ms((two[1] - two[0]) / 1_000_000));
        let gaps: Vec<Duration> = gaps.collect();
        for (gap, pause) in gaps.iter().zip([100, 200, 400, 400, 400, 400, 400, 400]) {
            // The program notes the time before it is stuck, and is given up 100 ms after that.
            assert!(*gap + ms(20) >= ms(100 + pause), "{gap:?} for {pause}");
        }
        // It would be 3.2 s and more by now. One start may be slow, but not each of them.
        assert!(gaps[5..].iter().any(|gap| *gap < ms(3000)), "{gaps:?}");
        // One call each time, and always the same one.
        let asked = fake.read("asked");
        assert!(
            asked
                .lines()
                .all(|it| it.ends_with("color-scheme prefer-dark")),
            "{asked}"
        );
        let Fake { home, tell, thread } = fake;
        let begun = Instant::now();
        drop(tell);
        thread.join().expect("it ended");
        assert!(begun.elapsed() < WAIT);
        drop(home);
    }

    // Mutation checks: go on for ever; stop for good; stop before the pause is as long as it gets.
    #[test]
    fn what_is_refused_is_left_until_there_is_news() {
        let ms = Duration::from_millis;
        let fake = Fake::start("no.stuck", 5000, ms(100), ms(400));
        fake.wish(ColorScheme::Dark, None, None);
        // At once, and after 100, 200 and 400 ms.
        fake.wait_asked("prefer-dark", 4);
        // The buttons are the last each time.
        fake.wait_asked("button-layout", 4);
        std::thread::sleep(ms(500));
        let sleeps = fake.sleeps();
        std::thread::sleep(ms(1500));
        assert_eq!((fake.count("prefer-dark"), fake.sleeps()), (4, sleeps));
        fake.wish(ColorScheme::Light, None, None);
        fake.wait_asked("prefer-light", 2);
        fake.free("no.stuck");
        fake.is("color-scheme", "prefer-light");
    }

    /// While a call that gives theirs back is not served, somebody sets another value. That is
    /// theirs from then on, however often it takes to have it there for good.
    // Mutation checks: leave what they had as it was, for GTK's own theme or for any other; keep a
    // value once more with each try; note only after a call what it may do; set what is there by
    // itself.
    #[test]
    fn what_is_set_in_between_is_theirs() {
        let fake = Fake::start("", 200, NEVER, NEVER);
        let set = |theme: &str| format!("set org.gnome.desktop.interface gtk-theme {theme}\n");
        let write = |name: &str, text: &str| std::fs::write(fake.file(name), text).expect("a file");
        let kept = || std::fs::read_to_string(fake.home.path().join("kept")).expect("a file");
        let give_back = |theme: &str| {
            let before = fake.count(&set(theme));
            fake.wish(ColorScheme::Light, None, None);
            fake.wait_asked(&set(theme), before + 1);
        };
        for theirs in ["'X'", "'Adwaita'"] {
            for is_another_chosen in [false, true] {
                write("gtk-theme", "'Own'\n");
                fake.wish(ColorScheme::Light, Some("Arc"), None);
                fake.is("gtk-theme", "'Arc'");
                write("theme.stuck", "");
                for _ in 0..2 {
                    give_back("'Own'");
                    // It is there before the call is through, and not once more for the second.
                    let buttons = "button-layout\t'close:'\t'close:'\n";
                    let theme = "gtk-theme\t'Own'\t'Arc'\t'Own'\n";
                    assert_eq!(kept(), format!("{buttons}{theme}"));
                }
                write("gtk-theme", &format!("{theirs}\n"));
                give_back(theirs);
                fake.free("theme.stuck");
                if is_another_chosen {
                    fake.wish(ColorScheme::Light, Some("Arc-Dark"), None);
                    fake.is("gtk-theme", "'Arc-Dark'");
                }
                fake.wish(ColorScheme::Light, None, None);
                fake.is_theirs("gtk-theme", theirs);
            }
        }
        // Where nobody had set it nobody has after it.
        write("gtk-theme", "'Usual'\n");
        fake.wish(ColorScheme::Light, Some("Arc"), None);
        fake.is("gtk-theme", "'Arc'");
        write("late.stuck", "");
        fake.wish(ColorScheme::Light, None, None);
        fake.is("gtk-theme", "'Usual'");
        fake.free("late.stuck");
        fake.wish(ColorScheme::Light, None, None);
        fake.is_theirs("gtk-theme", "'Usual'");
        assert_eq!(fake.count(&set("'Usual'")), 0);
    }

    /// It is not waited for the end of a pause, and what was wished in between is passed over.
    // Mutation checks: sleep through the pause; take one wish after the other.
    #[test]
    fn a_new_wish_does_not_wait() {
        let fake = Fake::start("all.stuck", 1000, NEVER, NEVER);
        fake.wish(ColorScheme::Dark, None, None);
        fake.wait_asked("prefer-dark", 1);
        fake.wish(ColorScheme::Dark, None, Some("First"));
        fake.wish(ColorScheme::Dark, None, Some("Second"));
        fake.wait_asked("prefer-dark", 2);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(fake.count("prefer-dark"), 2, "it is in the pause");
        fake.free("all.stuck");
        fake.wish(ColorScheme::Light, None, Some("Third"));
        fake.is("font-name", "'Third 11'");
        fake.is("color-scheme", "prefer-light");
        assert_eq!(fake.count("First") + fake.count("Second"), 0);
    }

    /// Whether a call that was given up is served at once, later or never, what the user had
    /// comes back, and what is chosen is there in the end.
    // Mutation checks: keep only the last value as ours; take what is there for done though
    // another call may still be served; believe what was told before a call that failed; go on
    // with the rest after a call that does not end.
    #[test]
    fn what_is_half_done_is_not_taken_for_the_users() {
        let fake = Fake::start("late.stuck", 200, NEVER, NEVER);
        // It is done, and nobody was told.
        fake.wish(ColorScheme::Light, Some("Arc"), None);
        fake.is("gtk-theme", "'Arc'");
        fake.wish(ColorScheme::Dark, None, None);
        fake.is("gtk-theme", "'Own'");
        fake.free("late.stuck");
        fake.wish(ColorScheme::Light, None, None);
        fake.is_theirs("gtk-theme", "'Own'");

        // Two are given up, and it is the first of them that comes late.
        std::fs::write(fake.file("theme.stuck"), "").expect("a file");
        fake.wish(ColorScheme::Light, Some("Arc"), Some("Inter"));
        fake.wait_asked("set org.gnome.desktop.interface gtk-theme 'Arc'\n", 2);
        fake.wish(ColorScheme::Dark, Some("Arc"), Some("Inter"));
        fake.wait_asked("gtk-theme 'Arc-Dark'", 1);
        // Nor is the rest waited for, which would take as long each.
        assert_eq!(fake.count("font-name"), 0);
        std::fs::write(fake.file("gtk-theme"), "'Arc'\n").expect("a value");
        fake.free("theme.stuck");
        fake.wish(ColorScheme::Dark, None, None);
        fake.is_theirs("gtk-theme", "'Own'");

        // Another one is given up, and comes late, after the one before is chosen again.
        fake.wish(ColorScheme::Light, Some("Arc"), None);
        fake.is("gtk-theme", "'Arc'");
        std::fs::write(fake.file("theme.stuck"), "").expect("a file");
        let dark = fake.count("gtk-theme 'Arc-Dark'");
        fake.wish(ColorScheme::Dark, Some("Arc"), None);
        fake.wait_asked("gtk-theme 'Arc-Dark'", dark + 1);
        fake.free("theme.stuck");
        let arc = "set org.gnome.desktop.interface gtk-theme 'Arc'\n";
        let before = fake.count(arc);
        fake.wish(ColorScheme::Light, Some("Arc"), None);
        fake.wait_asked(arc, before + 1);

        // To take it back fails, and then it is chosen again: it is told once more.
        fake.wish(ColorScheme::Light, Some("Arc"), None);
        fake.is("gtk-theme", "'Arc'");
        std::fs::write(fake.file("theme.stuck"), "").expect("a file");
        let own = "gtk-theme 'Own'";
        let before = fake.count(own);
        fake.wish(ColorScheme::Light, None, None);
        fake.wait_asked(own, before + 1);
        fake.free("theme.stuck");
        let before = fake.count(arc);
        fake.wish(ColorScheme::Light, Some("Arc"), None);
        fake.wait_asked(arc, before + 1);
        fake.wish(ColorScheme::Light, None, None);
        fake.is_theirs("gtk-theme", "'Own'");
    }

    const WM: &str = "org.gnome.desktop.wm.preferences";

    fn sets_buttons(buttons: &str) -> String {
        format!("set {WM} button-layout {buttons}\n")
    }

    /// The buttons are there by themselves after a call for them that did not end, and are not
    /// touched any more then, by no choice and by no other start.
    // Mutation checks: take a call for done that was given up; wait for news after it; set them
    // each time; give them back with the theme.
    #[test]
    fn buttons_that_are_not_set_at_once_are_tried_again() {
        let pause = Duration::from_millis(200);
        let fake = Fake::with_buttons(USUAL_BUTTONS, "buttons.stuck", 500, pause, pause);
        let kept = || std::fs::read_to_string(fake.home.path().join("kept")).unwrap_or_default();
        fake.wish(ColorScheme::Dark, Some("Arc"), None);
        fake.wait_asked(&sets_buttons(OUR_BUTTONS), 2);
        // The rest did not wait for it.
        assert_eq!(fake.read("gtk-theme"), "'Arc-Dark'\n");
        let not_sure = format!("button-layout\t\t{OUR_BUTTONS}\t");
        assert!(kept().starts_with(&not_sure), "{}", kept());
        fake.free("buttons.stuck");
        fake.is("button-layout", OUR_BUTTONS);
        let sure = format!("button-layout\t\t{OUR_BUTTONS}\n");
        fake.wait_kept(|kept| kept.starts_with(&sure));

        let before = fake.count("button-layout");
        std::fs::write(fake.file("button-layout"), USUAL_BUTTONS).expect("a value");
        fake.wish(ColorScheme::Light, None, None);
        fake.is("gtk-theme", "'Own'");
        fake.wish(ColorScheme::Dark, None, Some("Inter"));
        fake.is("font-name", "'Inter 11'");
        std::thread::sleep(pause * 3);
        assert_eq!(fake.count("button-layout"), before);
        assert_eq!(fake.read("button-layout"), USUAL_BUTTONS);
        assert!(kept().starts_with(&sure), "{}", kept());
    }

    /// While a call for the buttons is not served, the user chooses some. Those are there in the
    /// end, whatever comes of that call and however often they change them, and it is done.
    // Mutation checks: set ours over them; leave theirs without another call; take the usual ones
    // for untouched after others were seen; forget that it is done.
    #[test]
    fn buttons_that_are_chosen_in_between_stay() {
        let fake = Fake::with_buttons(USUAL_BUTTONS, "buttons.stuck", 500, NEVER, NEVER);
        let write = |buttons: &str| {
            std::fs::write(fake.file("button-layout"), format!("{buttons}\n")).expect("a value");
        };
        let mut scheme = ColorScheme::Light;
        let mut news = || {
            scheme = match scheme {
                ColorScheme::Light => ColorScheme::Dark,
                ColorScheme::Dark => ColorScheme::Light,
            };
            fake.wish(scheme, None, None);
        };
        let tries = |buttons: &str, times: usize| fake.wait_asked(&sets_buttons(buttons), times);
        news();
        tries(OUR_BUTTONS, 1);
        write("'X:'");
        news();
        tries("'X:'", 1);
        // Ours come late.
        write(OUR_BUTTONS);
        news();
        tries("'X:'", 2);
        write(USUAL_BUTTONS);
        news();
        tries(USUAL_BUTTONS, 1);
        write("'X:'");
        news();
        tries(USUAL_BUTTONS, 2);
        write("'Y:'");
        news();
        tries("'Y:'", 1);
        write(OUR_BUTTONS);
        fake.free("buttons.stuck");
        news();
        fake.is("button-layout", "'Y:'");
        fake.wait_kept(|kept| kept.contains("'Y:'\t'Y:'\n"));
        assert_eq!(fake.count(&sets_buttons(OUR_BUTTONS)), 1);

        write(USUAL_BUTTONS);
        let before = fake.count("button-layout");
        news();
        fake.wish(ColorScheme::Dark, None, Some("Inter"));
        fake.is("font-name", "'Inter 11'");
        assert_eq!(fake.count("button-layout"), before);
    }

    /// Who has our old buttons gets the new ones, and nobody else does who has them on record.
    // Mutation checks: take the old ones for done; set the new ones whatever is there, or over the
    // user's own; forget what they had; leave the record as it is.
    #[test]
    fn old_buttons_of_ours_give_way_to_the_new_ones() {
        let old = OLD_BUTTONS;
        let theirs = format!("{old}\t{old}");
        for (record, now, record_after, after) in [
            (
                format!("'Had:'\t{old}"),
                old,
                format!("'Had:'\t{OUR_BUTTONS}"),
                OUR_BUTTONS,
            ),
            // It was not sure to have been done.
            (
                format!("\t{old}\t{USUAL_BUTTONS}"),
                old,
                format!("\t{OUR_BUTTONS}"),
                OUR_BUTTONS,
            ),
            (
                format!("\t{old}\t{USUAL_BUTTONS}"),
                USUAL_BUTTONS,
                format!("\t{OUR_BUTTONS}"),
                OUR_BUTTONS,
            ),
            // It was, and nobody was told.
            (
                format!("\t{OUR_BUTTONS}\t{USUAL_BUTTONS}"),
                OUR_BUTTONS,
                format!("\t{OUR_BUTTONS}"),
                OUR_BUTTONS,
            ),
            (
                format!("\t{old}"),
                USUAL_BUTTONS,
                format!("\t{USUAL_BUTTONS}"),
                USUAL_BUTTONS,
            ),
            (format!("\t{old}"), "'X:'", "\t'X:'".to_owned(), "'X:'"),
            (theirs.clone(), old, theirs, old),
        ] {
            let fake = Fake::with_buttons(now, "", 5000, NEVER, NEVER);
            let file = fake.home.path().join("kept");
            std::fs::write(&file, format!("button-layout\t{record}\n")).expect("a file");
            fake.wish(ColorScheme::Dark, None, None);
            // It is through with the first once it is told of the next.
            fake.wait_asked("prefer-dark", 1);
            fake.wish(ColorScheme::Light, None, None);
            fake.wait_asked("prefer-light", 1);
            let kept = std::fs::read_to_string(&file).expect("a file");
            assert_eq!(
                kept,
                format!("button-layout\t{record_after}\n"),
                "{record:?}, {now}"
            );
            assert_eq!(
                fake.read("button-layout").trim(),
                after,
                "{record:?}, {now}"
            );
            let is_set = usize::from(after == OUR_BUTTONS);
            assert_eq!(
                fake.count(&sets_buttons(OUR_BUTTONS)),
                is_set,
                "{record:?}, {now}"
            );
            fake.end();
        }
    }

    /// Without the schema of the one the other is set all the same, and it is not tried for ever.
    // Mutation checks: leave the buttons after the look has failed; do them first and stop there;
    // go on for ever with what is refused.
    #[test]
    fn a_schema_that_is_missing_holds_up_no_other() {
        let ms = Duration::from_millis;
        for (missing, there, wanted) in [
            (WM, "gtk-theme", "'Arc-Dark'"),
            (SCHEMA, "button-layout", OUR_BUTTONS),
        ] {
            let stuck = format!("{missing}.stuck");
            let fake = Fake::with_buttons(USUAL_BUTTONS, &stuck, 5000, ms(100), ms(400));
            fake.wish(ColorScheme::Dark, Some("Arc"), None);
            fake.is(there, wanted);
            // At once, and after 100, 200 and 400 ms.
            fake.wait_asked("prefer-dark", 4);
            std::thread::sleep(ms(1500));
            assert_eq!(fake.count("prefer-dark"), 4, "{missing}");
            assert_eq!(fake.count(&format!("{there} {wanted}")), 1, "{missing}");
            fake.end();
        }
    }

    /// Whom the program has started may have its pipe for as long as they like.
    // Mutation check: read to the end.
    #[test]
    fn nobody_waits_for_the_children_of_a_program() {
        let begun = Instant::now();
        let mut command = Command::new("sh");
        command.args(["-c", "echo it; echo no >&2; sleep 60 & exit $0", "0"]);
        let done = said(&mut command, WAIT).expect("it runs");
        assert_eq!(done, Some(Ok("it".to_string())));
        let mut command = Command::new("sh");
        command.args(["-c", "echo it; echo no >&2; sleep 60 & exit $0", "3"]);
        let done = said(&mut command, WAIT).expect("it runs");
        assert_eq!(done, Some(Err("no".to_string())));
        assert!(begun.elapsed() < WAIT);
    }
}
