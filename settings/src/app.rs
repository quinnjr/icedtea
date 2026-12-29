//! The settings application: the model the loop folds, its messages, and
//! `update`.
//!
//! `view` lives here too (see below); every page contributes one `pub fn
//! view(&SettingsModel) -> View<Msg>` from its own module.

use std::collections::HashMap;
use std::rc::Rc;

use icedtea_registry_schema::appearance::BAR_HEIGHTS;
use icedtea_registry_schema::theme::FOLLOWS_MODE;
use icedtea_registry_schema::{ColorScheme, Palette, WallpaperSet};
use icedtea_ui::layout::Align;
use icedtea_ui::view::builders::{
    BoxExt, ScrolledWindowExt, StackExt, box_, button, scrolled_window, stack, stack_page,
};
use icedtea_ui::view::{Cmd, View};
use icedtea_ui::widgets::picture::DecodedPicture;
use icedtea_ui::widgets::types::{Orientation, Policy};

use crate::compositor_reload::ReloadOutcome;
use crate::pages;
use crate::pages::PageId;
use crate::pages::displays::state::DisplaysState;
use crate::wallpaper::Installed;

/// Everything the settings window shows, and nothing it does not.
///
/// `model` is `model.rs`'s untouched working/saved pair: dirty is
/// `working != saved`, computed on every `view`, never a flag. The GTK
/// `Ctx`/`Page`/`populating` machinery has no equivalent here — a programmatic
/// widget write cannot happen on an Elm loop, so there is nothing to guard.
/// Which palette entry the colour picker is editing.
///
/// The picker is a panel the Appearance page renders under the palette rows
/// (contract deviation P2-D11); this is the only state it needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorSlot {
    Background,
    Foreground,
    Accent,
}

pub struct SettingsModel {
    pub model: crate::model::Model,
    /// The registry handle every read/write goes through.
    pub registry: icedtea_registry::Registry,
    pub page: PageId,
    /// What the app last said, by [`Self::say`].
    pub status: String,
    /// What is wrong, by [`Self::fail`]: the last of each kind, which goes before the status.
    failures: Vec<(Failure, String)>,
    /// What is permanently unavailable because a worker thread could not be
    /// started, or empty when they all did.
    ///
    /// A *standing* fact, not a status line: worker availability is decided
    /// once, at spawn, and never changes. Seeding `status` with it (which is
    /// what this replaced) put it behind the first user edit — the very fold
    /// that makes Apply sensitive and so the moment it matters most.
    pub worker_warning: String,
    /// The action whose binding is being captured, if any (P3 arms it).
    pub capturing: Option<String>,
    /// The modifiers that are held for it.
    pub held: pages::keybindings::Held,
    /// Conflicting bindings, recomputed from `working` after every message.
    pub conflicts: Vec<(icedtea_registry_schema::KeyCombo, Vec<String>)>,
    /// What the user has typed for the wallpaper, or chosen, and the wallpaper that it stands
    /// for, once that is known: the path with its links followed, or none if this is empty.
    wallpaper_typed: Option<(String, Option<Option<String>>)>,
    pub wallpaper_error: Option<String>,
    /// Where the pictures are of the wallpapers that come with the desktop.
    installed: Installed,
    /// The small ones of them that there are by now, or what is wrong with them, by their paths.
    set_previews: HashMap<String, Result<DecodedPicture, String>>,
    /// The modes that those were asked for in.
    sets_asked: Vec<ColorScheme>,
    /// The wallpaper that there is a small picture of, or that it was asked for: the default one
    /// where none is chosen.
    preview_of: Option<String>,
    /// That picture once it is there, or why there is none.
    pub preview: Option<Result<icedtea_ui::widgets::picture::DecodedPicture, String>>,
    themes: ThemesState,
    pub portal_available: bool,
    /// A file chooser is open. A second Browse click while one is up served
    /// a second, unprompted dialog once the first closed — the same latch
    /// `displays_in_flight` is for the Displays page.
    pub browse_in_flight: bool,
    /// What was chosen in it during a Revert, after which it is taken.
    pub chosen: Option<std::path::PathBuf>,
    /// What was sent to be written and is not answered for yet, the oldest first.
    pub applying: Vec<icedtea_registry_schema::Config>,
    /// What failed to be written, or seemed to: it may be saved all the same. It is
    /// not known which until an Apply succeeds or the settings are read again.
    pub maybe_applied: Vec<icedtea_registry_schema::Config>,
    pub closing: Closing,
    /// How often the window was to close once all is applied.
    closings: u64,
    /// Whether the user is at this window.
    pub is_active: bool,
    /// Counts each Revert and Apply. The answer to a Revert is only for that one: what it read
    /// may be from before a later Apply.
    pub asked: u64,
    /// The Revert that is still to be answered, unless an Apply was asked for since.
    pub reverts: Option<u64>,
    /// Whether what is saved may be another than was read here: something else has changed it, or
    /// it is not known how an Apply went.
    pub is_stale: bool,
    /// The [`Self::asked`] of when it was read again for that, until that is answered. It is
    /// tried until it works.
    pub follows: Option<u64>,
    /// What the bar last said that goes away by itself, and how many of those there have been.
    fleeting: (String, u64),
    /// Whether the window is too narrow for the names of the pages.
    pub is_narrow: bool,
    /// The palette entry whose picker panel is open, if any.
    pub color_picker: Option<ColorSlot>,
    pub displays: DisplaysState,
    pub displays_status: String,
    pub displays_in_flight: bool,
    /// The last Apply of the displays succeeded, and it is still to be told whether the
    /// compositor has left it at that.
    pub displays_unsettled: bool,
    pub outputs_available: bool,
    /// The second Wayland connection, when there is one. `Cmd::Task` reaches
    /// Apply through it (P4); `None` means output management is absent.
    pub outputs: Option<crate::outputs::pump::OutputsPump>,
    /// Worker senders, so `update` can `Cmd::Task` onto them.
    pub workers: crate::ipc::WorkerHandles,
}

/// What is known of the themes that are installed.
#[derive(Default)]
struct ThemesState {
    /// How often their page was opened, and whether it is.
    visits: u64,
    is_open: bool,
    /// What is being looked for. One at a time: it may never come back.
    asked: Option<crate::themes::Wanted>,
    /// What there is to choose from, by the last look that came to that.
    listed: Option<std::sync::Arc<crate::themes::Listed>>,
    /// It was waited for long enough, or failed. The page is not off for that any more.
    is_late: bool,
    answer: Option<crate::themes::Answer>,
}

/// What is to be of a window that the user wants closed though something is not applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closing {
    No,
    /// The bar asks what to do about that. The user has not seen it while they are at another
    /// window.
    Asked {
        is_seen: bool,
    },
    /// It closes as soon as all is applied. It stays if that fails.
    Applying,
}

/// The kinds of what can be wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    /// An Apply failed. It is over once nothing is unsaved.
    Save,
    /// It left out what is damaged. It is over once nothing is.
    Left,
    /// Nothing can be saved any more.
    Worker,
    /// The saved settings were not read. It is over once they are.
    Read,
    Chooser,
}

/// How wide the window is at least for the names of the pages to be beside them.
pub const WIDE_PX: u32 = 940;

/// The least that all pages can be used in. It fits a screen of 640x480 beside the taskbar.
pub const MIN_SIZE: (u32, u32) = (630, 360);

/// How long the page Themes is off at most while what is installed is looked for. A folder on a
/// disk that does not answer would have it off for good.
const LISTS_TAKE: std::time::Duration = std::time::Duration::from_secs(4);

/// How long the bar says something that is well, and that nothing has to be done about.
const SAID_FOR: std::time::Duration = std::time::Duration::from_secs(5);

/// What there is to say of changes that are not applied.
pub const UNSAVED: &str = "You have changes that aren't applied yet";

/// The same when the window is to be closed.
const CLOSING: &str = "Unsaved changes. Apply them before Settings closes?";

/// How long a window that is to close waits for the answers to what it has applied.
const CLOSING_TAKES: std::time::Duration = std::time::Duration::from_secs(5);

const APPLYING: &str = "Applying\u{2026}";

/// What there is to say of settings that this window shows and has not changed itself.
const CHANGED_ELSEWHERE: &str = "The settings were changed elsewhere";

/// What there is to say until a Revert is answered.
const READING: &str = "Reading your saved settings\u{2026}";

/// How long the button of the file chooser is off after the portal could not be used.
const PORTAL_REST: std::time::Duration = std::time::Duration::from_secs(10);

/// What there is to say as long as the working copy is the defaults only because
/// the saved settings could not be read.
const NOT_LOADED: &str =
    "Your saved settings are not read yet. You can change them as soon as they are";

/// What there is to say of the settings that are damaged, if any are. No other program
/// that reads them has a place to say so: the display they are of comes up as if it was
/// never set up, or the app is gone from the launcher's.
fn damage_text(damaged: &[String]) -> String {
    if damaged.is_empty() {
        return String::new();
    }
    format!(
        "Damaged, and so not used: {} (`registry unset` clears it)",
        damaged.join(", ")
    )
}

/// What there is to say once nothing can be saved any more.
fn worker_text(m: &SettingsModel) -> String {
    let changes = match (m.is_dirty(), m.maybe_applied.is_empty()) {
        (false, _) => "",
        (true, true) => "Your changes were not saved. ",
        // Perhaps by an Apply before the last one.
        (true, false) => "Your changes may not be saved. ",
    };
    format!("{changes}Restart Settings to be able to save")
}

impl SettingsModel {
    /// Show `text` until something else happens. Whatever was wrong is over.
    fn say(&mut self, text: impl Into<String>) {
        self.status = text.into();
        self.failures.clear();
    }

    /// The same, unless something is wrong, which has nothing to do with it.
    fn mention(&mut self, text: &str) {
        if self.failures.is_empty() {
            self.say(text);
        }
    }

    /// Show `text`, which says that something is wrong, along with whatever else is, until that
    /// is over or the user does something.
    fn fail(&mut self, what: Failure, text: impl Into<String>) {
        self.status.clear();
        self.failures.retain(|(other, _)| *other != what);
        self.failures.push((what, text.into()));
    }

    /// What is wrong, or else what the app last said.
    pub(crate) fn said(&self) -> String {
        if self.failures.is_empty() {
            return self.status.clone();
        }
        let failures: Vec<&str> = self.failures.iter().map(|(_, text)| &**text).collect();
        failures.join(". ")
    }

    /// What the bar says for a while only.
    fn fleeting_text(&self) -> String {
        let is_over = self.failures.is_empty() && self.status != APPLYING;
        let own = if is_over { self.status.as_str() } else { "" };
        let is_well = pages::displays::is_success(&self.displays_status);
        let displays = if is_well { &self.displays_status } else { "" };
        format!("{own}{displays}")
    }

    /// Say that no more. One of the two may have something else to say, which stays.
    fn forget_fleeting(&mut self) {
        if self.failures.is_empty() && self.status != APPLYING {
            self.status.clear();
        }
        if pages::displays::is_success(&self.displays_status) {
            self.displays_status.clear();
        }
    }

    /// Have what is only said for a while go away in time.
    fn let_it_rest(&mut self) -> Cmd<Msg> {
        let text = self.fleeting_text();
        if text == self.fleeting.0 {
            return Cmd::None;
        }
        let number = self.fleeting.1 + 1;
        let is_said = !text.is_empty();
        self.fleeting = (text, number);
        match is_said {
            true => Cmd::After(SAID_FOR, Rc::new(move || Msg::SaidLongEnough(number))),
            false => Cmd::None,
        }
    }

    /// Whether there is something to apply that can be, of the settings that are saved.
    fn can_save(&self) -> bool {
        self.is_dirty()
            && self.can_edit()
            && self.workers.reload_available()
            && self.new_conflicts().is_empty()
    }

    /// Whether the saved settings can be read back, for there is something else here.
    fn can_reload(&self) -> bool {
        (self.is_dirty() || !self.model.is_loaded) && self.workers.fs_available()
    }

    /// What follows from all else, after each message.
    fn settle(&mut self) {
        self.conflicts = crate::model::duplicate_bindings(&self.model.working);
        let is_dirty = self.is_dirty();
        let is_damaged = !self.model.damaged.is_empty();
        self.failures.retain(|(what, _)| match what {
            Failure::Save => is_dirty,
            Failure::Left => is_damaged,
            Failure::Worker | Failure::Read | Failure::Chooser => true,
        });
        // The row that waits for a key may be gone, with its workspace.
        let working = &self.model.working;
        let is_gone =
            |action: &mut String| !pages::keybindings::action_list(working).contains(action);
        self.capturing.take_if(is_gone);
        let text = worker_text(self);
        for (what, said) in &mut self.failures {
            if *what == Failure::Worker {
                said.clone_from(&text);
            }
        }
        // That something went well says nothing of what is changed, whichever was first.
        if self.is_pending() {
            self.forget_fleeting();
        }
    }

    /// The shortcuts that the user has given to more than one action, which cannot be applied:
    /// only one of the actions would come of them. One that is saved like that is in nobody's way,
    /// nor is one that is [taken over](Self::taken_over).
    #[must_use]
    pub fn new_conflicts(&self) -> Vec<(icedtea_registry_schema::KeyCombo, Vec<String>)> {
        let working = &self.model.working;
        let listed = pages::keybindings::action_list(working);
        let taken = self.taken_over();
        let mut groups = crate::model::new_duplicates(working, &self.model.saved);
        for (_, actions) in &mut groups {
            actions.retain(|action| !taken.contains(action));
        }
        groups.retain(|(_, actions)| {
            actions.len() > 1 && actions.iter().any(|action| listed.contains(action))
        });
        groups
    }

    /// The actions for workspaces that there are not, whose shortcut the user has given to one
    /// that the page lists. They have none once that is applied.
    #[must_use]
    pub fn taken_over(&self) -> Vec<String> {
        let working = &self.model.working;
        let listed = pages::keybindings::action_list(working);
        let is_listed = |action: &String| listed.contains(action);
        let groups = crate::model::new_duplicates(working, &self.model.saved);
        let groups = groups.into_iter().map(|(_, actions)| actions);
        let taken = groups.filter(|actions| actions.iter().any(is_listed));
        let is_for_none = |action: &String| {
            let kinds = ["workspace:", "move_to_workspace:"];
            !is_listed(action) && kinds.iter().any(|kind| action.starts_with(kind))
        };
        taken.flatten().filter(is_for_none).collect()
    }

    /// What is in the wallpaper's field: what the user has typed there, unless it is known to
    /// stand for another wallpaper than there is by now.
    #[must_use]
    pub fn wallpaper_text(&self) -> &str {
        let wallpaper = &self.model.working.appearance.wallpaper;
        match &self.wallpaper_typed {
            Some((text, path)) if path.as_ref().is_none_or(|path| path == wallpaper) => text,
            _ => wallpaper.as_deref().unwrap_or_default(),
        }
    }

    /// Load the working copy from a registry that is known to answer. The program itself
    /// does not wait for that: see [`SettingsModel::with_loaded`].
    #[must_use]
    pub fn new(registry: icedtea_registry::Registry, workers: crate::ipc::WorkerHandles) -> Self {
        let loaded = crate::model::load(&registry).ok();
        Self::with_loaded(registry, loaded, workers)
    }

    /// With what was `loaded` from the registry, if it was. What comes later comes as a
    /// [`Msg::ConfigLoaded`] with the number 0.
    #[must_use]
    pub fn with_loaded(
        registry: icedtea_registry::Registry,
        loaded: Option<crate::model::Loaded>,
        workers: crate::ipc::WorkerHandles,
    ) -> Self {
        let model = crate::model::Model::new(loaded);
        let conflicts = crate::model::duplicate_bindings(&model.working);
        let preview_of = model.working.appearance.wallpaper.clone();
        if let Some(path) = &preview_of {
            workers.preview_wallpapers(vec![path.clone()]);
        }
        SettingsModel {
            installed: Installed::new(),
            set_previews: HashMap::new(),
            sets_asked: Vec::new(),
            preview_of,
            preview: None,
            themes: ThemesState::default(),
            closing: Closing::No,
            closings: 0,
            is_active: false,
            model,
            registry,
            page: PageId::Appearance,
            worker_warning: worker_warning(&workers),
            status: String::new(),
            failures: Vec::new(),
            capturing: None,
            held: Default::default(),
            conflicts,
            wallpaper_typed: None,
            wallpaper_error: None,
            portal_available: workers.portal_available(),
            browse_in_flight: false,
            chosen: None,
            applying: Vec::new(),
            maybe_applied: Vec::new(),
            asked: 0,
            reverts: None,
            is_stale: false,
            follows: None,
            fleeting: (String::new(), 0),
            is_narrow: false,
            color_picker: None,
            displays: DisplaysState::new(),
            displays_status: String::new(),
            displays_in_flight: false,
            displays_unsettled: false,
            outputs_available: false,
            outputs: None,
            workers,
        }
    }

    /// Whether a Revert is under way, which replaces the working copy.
    fn is_reverting(&self) -> bool {
        self.reverts == Some(self.asked)
    }

    /// Whether the user may change anything: not while what is shown is about to be replaced
    /// by what is saved, as the change would be gone with it.
    #[must_use]
    pub fn can_edit(&self) -> bool {
        self.model.is_loaded && !self.is_reverting()
    }

    /// Read the settings for the Revert that is under way, if one is. While an Apply is being
    /// written it waits: it might read what was there before.
    fn read_for_revert(&mut self) -> Cmd<Msg> {
        if !self.is_reverting() || !self.applying.is_empty() {
            return Cmd::None;
        }
        // Reading the registry is a blocking D-Bus call, which `update`
        // must not make on the loop thread (spec D8): the read leaves on
        // the filesystem worker and comes back as `Msg::ConfigLoaded`.
        let handles = self.workers.clone();
        let registry = self.registry.clone();
        let number = self.asked;
        Cmd::Task(Rc::new(move || {
            handles.load_config(registry.clone(), number, false)
        }))
    }

    /// Read what something else has changed, once nothing of ours is under way, and one read
    /// after the other, so that an older one does not come last.
    fn read_changes(&mut self) -> Cmd<Msg> {
        let is_busy = !self.can_edit() || !self.applying.is_empty();
        if !self.is_stale || is_busy || self.follows.is_some() {
            return Cmd::None;
        }
        self.is_stale = false;
        self.follows = Some(self.asked);
        let handles = self.workers.clone();
        let registry = self.registry.clone();
        let number = self.asked;
        Cmd::Task(Rc::new(move || {
            handles.load_config(registry.clone(), number, true)
        }))
    }

    /// Show what is `loaded`, but for what the user has changed here. It is said if there is
    /// something in it that did not come from here.
    fn follow(&mut self, (saved, damaged): crate::model::Loaded) {
        let model = &mut self.model;
        model.damaged = damaged;
        // What the user put back after an Apply that seemed to fail is a change as well.
        let before: Vec<_> = self.maybe_applied.iter().chain([&model.saved]).collect();
        let Some(working) = saved.with_changes(&model.working, &before) else {
            tracing::warn!("the settings were changed elsewhere, which is not shown");
            return;
        };
        let is_ours = before.iter().any(|ours| ours.has_user_settings_of(&saved));
        model.working = working;
        model.saved = (*saved).clone();
        // If one of them is written yet, that is another change.
        self.maybe_applied.clear();
        self.failures.retain(|(what, _)| *what != Failure::Read);
        if !is_ours {
            // What failed may be over with that.
            self.settle();
            self.mention(CHANGED_ELSEWHERE);
        }
    }

    /// `working != saved`, the one dirty rule.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.model.is_dirty() || !self.maybe_applied.is_empty()
    }

    /// Whether there are changes that are not applied yet, here or of a display.
    fn is_pending(&self) -> bool {
        self.is_dirty() || pages::displays::can_revert(self)
    }

    /// Whether something would be lost if the window closed now: what is sent to be written, or
    /// set, is not.
    #[must_use]
    pub fn is_unsaved(&self) -> bool {
        let is_unsent = match self.applying.last() {
            Some(sent) => self.model.working != *sent,
            None => self.is_dirty(),
        };
        is_unsent && !self.is_reverting() || pages::displays::can_revert(self)
    }

    /// Whether the bar asks what to do before the window closes.
    fn is_asked_to_close(&self) -> bool {
        matches!(self.closing, Closing::Asked { .. })
    }

    /// What becomes of a window that is to be closed, after each message.
    fn close(&mut self) -> Cmd<Msg> {
        let is_applying = !self.applying.is_empty() || self.displays_in_flight;
        let is_busy = is_applying || self.displays_unsettled;
        match self.closing {
            Closing::Asked { .. } if !self.is_unsaved() => self.closing = Closing::No,
            Closing::Applying if !is_busy => {
                self.closing = Closing::No;
                let is_well = self.failures.is_empty() && !self.is_unsaved();
                if is_well && !pages::displays::is_failure(&self.displays_status) {
                    return Cmd::Quit;
                }
            }
            _ => {}
        }
        Cmd::None
    }

    /// With the wallpapers that are `installed`.
    #[must_use]
    pub fn with_wallpapers(mut self, installed: Installed) -> Self {
        self.installed = installed;
        if let Cmd::Task(ask) = self.preview_sets() {
            ask();
        }
        self
    }

    /// The small picture of `set` in the mode that is chosen, once there is one.
    #[must_use]
    pub fn set_preview(&self, set: WallpaperSet) -> Option<&DecodedPicture> {
        let scheme = self.model.working.appearance.color_scheme;
        let path = self.installed.get(&(set, scheme))?;
        self.set_previews.get(path)?.as_ref().ok()
    }

    /// Whether the desktop has a picture without one of the user's own, as far as is known.
    #[must_use]
    pub fn has_set(&self) -> bool {
        let is = &self.model.working.appearance;
        let path = self.installed.get(&(is.wallpaper_set, is.color_scheme));
        path.is_some_and(|path| !matches!(self.set_previews.get(path), Some(Err(_))))
    }

    /// Have the small pictures made of the sets in the mode that is chosen, once.
    fn preview_sets(&mut self) -> Cmd<Msg> {
        let scheme = self.model.working.appearance.color_scheme;
        if self.sets_asked.contains(&scheme) {
            return Cmd::None;
        }
        let paths = WallpaperSet::ALL.map(|set| self.installed.get(&(set, scheme)).cloned());
        let paths: Vec<String> = paths.into_iter().flatten().collect();
        if paths.is_empty() {
            return Cmd::None;
        }
        self.sets_asked.push(scheme);
        let workers = self.workers.clone();
        Cmd::Task(Rc::new(move || workers.preview_wallpapers(paths.clone())))
    }

    /// Have the small picture made of the user's own wallpaper that there is by now.
    fn preview_wallpaper(&mut self) -> Cmd<Msg> {
        let wallpaper = self.model.working.appearance.wallpaper.clone();
        if self.preview_of == wallpaper {
            return Cmd::None;
        }
        self.preview_of.clone_from(&wallpaper);
        self.preview = None;
        let (Some(path), workers) = (wallpaper, self.workers.clone()) else {
            return Cmd::None;
        };
        Cmd::Task(Rc::new(move || {
            workers.preview_wallpapers(vec![path.clone()]);
        }))
    }

    /// What was found of the themes last, and for which.
    #[must_use]
    pub fn themes_found(&self) -> Option<&crate::themes::Answer> {
        self.themes.answer.as_ref()
    }

    /// What there is to choose from on the page Themes, once that is known.
    #[must_use]
    pub fn themes_listed(&self) -> Option<&crate::themes::Listed> {
        self.themes.listed.as_deref()
    }

    /// Whether that is still waited for.
    #[must_use]
    pub fn awaits_themes(&self) -> bool {
        self.themes.listed.is_none() && !self.themes.is_late && self.workers.fs_available()
    }

    /// Whether pictures of what is chosen there are still to come.
    #[must_use]
    pub fn awaits_pictures(&self) -> bool {
        self.themes.asked.is_some() && self.workers.fs_available()
    }

    fn themes_wanted(&self) -> crate::themes::Wanted {
        let working = &self.model.working;
        crate::themes::Wanted {
            // The size of the font shows in no picture.
            themes: icedtea_registry_schema::Themes {
                font: None,
                font_size: 0,
                ..working.themes.clone()
            },
            scheme: working.appearance.color_scheme,
            visit: self.themes.visits,
        }
    }

    /// Have the themes looked for while their page is open: each time that it is, and for a
    /// picture of what is chosen there.
    fn find_themes(&mut self) -> Cmd<Msg> {
        let was_open = std::mem::replace(&mut self.themes.is_open, self.page == PageId::Themes);
        if !self.themes.is_open {
            return Cmd::None;
        }
        self.themes.visits += u64::from(!was_open);
        let wanted = self.themes_wanted();
        let answer = self.themes_found();
        let is_current = answer.is_some_and(|answer| answer.wanted == wanted);
        if is_current || self.themes.asked.is_some() {
            return Cmd::None;
        }
        self.themes.asked = Some(wanted.clone());
        let workers = self.workers.clone();
        let look = Cmd::Task(Rc::new(move || workers.find_themes(wanted.clone())));
        match self.awaits_themes() {
            true => Cmd::Batch(vec![
                look,
                Cmd::After(LISTS_TAKE, Rc::new(|| Msg::ThemesLate)),
            ]),
            false => look,
        }
    }

    /// Attach the outputs connection, if the window got one.
    #[must_use]
    pub fn with_outputs(mut self, pump: Option<crate::outputs::pump::OutputsPump>) -> Self {
        // `manager_present()`, not `is_some()`: a connection with no
        // `zwlr_output_manager_v1` queues its `ManagerUnavailable` during
        // `attach`, before the loop exists, and nothing on a quiet socket will
        // ever wake the fd to deliver it. Starting optimistically available
        // would leave the page permanently lying. (`main` also seeds the loop
        // with `pump.drain()` so the initial enumeration itself is not lost.)
        self.outputs_available = pump
            .as_ref()
            .is_some_and(crate::outputs::pump::OutputsPump::manager_present);
        self.outputs = pump;
        self
    }
}

/// Everything that can change the model.
///
/// `Msg` crosses a thread boundary on the inbox, so it is `Send` and every
/// payload is owned or `Arc` — never `Rc` (M5-D2). P2, P3 and P4 append their
/// pages' variants (deviation P1-D1).
#[derive(Clone, Debug)]
pub enum Msg {
    /// A page in the list of them, by index.
    PageSelected(usize),
    /// Somebody has started the settings again, on this page if any, and has this window instead.
    Wanted(Option<PageId>),
    /// Whether the window is narrower than [`WIDE_PX`] by now.
    Narrowed(bool),
    /// What the bar says is said for long enough, if it is the one with this number.
    SaidLongEnough(u64),
    /// The bar's Apply: of what is saved and of the displays, whatever there is to apply.
    ApplyAll,
    /// The bar's Revert, of the same.
    RevertAll,
    /// The user wants the window closed, and something is not applied.
    CloseAsked,
    /// What the bar has for that: apply it before, or drop it, or stay.
    CloseApplied,
    CloseDiscarded,
    CloseCancelled,
    /// [`CLOSING_TAKES`] is over for the time with this number that the window was to close.
    CloseWaited(u64),
    /// The user is at this window now, or no more.
    Activated(bool),
    Apply,
    Revert,
    /// From the reload worker, through the inbox.
    ///
    /// `shipped` is the snapshot the worker actually wrote — never the
    /// current working copy. An edit folded while the write was in flight
    /// used to be marked saved without ever reaching disk.
    Applied {
        shipped: std::sync::Arc<icedtea_registry_schema::Config>,
        /// With the paths of what was not written: what is stored there cannot be
        /// read.
        result: Result<(ReloadOutcome, Vec<String>), String>,
    },
    /// The worker is gone, and did not finish this Apply. It may be stored if it was begun.
    ApplyDropped {
        cfg: std::sync::Arc<icedtea_registry_schema::Config>,
        may_be_stored: bool,
    },
    /// The filesystem worker's answer to a Revert read of the config store:
    /// `Ok` with the loaded config (or defaults, for a genuinely absent store) and
    /// what of it is damaged,
    /// or `Err` with a message when the store is present but unreadable
    /// (corrupt/IO/locked) — in which case the saved copy is kept, not wiped.
    ConfigLoaded {
        number: u64,
        result: Result<crate::model::Loaded, String>,
    },
    /// The registry has other settings than before, by an Apply here or by something else.
    SettingsChanged,

    // --- Appearance (P2) --------------------------------------------------
    /// Light or dark, by its place in the page's list.
    ColorSchemeSelected(usize),
    /// Title bars are to have the colours of the mode.
    TitleBarsFollowMode,
    /// A `drop_down` selection, by index into `model::BAR_POSITIONS`.
    BarPositionSelected(usize),
    BarHeightChanged(f64),
    /// A palette swatch's picker panel opened or closed (contract P2-D11).
    ColorPickerOpened(ColorSlot),
    ColorPickerClosed,
    /// A colour picked in a swatch's panel, packed as `ColorDialogC::pack`
    /// (M3 P5-D23).
    BackgroundPicked(f64),
    ForegroundPicked(f64),
    AccentPicked(f64),
    /// The Behavior page's snap-gap `spin_button` (contract deviation
    /// P2-D10: the control is on Behavior, the field stays on Appearance).
    SnapGapChanged(f64),

    // --- Behavior (P2) --------------------------------------------------
    RaiseOnFocusToggled(bool),
    HideBarOnFullscreenToggled(bool),
    SnapEnabledToggled(bool),
    TerminalEdited(String),

    /// One protocol message from the outputs connection, via `App::on_fd`.
    /// `Arc`, not `Rc`: `Msg` is `Send` (M5-D2).
    Outputs(std::sync::Arc<crate::outputs::OutputsMsg>),
    /// The wallpaper `Entry` changed, by the user typing or by `Revert`
    /// resetting it. Always authoritative (contract §2.6): validated the
    /// same way as [`Msg::WallpaperChosen`].
    WallpaperEdited(String),
    /// The Browse button was clicked.
    WallpaperBrowse,
    /// The portal worker's file chooser returned a path (contract §2.2).
    WallpaperChosen(std::path::PathBuf),
    /// The portal worker could not produce a path; the status line shows why
    /// (contract §2.2). This is the *unavailable* case, and it latches
    /// `portal_available` off for [`PORTAL_REST`].
    WallpaperPickerFailed(String),
    /// [`PORTAL_REST`] is over: the portal may be there by now.
    WallpaperPickerRested,
    /// The user dismissed the file chooser. A working portal, a normal
    /// action: the status line says so and Browse stays live (amendment
    /// P2-D16).
    WallpaperPickerCancelled,
    /// The chooser ended, and the portal does not say why: see
    /// [`crate::ipc::portal::PortalOutcome::Ended`].
    WallpaperPickerEnded,
    /// The field's clear control.
    WallpaperCleared,
    /// One of [`pages::appearance::SETS`] is to be the wallpaper, by its index.
    WallpaperSetSelected(usize),
    /// The filesystem worker's verdict on `text`, which is applied only
    /// while `text` is still what the field holds (a later keystroke wins).
    WallpaperValidated {
        text: String,
        result: Result<String, String>,
    },
    /// The small picture of the wallpaper at `path`, or why there is none.
    WallpaperPreviewed {
        path: String,
        result: Result<icedtea_ui::widgets::picture::DecodedPicture, String>,
    },

    // --- Themes -----------------------------------------------------------
    Themed(pages::themes::Edit),
    /// What is installed, and what the chosen ones look like.
    ThemesFound(crate::themes::Answer),
    /// What there is to choose from, which comes before that.
    ThemesListed(std::sync::Arc<crate::themes::Listed>),
    /// It could have come by now.
    ThemesLate,

    // --- Workspaces (P3) --------------------------------------------------
    /// A workspace `Entry` changed, by row index.
    WorkspaceRenamed(usize, String),
    /// The Workspaces page's Add button.
    WorkspaceAdded,
    /// A row's Remove button, by row index.
    WorkspaceRemoved(usize),

    // --- Keybindings (P3) --------------------------------------------------
    /// The Keybindings page's per-row Set button, by action string. Its arm
    /// sets `m.capturing` to that action, superseding any row already pending
    /// capture (contract §2.7).
    CaptureArmed(String),
    /// The window-root capture handler resolved the pressed key and decided
    /// it wasn't Escape (contract §2.7). Its arm applies the combo to
    /// `m.model.working.keybindings` via `apply_capture` while a row is armed,
    /// then disarms the row and recomputes duplicate-binding conflicts.
    KeyCaptured {
        keysym: u32,
        mods: crate::model::CaptureMods,
    },
    /// A key was let go while a row was armed: a modifier that was pressed by itself is what is
    /// set.
    KeyReleased {
        keysym: u32,
    },
    /// The window-root capture handler saw Escape while a row was armed. Its
    /// arm clears `m.capturing`.
    CaptureCancelled,

    // --- Displays (P4) -----------------------------------------------------
    /// A press on the Displays canvas, at canvas-space `(x, y)`. Its arm starts
    /// a [`crate::pages::displays::state::Drag`] via `canvas::drag_began` and
    /// repopulates the control panel (contract §2.1's `HeadDragBegan`/
    /// `HeadDragged`/`HeadDragEnded` trio).
    HeadDragBegan(f64, f64),
    /// A pointer motion over the canvas, at canvas-space `(x, y)`.
    HeadDragged(f64, f64),
    /// The pointer released over the canvas, at canvas-space `(x, y)`.
    HeadDragEnded(f64, f64),
    /// The control panel's list of the screens, by index into `DisplaysState::heads`.
    HeadSelected(usize),
    /// The control panel's list of the places beside the others: see
    /// `pages::displays::controls::pick_place`.
    HeadPlaced(usize),
    /// The control panel's Enabled switch. Its arm writes the selected head's
    /// `enabled` flag via `pages::displays::controls::set_enabled`.
    HeadEnabledToggled(bool),
    /// The control panel's Resolution dropdown, by index into
    /// `DisplaysState::res_options`.
    ResolutionSelected(usize),
    /// The control panel's Refresh dropdown, by index into
    /// `DisplaysState::refresh_options`.
    RefreshSelected(usize),
    /// The control panel's Scale spinner.
    HeadScaleChanged(f64),
    /// The control panel's Transform dropdown, by index into
    /// `TRANSFORM_VALUES`.
    TransformSelected(usize),
    /// The Displays footer's Revert button.
    DisplaysRevert,
    /// The Displays footer's Apply button.
    DisplaysApply,
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Msg>();
};

/// The standing warning for whatever could not start, naming the feature
/// rather than the thread.
fn worker_warning(workers: &crate::ipc::WorkerHandles) -> String {
    let mut missing: Vec<&str> = Vec::new();
    if !workers.reload_available() {
        missing.push("applying changes");
    }
    if !workers.fs_available() {
        missing.push("reverting and wallpaper checks");
    }
    if !workers.portal_available() {
        missing.push("the file chooser");
    }
    if missing.is_empty() {
        return String::new();
    }
    format!(
        "Some background work could not start; {} unavailable",
        missing.join(", ")
    )
}

/// Fold a candidate wallpaper path into the model.
///
/// One code path for the `Entry` and for the portal's answer: the portal is
/// another process and its reply is no more trusted than a typed string.
fn set_wallpaper(m: &mut SettingsModel, text: String) -> Cmd<Msg> {
    if text.trim().is_empty() {
        m.wallpaper_typed = Some((text, Some(None)));
        m.wallpaper_error = None;
        m.model.working.appearance.wallpaper = None;
        return Cmd::None;
    }
    // The verdict needs a `stat(2)`, and `update` does not block (spec D8):
    // a wallpaper on a network mount stalled the whole window inside the
    // fold, once per keystroke. The check leaves on the filesystem worker
    // and comes back as `Msg::WallpaperValidated`; until it does the field
    // keeps whatever it last said, which is what an `Entry` mid-edit shows
    // anyway.
    let handles = m.workers.clone();
    m.wallpaper_typed = Some((text.clone(), None));
    Cmd::Task(Rc::new(move || handles.validate_wallpaper(text.clone())))
}

/// Have what `slot` names be `packed`. The colour that the mode has there itself is no choice: it
/// changes with the mode.
fn pick_colour(m: &mut SettingsModel, packed: f64, slot: fn(&mut Palette) -> &mut String) {
    let appearance = &mut m.model.working.appearance;
    let hex = crate::pages::appearance::packed_to_hex(packed);
    let is_built_in = *slot(&mut appearance.color_scheme.palette()) == hex;
    *slot(&mut appearance.palette) = match is_built_in {
        true => FOLLOWS_MODE.to_string(),
        false => hex,
    };
}

/// The button that has the focus goes with the palette, and the one that opened it is back.
fn close_color_picker(m: &mut SettingsModel) -> Cmd<Msg> {
    let opener = match m.color_picker.take() {
        Some(ColorSlot::Background) => "appearance_background",
        Some(ColorSlot::Foreground) => "appearance_foreground",
        Some(ColorSlot::Accent) => "appearance_accent",
        None => return Cmd::None,
    };
    Cmd::FocusId(opener.to_string())
}

/// Fold one message into the model.
///
/// Never blocks and never calls D-Bus: outbound work leaves through
/// `Cmd::Task`, which `App` runs on the loop thread after the fold.
pub fn update(m: &mut SettingsModel, msg: Msg) -> Cmd<Msg> {
    // One line per fold, for the harness gates. A no-op without
    // $ICEDTEA_PROBE_REPORT.
    crate::probe::report(&format!("msg {msg:?}"));
    if !m.can_edit() && is_edit(&msg) {
        // The controls are off by now, and it was on its way. The chooser has been open since
        // before, and nobody told the user to close it.
        if let Msg::WallpaperChosen(path) = msg {
            m.browse_in_flight = false;
            m.chosen = Some(path);
        }
        return Cmd::None;
    }
    if clears_status(&msg) {
        m.say("");
    }
    if is_display_edit(&msg) {
        pages::displays::clear_status(m);
    }
    let cmd = match msg {
        Msg::Narrowed(is_narrow) => {
            m.is_narrow = is_narrow;
            Cmd::None
        }
        Msg::SaidLongEnough(number) => {
            if m.fleeting.1 == number && !m.fleeting.0.is_empty() {
                m.forget_fleeting();
            }
            Cmd::None
        }
        // Each for itself: a shortcut that cannot be applied keeps no display from it.
        Msg::ApplyAll => {
            m.capturing = None;
            let (saves, displays) = (m.can_save(), pages::displays::can_apply(m));
            let all = [(displays, Msg::DisplaysApply), (saves, Msg::Apply)];
            fold_all(m, all)
        }
        Msg::RevertAll => {
            m.capturing = None;
            let (reloads, displays) = (m.can_reload(), pages::displays::can_revert(m));
            let all = [(displays, Msg::DisplaysRevert), (reloads, Msg::Revert)];
            fold_all(m, all)
        }
        Msg::CloseAsked => {
            m.closing = Closing::Asked {
                is_seen: m.is_active,
            };
            m.capturing = None;
            let first = if can_apply_all(m) {
                "close_apply"
            } else {
                "close_cancel"
            };
            Cmd::FocusId(first.to_string())
        }
        Msg::CloseApplied => {
            // What went wrong before says nothing of this.
            m.failures.clear();
            pages::displays::clear_status(m);
            let cmd = update(m, Msg::ApplyAll);
            m.closing = Closing::Applying;
            m.closings += 1;
            let number = m.closings;
            let waited = Cmd::After(CLOSING_TAKES, Rc::new(move || Msg::CloseWaited(number)));
            Cmd::Batch(vec![cmd, waited])
        }
        Msg::CloseDiscarded => Cmd::Quit,
        Msg::CloseCancelled => {
            m.closing = Closing::No;
            Cmd::None
        }
        Msg::CloseWaited(number) => {
            if m.closing == Closing::Applying && number == m.closings {
                // All that was asked for may be done, and only that is not told.
                m.displays_unsettled = false;
                if !m.applying.is_empty() || m.displays_in_flight {
                    m.closing = Closing::No;
                }
            }
            Cmd::None
        }
        Msg::Activated(is_active) => {
            m.is_active = is_active;
            // What is let go now is not heard of.
            m.held = Default::default();
            if let Closing::Asked { is_seen } = &mut m.closing {
                *is_seen |= is_active;
            }
            Cmd::None
        }
        Msg::Wanted(page) => {
            // It would be gone as soon as they have it.
            if m.closing == Closing::Applying {
                m.closing = Closing::No;
            }
            match page {
                Some(page) => update(m, Msg::PageSelected(page.index())),
                None => Cmd::None,
            }
        }
        Msg::PageSelected(index) => {
            // That it went well is read by now. What did not is still to be seen to.
            pages::displays::forget_news(m);
            m.page = PageId::from_index(index);
            // Leaving the Keybindings page disarms a capture — the GTK
            // `connect_unmap`/`EventControllerFocus` reset, in one line.
            m.capturing = None;
            Cmd::None
        }
        Msg::Apply if !m.model.is_loaded || !m.new_conflicts().is_empty() => Cmd::None,
        Msg::Apply => {
            m.capturing = None;
            for action in m.taken_over() {
                m.model.working.keybindings.remove(&action);
            }
            let cfg = m.model.working.clone();
            // What an earlier Apply has written by the time of this one is not known.
            let mut since = [&m.maybe_applied[..], &m.applying].concat();
            since.push(m.model.saved.clone());
            m.applying.push(cfg.clone());
            m.asked += 1;
            let registry = m.registry.clone();
            let workers = m.workers.clone();
            m.say(APPLYING);
            Cmd::Task(Rc::new(move || {
                workers.apply(cfg.clone(), since.clone(), registry.clone())
            }))
        }
        Msg::Revert => {
            m.asked += 1;
            m.reverts = Some(m.asked);
            m.say("");
            m.capturing = None;
            m.chosen = None;
            m.read_for_revert()
        }
        Msg::ConfigLoaded { number, result } if m.follows == Some(number) => {
            m.follows = None;
            match result {
                Ok(loaded) if number == m.asked => m.follow(loaded),
                // It may be from before the Apply or Revert since then.
                Ok(_) => m.is_stale = true,
                // It was not even tried. That is made up for with the next change.
                Err(err) => tracing::warn!(%err, "cannot read what was changed elsewhere"),
            }
            Cmd::None
        }
        // What the start still reads is good as long as there is nothing else.
        Msg::ConfigLoaded { number, .. }
            if number != m.asked && (number != 0 || m.model.is_loaded) =>
        {
            Cmd::None
        }
        Msg::ConfigLoaded {
            number,
            result: Ok((cfg, damaged)),
        } => {
            m.reverts.take_if(|reverts| *reverts == number);
            // What failed since the Revert was asked for, as an Apply before it. A failure to
            // read is over.
            if !m.model.is_loaded {
                m.say("");
            }
            m.model.working = (*cfg).clone();
            m.model.saved = (*cfg).clone();
            m.model.is_loaded = true;
            m.maybe_applied.clear();
            m.wallpaper_typed = None;
            m.wallpaper_error = None;
            m.model.damaged = damaged;
            m.failures.retain(|(what, _)| *what != Failure::Read);
            m.mention("");
            // Displays is not reverted here: it has a message of its own, which the bar sends as
            // well, and never routes through this working copy.
            Cmd::None
        }
        Msg::ConfigLoaded { result: Err(_), .. } => {
            m.reverts = None;
            // The store is present but unreadable (corrupt/IO/locked).
            // `load_reportable` distinguishes this from an absent store, so we
            // must NOT adopt factory defaults here: leave `working` and `saved`
            // untouched (a corrupt read is not a clean revert) and surface the
            // failure instead of clearing the status line.
            m.fail(Failure::Read, "Could not read your saved settings");
            Cmd::None
        }
        Msg::Applied { shipped, result } => {
            // They are answered in the order they were asked for.
            if !m.applying.is_empty() {
                m.applying.remove(0);
            }
            match result {
                // `saved` is re-baselined from the snapshot the worker really
                // wrote, not from the current working copy: an edit folded
                // while the write was in flight stays dirty, because it is.
                Ok((outcome, left)) => {
                    // So does what was left out of it.
                    m.model.saved = shipped.with_from(&left, &m.model.saved);
                    m.maybe_applied.clear();
                    let done = match outcome {
                        ReloadOutcome::Reloaded => "Applied",
                        ReloadOutcome::CompositorAbsent => {
                            "Saved; will apply when the compositor starts"
                        }
                    };
                    if !m.applying.is_empty() {
                        // The next one leaves out the same.
                        m.say(APPLYING);
                    } else if left.is_empty() {
                        m.say(done);
                    } else {
                        m.say("");
                        m.fail(Failure::Left, format!("{done}, but for what is damaged"));
                    }
                    let damaged = &mut m.model.damaged;
                    damaged.extend(
                        left.into_iter()
                            .filter(|path| !damaged.contains(path))
                            .collect::<Vec<_>>(),
                    );
                }
                // The write failed, or only its answer did: the model stays dirty on
                // purpose, whatever the user puts back.
                Err(err) => {
                    m.maybe_applied.push((*shipped).clone());
                    m.is_stale = true;
                    m.fail(Failure::Save, format!("Failed to save: {err}"));
                }
            }
            m.read_for_revert()
        }
        Msg::ApplyDropped { cfg, may_be_stored } => {
            // One that could not be sent may be answered before those that wait.
            if let Some(i) = m.applying.iter().position(|sent| *sent == *cfg) {
                m.applying.remove(i);
            }
            if may_be_stored {
                m.maybe_applied.push((*cfg).clone());
                m.is_stale = true;
            }
            m.fail(Failure::Worker, worker_text(m));
            m.read_for_revert()
        }
        Msg::SettingsChanged => {
            m.is_stale = true;
            Cmd::None
        }
        Msg::BarPositionSelected(index) => {
            if let Some(position) = crate::model::BAR_POSITIONS.get(index) {
                m.model.working.appearance.bar_position = (*position).to_string();
            }
            Cmd::None
        }
        Msg::ColorSchemeSelected(index) => {
            if let Some((scheme, _)) = crate::pages::appearance::MODES.get(index) {
                let appearance = &mut m.model.working.appearance;
                appearance.color_scheme = *scheme;
                let accent = &mut appearance.palette.accent;
                *accent = crate::pages::appearance::accent_in(*scheme, accent).to_string();
            }
            Cmd::None
        }
        Msg::TitleBarsFollowMode => {
            let palette = &mut m.model.working.appearance.palette;
            palette.background = FOLLOWS_MODE.to_string();
            palette.foreground = FOLLOWS_MODE.to_string();
            Cmd::None
        }
        Msg::BarHeightChanged(v) => {
            let height = crate::pages::appearance::spin_px(v);
            m.model.working.appearance.bar_height =
                height.clamp(*BAR_HEIGHTS.start(), *BAR_HEIGHTS.end());
            Cmd::None
        }
        Msg::ColorPickerOpened(slot) => {
            m.color_picker = Some(slot);
            // The button that had the focus goes, and without a focus there are no keys.
            // Tab leads from there to the palette.
            Cmd::FocusId("appearance_picker_close".to_string())
        }
        Msg::ColorPickerClosed => close_color_picker(m),
        Msg::BackgroundPicked(packed) => {
            pick_colour(m, packed, |palette| &mut palette.background);
            close_color_picker(m)
        }
        Msg::ForegroundPicked(packed) => {
            pick_colour(m, packed, |palette| &mut palette.foreground);
            close_color_picker(m)
        }
        Msg::AccentPicked(packed) => {
            pick_colour(m, packed, |palette| &mut palette.accent);
            close_color_picker(m)
        }
        Msg::SnapGapChanged(v) => {
            m.model.working.appearance.snap_gap = crate::pages::appearance::spin_px(v);
            Cmd::None
        }
        Msg::RaiseOnFocusToggled(on) => {
            m.model.working.behavior.raise_on_focus = on;
            Cmd::None
        }
        Msg::HideBarOnFullscreenToggled(on) => {
            m.model.working.behavior.hide_bar_on_fullscreen = on;
            Cmd::None
        }
        Msg::SnapEnabledToggled(on) => {
            m.model.working.behavior.snap_enabled = on;
            Cmd::None
        }
        Msg::TerminalEdited(command) => {
            m.model.working.behavior.terminal = command;
            Cmd::None
        }
        Msg::Outputs(update) => {
            // The socket going dead needs one thing `on_outputs` (which only
            // ever touches the model) cannot express: a dead fd is
            // *permanently* readable, so the toolkit reports readiness and
            // never retires a foreign fd itself (`ui/src/window/mod.rs` —
            // "the toolkit never decides on its own that a foreign fd is
            // dead. It reports, and the owner calls `Window::unwatch`"). Left
            // watched, every poll wake would dispatch-error, warn, re-emit
            // `Disconnected` and re-render, forever. `Cmd::Unwatch` (P0-D7)
            // is the way out; the pump also latches shut so the interval
            // before this lands stays quiet. `tests/outputs_pump.rs` gates
            // on this Cmd, so it stays here rather than folding into the
            // pure model fold.
            let unwatch = matches!(&*update, crate::outputs::OutputsMsg::Disconnected)
                .then(|| {
                    m.outputs
                        .as_ref()
                        .map(crate::outputs::pump::OutputsPump::watch)
                })
                .flatten();
            crate::pages::displays::on_outputs(m, update.as_ref());
            match unwatch {
                Some(watch) => Cmd::Unwatch(watch),
                None => Cmd::None,
            }
        }
        Msg::WallpaperEdited(text) => set_wallpaper(m, text),
        Msg::WallpaperChosen(path) => {
            m.browse_in_flight = false;
            set_wallpaper(m, path.display().to_string())
        }
        Msg::WallpaperCleared => {
            m.model.working.appearance.wallpaper_set = WallpaperSet::default();
            set_wallpaper(m, String::new())
        }
        Msg::WallpaperSetSelected(index) => match pages::appearance::SETS.get(index) {
            Some((set, _)) => {
                m.model.working.appearance.wallpaper_set = *set;
                set_wallpaper(m, String::new())
            }
            None => Cmd::None,
        },
        Msg::WallpaperValidated { text, result } => {
            // A later keystroke has already superseded this answer.
            if let Some((_, stands_for)) = m.wallpaper_typed.as_mut().filter(|it| it.0 == text) {
                match result {
                    Ok(path) => {
                        // It may be another picture by now.
                        m.preview_of.take_if(|of| *of == path);
                        *stands_for = Some(Some(path.clone()));
                        m.wallpaper_error = None;
                        m.model.working.appearance.wallpaper = Some(path);
                    }
                    Err(reason) => m.wallpaper_error = Some(reason),
                }
            }
            Cmd::None
        }
        Msg::WallpaperPreviewed { path, result } => {
            if m.installed.values().any(|is| *is == path) {
                m.set_previews.insert(path.clone(), result.clone());
            }
            // There may be another wallpaper by now.
            if m.preview_of.as_ref() == Some(&path) {
                m.preview = Some(result);
            }
            Cmd::None
        }
        Msg::Themed(edit) => {
            pages::themes::edit(m, edit);
            Cmd::None
        }
        Msg::ThemesFound(answer) => {
            m.themes.asked = None;
            m.themes.answer = Some(answer);
            // If there are no lists by now, that failed.
            m.themes.is_late = true;
            Cmd::None
        }
        Msg::ThemesListed(listed) => {
            m.themes.listed = Some(listed);
            Cmd::None
        }
        Msg::ThemesLate => {
            m.themes.is_late = true;
            Cmd::None
        }
        Msg::WallpaperBrowse => {
            if !m.portal_available {
                m.fail(
                    Failure::Chooser,
                    "No file portal available; type a path instead",
                );
                Cmd::None
            } else if m.browse_in_flight {
                // The chooser is already up. Serving this click after it
                // closes is a second, unprompted dialog nobody asked for --
                // and `parent_window` is "", so neither is modal.
                Cmd::None
            } else {
                m.browse_in_flight = true;
                // What was wrong with the last try is no news of this one.
                m.failures.retain(|(what, _)| *what != Failure::Chooser);
                let handles = m.workers.clone();
                let current = m
                    .model
                    .working
                    .appearance
                    .wallpaper
                    .as_ref()
                    .map(std::path::PathBuf::from);
                Cmd::Task(Rc::new(move || {
                    handles.choose_wallpaper(current.clone());
                }))
            }
        }
        Msg::WallpaperPickerFailed(reason) => {
            m.fail(Failure::Chooser, reason);
            m.portal_available = false;
            m.browse_in_flight = false;
            Cmd::After(PORTAL_REST, Rc::new(|| Msg::WallpaperPickerRested))
        }
        Msg::WallpaperPickerRested => {
            m.portal_available = m.workers.portal_available();
            Cmd::None
        }
        // No latch: the portal answered, and answered normally. Greying
        // Browse because someone pressed Escape once is the
        // bug amendment P2-D16 records; contract §2.6's latch text is about
        // a portal that is not there.
        Msg::WallpaperPickerCancelled => {
            m.mention("Wallpaper selection cancelled");
            m.browse_in_flight = false;
            Cmd::None
        }
        // It may not have opened at all, which has to be said whatever else is pending.
        Msg::WallpaperPickerEnded => {
            m.fail(
                Failure::Chooser,
                "No wallpaper chosen: the file dialog was closed, or could not open",
            );
            m.browse_in_flight = false;
            Cmd::None
        }
        Msg::WorkspaceRenamed(index, text) => {
            pages::workspaces::rename_workspace(&mut m.model.working, index, &text);
            Cmd::None
        }
        Msg::WorkspaceAdded => {
            pages::workspaces::add_workspace(&mut m.model.working);
            Cmd::None
        }
        Msg::WorkspaceRemoved(index) => {
            pages::workspaces::remove_workspace(&mut m.model.working, index);
            Cmd::None
        }
        // --- Keybindings (P3) -------------------------------------------
        Msg::CaptureArmed(action) => {
            // Starting a new capture supersedes any row already pending --
            // the view renders "Press a key…" from `capturing` alone, so the
            // superseded row's button goes back to "Set" on the same frame.
            m.capturing = Some(action);
            m.held = Default::default();
            Cmd::None
        }
        Msg::CaptureCancelled => {
            m.capturing = None;
            Cmd::None
        }
        // --- Displays (P4) -----------------------------------------------
        Msg::HeadDragBegan(x, y) => {
            crate::pages::displays::canvas::drag_began(&mut m.displays, x, y);
            crate::pages::displays::controls::repopulate(&mut m.displays);
            Cmd::None
        }
        Msg::HeadDragged(x, y) => {
            crate::pages::displays::canvas::dragged(&mut m.displays, x, y);
            Cmd::None
        }
        Msg::HeadDragEnded(x, y) => {
            crate::pages::displays::canvas::drag_ended(&mut m.displays, x, y);
            Cmd::None
        }
        Msg::HeadSelected(i) => {
            crate::pages::displays::controls::select(&mut m.displays, i);
            Cmd::None
        }
        Msg::HeadPlaced(i) => {
            crate::pages::displays::controls::pick_place(&mut m.displays, i);
            Cmd::None
        }
        Msg::HeadEnabledToggled(on) => {
            crate::pages::displays::controls::set_enabled(&mut m.displays, on);
            Cmd::None
        }
        Msg::ResolutionSelected(i) => {
            crate::pages::displays::controls::pick_resolution(&mut m.displays, i);
            Cmd::None
        }
        Msg::RefreshSelected(i) => {
            crate::pages::displays::controls::pick_refresh(&mut m.displays, i);
            Cmd::None
        }
        Msg::HeadScaleChanged(v) => {
            crate::pages::displays::controls::set_scale(&mut m.displays, v);
            Cmd::None
        }
        Msg::TransformSelected(i) => {
            crate::pages::displays::controls::pick_transform(&mut m.displays, i);
            Cmd::None
        }
        Msg::DisplaysApply => {
            crate::pages::displays::submit(m);
            Cmd::None
        }
        Msg::DisplaysRevert => {
            crate::pages::displays::revert(m);
            Cmd::None
        }
        Msg::KeyCaptured { keysym, mods } => {
            // `false` means `combo_from_keysym` declined -- a modifier, which is
            // on the way to a shortcut or one by itself, as is known once it is
            // let go. Nothing armed is inert:
            // `capture_key` already declines an unarmed press (deviation
            // P3-D1); this is the second gate, for a message that reached
            // the queue some other way.
            if let Some(action) = m.capturing.clone() {
                if pages::keybindings::apply_capture(&mut m.model.working, &action, keysym, mods) {
                    m.capturing = None;
                } else {
                    m.held.press(keysym, mods);
                }
            }
            Cmd::None
        }
        Msg::KeyReleased { keysym } => {
            let alone = m.held.release(keysym);
            if let Some(combo) = alone
                && let Some(action) = m.capturing.take()
            {
                pages::keybindings::set_binding(&mut m.model.working, &action, combo);
            }
            Cmd::None
        }
    };
    let can_edit = m.can_edit();
    let cmd = match m.chosen.take_if(|_| can_edit) {
        Some(path) => Cmd::Batch(vec![cmd, set_wallpaper(m, path.display().to_string())]),
        None => cmd,
    };
    let cmd = match m.read_changes() {
        Cmd::None => cmd,
        read => Cmd::Batch(vec![cmd, read]),
    };
    m.settle();
    // As the rest of the desktop, which has it once it is applied.
    icedtea_ui::icons::choose_theme(m.model.saved.themes.icons.as_deref());
    let more = [
        m.preview_wallpaper(),
        m.preview_sets(),
        m.find_themes(),
        m.let_it_rest(),
        m.close(),
    ];
    let cmd = more.into_iter().fold(cmd, |cmd, more| match more {
        Cmd::None => cmd,
        more => Cmd::Batch(vec![cmd, more]),
    });
    crate::probe::report(&format!("page {}", m.page.name()));
    crate::probe::report(&format!("status {}", bar_text(m)));
    for line in state_report_lines(m) {
        crate::probe::report(&line);
    }
    cmd
}

/// Fold those of `all` that are to be. What the last one says stays.
fn fold_all(m: &mut SettingsModel, all: [(bool, Msg); 2]) -> Cmd<Msg> {
    let all = all.into_iter().filter(|(is_to_be, _)| *is_to_be);
    Cmd::Batch(all.map(|(_, msg)| update(m, msg)).collect())
}

/// Whether folding `msg` changes what is set of the displays, after which what came of the last
/// Apply says nothing any more.
fn is_display_edit(msg: &Msg) -> bool {
    matches!(
        msg,
        Msg::HeadDragBegan(..)
            | Msg::HeadPlaced(_)
            | Msg::HeadEnabledToggled(_)
            | Msg::ResolutionSelected(_)
            | Msg::RefreshSelected(_)
            | Msg::HeadScaleChanged(_)
            | Msg::TransformSelected(_)
    )
}

/// Whether folding `msg` changes the settings, or begins to.
fn is_edit(msg: &Msg) -> bool {
    let begins = matches!(msg, Msg::CaptureArmed(_) | Msg::WallpaperBrowse);
    begins || clears_status(msg)
}

/// Whether folding `msg` is a user edit, and so clears the status line.
///
/// The status is what the app has to *say*; the dirty hint is a standing
/// state. Letting dirty win outright (what the GTK `update_footer` closure
/// did, and what this used to copy) meant "Failed to save: …" — which
/// deliberately leaves the model dirty — could never be displayed at all,
/// nor "Applying…", nor that the picker is unavailable. So the
/// status wins while it is fresh, and the user's next edit is what makes it
/// stale. What is only said for a while never wins: `SettingsModel::settle` drops it. Exhaustive on purpose: a new `Msg` has to decide.
fn clears_status(msg: &Msg) -> bool {
    match msg {
        Msg::BarPositionSelected(_)
        | Msg::ColorSchemeSelected(_)
        | Msg::TitleBarsFollowMode
        | Msg::BarHeightChanged(_)
        | Msg::BackgroundPicked(_)
        | Msg::ForegroundPicked(_)
        | Msg::AccentPicked(_)
        | Msg::SnapGapChanged(_)
        | Msg::RaiseOnFocusToggled(_)
        | Msg::HideBarOnFullscreenToggled(_)
        | Msg::SnapEnabledToggled(_)
        | Msg::TerminalEdited(_)
        | Msg::Themed(_)
        | Msg::WallpaperEdited(_)
        | Msg::WallpaperCleared
        | Msg::WallpaperSetSelected(_)
        | Msg::WallpaperChosen(_)
        | Msg::WorkspaceRenamed(..)
        | Msg::WorkspaceAdded
        | Msg::WorkspaceRemoved(_)
        | Msg::KeyCaptured { .. }
        | Msg::KeyReleased { .. } => true,
        Msg::PageSelected(_)
        | Msg::Wanted(_)
        | Msg::Narrowed(_)
        | Msg::SaidLongEnough(_)
        | Msg::ApplyAll
        | Msg::RevertAll
        | Msg::CloseAsked
        | Msg::CloseApplied
        | Msg::CloseDiscarded
        | Msg::CloseCancelled
        | Msg::CloseWaited(_)
        | Msg::Activated(_)
        | Msg::WallpaperPreviewed { .. }
        | Msg::ThemesFound(_)
        | Msg::ThemesListed(_)
        | Msg::ThemesLate
        | Msg::Apply
        | Msg::Revert
        | Msg::Applied { .. }
        | Msg::ApplyDropped { .. }
        | Msg::ConfigLoaded { .. }
        | Msg::SettingsChanged
        | Msg::ColorPickerOpened(_)
        | Msg::ColorPickerClosed
        | Msg::Outputs(_)
        | Msg::WallpaperBrowse
        | Msg::WallpaperValidated { .. }
        | Msg::WallpaperPickerFailed(_)
        | Msg::WallpaperPickerRested
        | Msg::WallpaperPickerCancelled
        | Msg::WallpaperPickerEnded
        | Msg::CaptureArmed(_)
        | Msg::CaptureCancelled
        | Msg::HeadDragBegan(..)
        | Msg::HeadDragged(..)
        | Msg::HeadDragEnded(..)
        | Msg::HeadSelected(_)
        | Msg::HeadPlaced(_)
        | Msg::HeadEnabledToggled(_)
        | Msg::ResolutionSelected(_)
        | Msg::RefreshSelected(_)
        | Msg::HeadScaleChanged(_)
        | Msg::TransformSelected(_)
        | Msg::DisplaysRevert
        | Msg::DisplaysApply => false,
    }
}

/// The `state <key> <value…>` lines the probe report carries (plan P4-D10).
///
/// M5-D9's `probe`/`alloc` lines carry geometry only, and the Displays drag
/// gate has to assert the *model's* rectangle. These lines are what it, and that
/// of the drop-down lists, read; they are written by the same once-per-changed-frame writer as the
/// other two kinds.
#[must_use]
pub fn state_report_lines(m: &SettingsModel) -> Vec<String> {
    let position = m
        .displays
        .selected
        .and_then(|i| {
            crate::pages::displays::state::edits(&m.displays)
                .get(i)?
                .position
        })
        .map_or_else(|| "none".to_string(), |(x, y)| format!("{x} {y}"));
    let selected = m
        .displays
        .selected
        .map_or_else(|| "none".to_string(), |i| i.to_string());
    let scale = crate::pages::displays::controls::scale_value(&m.displays);
    vec![
        format!("state displays.position {position}"),
        format!("state displays.selected {selected}"),
        format!(
            "state displays.dirty {}",
            crate::pages::displays::state::is_edited(&m.displays)
        ),
        format!("state displays.scale {scale}"),
        format!("state displays.in_flight {}", m.displays_in_flight),
        format!(
            "state displays.transform {}",
            crate::pages::displays::controls::transform_index(&m.displays)
        ),
        format!(
            "state appearance.bar_position {}",
            m.model.working.appearance.bar_position
        ),
        format!(
            "state themes.gtk {}",
            m.model.working.themes.gtk.as_deref().unwrap_or("none")
        ),
        format!(
            "state themes.icons {}",
            m.model.working.themes.icons.as_deref().unwrap_or("none")
        ),
        format!(
            "state themes.cursor_size {}",
            m.model.working.themes.cursor_size.unwrap_or(0)
        ),
    ]
}

/// What the footer's status label shows, the first of these that there is:
///
/// 1. what went wrong last;
/// 2. that a worker is missing without which nothing can be saved or read back, a fact about
///    this process that nothing clears;
/// 3. why the controls are off: that a Revert reads, or that the saved settings are yet to come;
/// 4. which shortcuts are why nothing can be applied;
/// 5. what the app last said, which is nothing that went well while there are changes to apply;
/// 6. that there are changes to apply, if nothing else is said of the displays that have some;
/// 7. that any other worker is missing: without the file chooser all can be saved.
///
/// So nothing that is only slow, or fine, hides what is wrong. That goes away once it works,
/// or with the next thing that the user does about it: an edit, Apply or Revert.
///
/// After that, what is damaged, as long as it is.
#[must_use]
pub fn footer_text(m: &SettingsModel) -> String {
    let (first, damage) = footer_texts(m);
    sentences([first, damage])
}

/// `texts` that say something, each once.
fn sentences<const N: usize>(texts: [String; N]) -> String {
    let mut all: Vec<String> = Vec::new();
    for text in texts {
        if !text.is_empty() && !all.contains(&text) {
            all.push(text);
        }
    }
    all.join(". ")
}

/// The first of those that there is, and what is damaged.
fn footer_texts(m: &SettingsModel) -> (String, String) {
    let is_save_path_down = !m.workers.reload_available() || !m.workers.fs_available();
    let said = m.said();
    let conflict = conflict_text(m);
    let first = if !m.failures.is_empty() {
        &said
    } else if is_save_path_down {
        &m.worker_warning
    } else if m.is_reverting() {
        READING
    } else if !m.model.is_loaded {
        NOT_LOADED
    } else if !conflict.is_empty() {
        &conflict
    } else if !said.is_empty() {
        &said
    } else if m.is_dirty() || m.displays_status.is_empty() && pages::displays::can_revert(m) {
        UNSAVED
    } else {
        &m.worker_warning
    };
    (first.to_string(), damage_text(&m.model.damaged))
}

/// What the bar says: [`footer_text`], after what there is to say of the displays.
#[must_use]
pub fn bar_text(m: &SettingsModel) -> String {
    let (own, damage) = footer_texts(m);
    if m.is_asked_to_close() {
        return sentences([CLOSING.to_string(), conflict_text(m)]);
    }
    sentences([m.displays_status.clone(), own, damage])
}

/// Whether the bar's Apply does anything.
fn can_apply_all(m: &SettingsModel) -> bool {
    m.can_save() || pages::displays::can_apply(m)
}

/// What a request to close the window is to come as, if it is not to close.
///
/// It closes the second time, so that nothing here can keep it open for good, but only if the user
/// was at the window since the first: that may have been a click in the taskbar on one that is
/// minimized, or on another workspace, where nobody has seen what it asks.
#[must_use]
pub fn instead_of_closing(m: &SettingsModel) -> Option<Msg> {
    let is_answered = !matches!(m.closing, Closing::No | Closing::Asked { is_seen: false });
    (!is_answered && m.is_unsaved()).then_some(Msg::CloseAsked)
}

/// Which shortcut is for which actions, if that is why nothing can be applied.
fn conflict_text(m: &SettingsModel) -> String {
    let text = |(combo, actions): (_, Vec<String>)| {
        let combo = pages::keybindings::format_combo(&combo);
        let names = actions
            .iter()
            .map(|action| pages::keybindings::action_name(action));
        let names = names.collect::<Vec<_>>().join(" and ");
        format!("{combo} is set for {names}. Set another for one of them to be able to apply")
    };
    let first = m.new_conflicts().into_iter().next();
    first.map(text).unwrap_or_default()
}

/// The whole window, rebuilt from the model on every frame: the list of the pages at the left,
/// and beside it the page over the bar.
#[must_use]
pub fn view(m: &SettingsModel) -> View<Msg> {
    let editable = |body: View<Msg>| body.sensitive(m.can_edit());
    let pages = stack([
        page(PageId::Appearance, editable(pages::appearance::view(m))),
        page(PageId::Themes, editable(pages::themes::view(m))),
        page(PageId::Behavior, editable(pages::behavior::view(m))),
        page(PageId::Workspaces, editable(pages::workspaces::view(m))),
        page(PageId::Keybindings, editable(pages::keybindings::view(m))),
        page(PageId::Displays, pages::displays::view(m)),
    ])
    .visible_child(m.page.name())
    .id("pages")
    .halign(Align::Fill)
    .vexpand(true);
    let content = box_(Orientation::Vertical, std::iter::once(pages).chain(bar(m)))
        .id("content")
        .hexpand(true)
        .valign(Align::Fill);
    let root = box_(
        Orientation::Horizontal,
        [pages::nav(m.page, m.is_narrow), content],
    );
    let root = match m.is_narrow {
        true => root.class("narrow"),
        false => root,
    };
    root.id("root")
        .halign(Align::Fill)
        .vexpand(true)
        .on_key({
            // Armed from the model each frame (deviation P3-D1): an unarmed
            // handler must decline, or `GenericC::on_event` sets `cx.handled`
            // for every key press and M3's P4-D19 whole-dispatch stop swallows
            // the keystroke a focused `Entry` was waiting for.
            let armed = m.capturing.is_some();
            let is_asked = m.is_asked_to_close();
            let has_picker = m.page == PageId::Appearance && m.color_picker.is_some();
            move |ev| {
                let is_escape =
                    ev.pressed && ev.keysym.raw() == xkbcommon::xkb::keysyms::KEY_Escape;
                if is_escape && is_asked {
                    return Some(Msg::CloseCancelled);
                }
                if is_escape && has_picker {
                    return Some(Msg::ColorPickerClosed);
                }
                pages::keybindings::capture_key(armed, ev)
            }
        })
        .on_key_released({
            let armed = m.capturing.is_some();
            move |ev| pages::keybindings::release_key(armed, ev)
        })
}

/// One stack page over a body that sizes itself: scrollable, because the
/// window may be shorter than the body and the bar below must stay put.
/// A body must not `vexpand`: a scroller has no spare height to hand out, and
/// an expanding child asks for none of its own.
fn page(page: PageId, body: View<Msg>) -> View<Msg> {
    let scroller = scrolled_window(body.valign(Align::Start))
        .hscrollbar_policy(Policy::Never)
        .halign(Align::Fill)
        .vexpand(true);
    stack_page(page.name(), page.title(), scroller)
}

/// How tall the bar's text gets, about five lines, before it scrolls.
const STATUS_MAX_PX: i32 = 90;

/// The bar at the bottom, for as long as there is something to say, or to apply: the text, and
/// Revert and Apply. They are for all pages.
///
/// The text takes what the buttons leave, on several lines if need be: their place is the same
/// whatever it says, and the bottom of the window stays where it is.
fn bar(m: &SettingsModel) -> Option<View<Msg>> {
    let text = bar_text(m);
    if text.is_empty() {
        return None;
    }
    // The list of damaged settings can be longer than the window is
    // wide, and than there is room for on several lines.
    let status = scrolled_window(crate::pages::text(&text).id("status"))
        .id("status_scroll")
        .hscrollbar_policy(Policy::Never)
        .propagate_natural_height(true)
        .max_content_height(STATUS_MAX_PX)
        .valign(Align::Center)
        .hexpand(true);
    let mut parts = vec![status];
    let choice = |id: &str, name: &str, msg: Msg| {
        button(name).id(id).key(id).valign(Align::End).on_click(msg)
    };
    let is_asked = m.is_asked_to_close();
    if is_asked {
        parts.extend([
            choice("close_cancel", "Cancel", Msg::CloseCancelled),
            choice("close_discard", "Discard", Msg::CloseDiscarded),
            choice("close_apply", "Apply", Msg::CloseApplied)
                .class("suggested-action")
                .sensitive(can_apply_all(m)),
        ]);
    }
    let is_changed = m.is_dirty() || !m.model.is_loaded || pages::displays::can_revert(m);
    if is_changed && !is_asked {
        // Something to apply is not enough: a worker that never started accepts the
        // request and never answers, so the button would stay live and
        // the bar would park on "Applying…" for the session. Revert
        // reads the store on the filesystem worker; Apply writes it on
        // the reload worker.
        parts.push(
            choice("revert", "Revert", Msg::RevertAll)
                .sensitive(m.can_reload() || pages::displays::can_revert(m)),
        );
        parts.push(
            choice("apply", "Apply", Msg::ApplyAll)
                .class("suggested-action")
                .sensitive(can_apply_all(m)),
        );
    }
    let bar = box_(Orientation::Horizontal, parts).spacing(10);
    Some(bar.id("footer").halign(Align::Fill))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        APPLYING, CHANGED_ELSEWHERE, ColorSlot, Failure, Msg, SettingsModel, UNSAVED, WallpaperSet,
        bar_text, footer_text, update, view,
    };
    use crate::compositor_reload::ReloadOutcome;
    use crate::pages::{self, PageId};
    use icedtea_registry_schema::ColorScheme;
    use icedtea_registry_schema::theme::FOLLOWS_MODE;
    use icedtea_ui::view::Cmd;

    /// `Msg` crosses a thread boundary on the inbox (M5-D2), so it must be
    /// `Send` — which is what forbids `Rc` in a payload.
    #[test]
    fn msg_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Msg>();
    }

    /// A model over a real (empty) config store, plus the worker queues its
    /// `Cmd::Task`s land on. The `TempDir` must be held for the db path to
    /// stay valid.
    fn model() -> (SettingsModel, tempfile::TempDir, TestWorkers) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (workers, reload, portal, fs) = crate::ipc::handles_for_test();
        (
            SettingsModel::new(direct_registry(), workers),
            dir,
            TestWorkers { reload, portal, fs },
        )
    }

    /// A hermetic registry: an in-memory store, no bus, no file.
    pub(crate) fn direct_registry() -> icedtea_registry::Registry {
        let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema())
            .expect("in-memory store");
        icedtea_registry::Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)))
    }

    /// The worker queues a [`test_model`] hands its `Cmd::Task`s to.
    ///
    /// No thread and no D-Bus: `ipc::spawn` (which this used to call) blocking-calls
    /// `ReloadConfig` on whatever owns
    /// `org.icedtea.Compositor` there — a unit test that forced a real
    /// compositor to reload (finding 15). `handles_for_test` (P1-D8) is the
    /// sanctioned shape; [`TestWorkers::settle`] plays the queued filesystem
    /// work back by hand, synchronously, so a test can still assert on what
    /// the answer does to the model.
    pub(crate) struct TestWorkers {
        pub reload: crossbeam_channel::Receiver<crate::ipc::reload::ReloadRequest>,
        pub portal: crossbeam_channel::Receiver<crate::ipc::portal::PortalRequest>,
        pub fs: crossbeam_channel::Receiver<crate::ipc::fs::FsRequest>,
    }

    impl TestWorkers {
        /// Run every queued filesystem request the way the worker would, and
        /// fold its answer — the loop's `Cmd::Task` plus inbox round trip,
        /// collapsed into one synchronous call.
        pub fn settle(&self, m: &mut SettingsModel) {
            while let Ok(request) = self.fs.try_recv() {
                let msg = match request {
                    crate::ipc::fs::FsRequest::Shutdown => continue,
                    crate::ipc::fs::FsRequest::ValidateWallpaper { text } => {
                        Msg::WallpaperValidated {
                            text: text.clone(),
                            result: crate::pages::appearance::validate_wallpaper(&text)
                                .map(|path| path.display().to_string()),
                        }
                    }
                    crate::ipc::fs::FsRequest::PreviewWallpapers { mut paths } => {
                        let path = paths.remove(0);
                        assert!(paths.is_empty(), "no test here has the sets");
                        let result = crate::wallpaper::preview(std::path::Path::new(&path));
                        Msg::WallpaperPreviewed { path, result }
                    }
                    crate::ipc::fs::FsRequest::FindThemes { wanted } => {
                        let listed = crate::themes::list().into();
                        let _ = update(m, Msg::ThemesListed(listed));
                        let pictures = crate::themes::look(&wanted).into();
                        Msg::ThemesFound(crate::themes::Answer { wanted, pictures })
                    }
                    crate::ipc::fs::FsRequest::LoadConfig {
                        registry, number, ..
                    } => {
                        let result = crate::model::load(&registry);
                        Msg::ConfigLoaded { number, result }
                    }
                };
                let next = update(m, msg);
                if !is_idle(&next) {
                    run_task(&next);
                }
            }
        }
    }

    /// A model with worker *queues* and no window, and the receivers behind
    /// them. The queues must be held: dropping them makes every `Cmd::Task`'s
    /// send fail.
    pub(crate) fn test_model() -> (SettingsModel, TestWorkers) {
        let (workers, reload, portal, fs) = crate::ipc::handles_for_test();
        let cfg = icedtea_registry_schema::default_config();
        let model = SettingsModel {
            model: crate::model::Model {
                working: cfg.clone(),
                saved: cfg,
                is_loaded: true,
                damaged: Vec::new(),
            },
            registry: direct_registry(),
            page: crate::pages::PageId::Appearance,
            status: String::new(),
            failures: Vec::new(),
            worker_warning: String::new(),
            capturing: None,
            held: Default::default(),
            conflicts: Vec::new(),
            wallpaper_typed: None,
            wallpaper_error: None,
            installed: super::Installed::new(),
            set_previews: Default::default(),
            sets_asked: Vec::new(),
            preview_of: None,
            preview: None,
            themes: super::ThemesState::default(),
            closing: super::Closing::No,
            closings: 0,
            is_active: true,
            displays_unsettled: false,
            portal_available: true,
            browse_in_flight: false,
            chosen: None,
            applying: Vec::new(),
            maybe_applied: Vec::new(),
            asked: 0,
            reverts: None,
            is_stale: false,
            follows: None,
            fleeting: (String::new(), 0),
            is_narrow: false,
            color_picker: None,
            displays: crate::pages::displays::state::DisplaysState::new(),
            displays_status: String::new(),
            displays_in_flight: false,
            outputs_available: false,
            outputs: None,
            workers,
        };
        (model, TestWorkers { reload, portal, fs })
    }

    #[test]
    fn a_bar_position_pick_writes_the_domain_value_not_the_index() {
        let (mut m, _workers) = test_model();
        update(&mut m, Msg::BarPositionSelected(1));
        assert_eq!(m.model.working.appearance.bar_position, "bottom");
        update(&mut m, Msg::BarPositionSelected(0));
        assert_eq!(m.model.working.appearance.bar_position, "top");
    }

    #[test]
    fn an_out_of_domain_bar_position_index_is_ignored() {
        let (mut m, _workers) = test_model();
        let before = m.model.working.appearance.bar_position.clone();
        update(&mut m, Msg::BarPositionSelected(99));
        assert_eq!(
            m.model.working.appearance.bar_position, before,
            "an index BAR_POSITIONS does not have leaves the model alone"
        );
    }

    #[test]
    fn the_pixel_spin_buttons_write_clamped_integers() {
        let (mut m, _workers) = test_model();
        update(&mut m, Msg::BarHeightChanged(31.6));
        update(&mut m, Msg::SnapGapChanged(-4.0));
        assert_eq!(m.model.working.appearance.bar_height, 32);
        assert_eq!(m.model.working.appearance.snap_gap, 0);
        assert!(m.model.is_dirty(), "an edit makes the model dirty");
    }

    /// The registry refuses a height that the bar cannot have, and all else that is applied with it.
    // Mutation checks: let the message go below, and above, what there can be.
    #[test]
    fn the_smallest_and_the_largest_bar_height_can_be_saved() {
        for (asked, is) in [(0.0, 28), (1000.0, 96)] {
            let (mut m, _workers) = test_model();
            let opened = m.model.saved.clone();
            update(&mut m, Msg::BarHeightChanged(asked));
            assert_eq!(m.model.working.appearance.bar_height, is);
            crate::model::apply(&m.model.working, &[&opened], &m.registry).expect("it is taken");
        }
    }

    #[test]
    fn a_colour_pick_writes_hex_and_closes_the_picker() {
        let (mut m, _workers) = test_model();
        update(&mut m, Msg::ColorPickerOpened(ColorSlot::Accent));
        assert_eq!(m.color_picker, Some(ColorSlot::Accent));
        let packed = crate::pages::appearance::hex_to_packed("#26a269");
        let cmd = update(&mut m, Msg::AccentPicked(packed));
        // The keys go on from where the user opened it.
        assert!(matches!(cmd, Cmd::FocusId(id) if id == "appearance_accent"));
        assert_eq!(m.model.working.appearance.palette.accent, "#26a269");
        assert_eq!(m.color_picker, None, "picking closes the picker");
    }

    /// The colour that a mode has itself is there to go back to, and then follows the mode again.
    // Mutation check: store it written out.
    #[test]
    fn the_modes_own_colour_is_no_choice() {
        let (mut m, _workers) = test_model();
        for scheme in ColorScheme::ALL {
            let index = crate::pages::appearance::MODES
                .iter()
                .position(|(it, _)| *it == scheme)
                .expect("offered");
            update(&mut m, Msg::ColorSchemeSelected(index));
            assert_eq!(m.model.working.appearance.color_scheme, scheme);
            let packed =
                |hex: &str| Msg::AccentPicked(crate::pages::appearance::hex_to_packed(hex));
            update(&mut m, packed("#26a269"));
            assert_eq!(m.model.working.appearance.palette.accent, "#26a269");
            update(&mut m, packed(&scheme.palette().accent));
            assert_eq!(m.model.working.appearance.palette.accent, FOLLOWS_MODE);
        }
    }

    #[test]
    fn the_three_colour_slots_are_independent() {
        let (mut m, _workers) = test_model();
        update(
            &mut m,
            Msg::BackgroundPicked(crate::pages::appearance::hex_to_packed("#241f31")),
        );
        update(
            &mut m,
            Msg::ForegroundPicked(crate::pages::appearance::hex_to_packed("#f6f5f4")),
        );
        let palette = &m.model.working.appearance.palette;
        assert_eq!(palette.background, "#241f31");
        assert_eq!(palette.foreground, "#f6f5f4");
        assert_eq!(
            palette.accent,
            icedtea_registry_schema::default_config()
                .appearance
                .palette
                .accent,
            "the untouched slot is untouched"
        );
    }

    #[test]
    fn closing_the_picker_leaves_the_model_alone() {
        let (mut m, _workers) = test_model();
        update(&mut m, Msg::ColorPickerOpened(ColorSlot::Background));
        update(&mut m, Msg::ColorPickerClosed);
        assert_eq!(m.color_picker, None);
        assert!(!m.model.is_dirty(), "opening and closing edits nothing");
    }

    /// Mutation check: make `Msg::PageSelected` ignore its index; this fails
    /// on the `Workspaces` assertion. Restore.
    #[test]
    fn selecting_a_page_moves_the_model_and_cancels_a_capture() {
        let (mut m, _dir, _workers) = model();
        m.capturing = Some("close".to_string());
        update(&mut m, Msg::PageSelected(PageId::Workspaces.index()));
        assert_eq!(m.page, PageId::Workspaces);
        assert_eq!(m.capturing, None, "a page switch cancels an armed capture");
    }

    /// Dirty is computed from working != saved, never a flag (spec §5.1).
    #[test]
    fn dirty_is_computed_and_revert_clears_it() {
        let (mut m, _dir, workers) = model();
        assert!(!m.is_dirty(), "a freshly loaded model is clean");
        m.model.working.appearance.palette.accent = "#ff00aa".to_string();
        assert!(m.is_dirty());
        // Revert reads `redb`, which `update` must not do on the loop thread
        // (spec D8): it leaves through `Cmd::Task` and comes back as
        // `Msg::ConfigLoaded`, which `settle` plays back here.
        let cmd = update(&mut m, Msg::Revert);
        assert!(
            matches!(cmd, Cmd::Task(_)),
            "the store is read on the worker, never inside update"
        );
        run_task(&cmd);
        workers.settle(&mut m);
        assert!(!m.is_dirty(), "Revert reloads both halves from disk");
        assert_eq!(m.status, "");
    }

    /// The working copy is the defaults then. Applied, they would replace all that
    /// the user has saved.
    #[test]
    fn settings_that_could_not_be_read_are_not_applied_over() {
        let (mut m, _dir, workers) = model();
        let mut saved = icedtea_registry_schema::default_config();
        saved.workspace_names = vec!["mine".to_string()];
        saved.save(&m.registry).expect("save");
        m.model.is_loaded = false;
        assert!(is_idle(&update(&mut m, Msg::Apply)));
        assert_eq!(footer_text(&m), super::NOT_LOADED);
        run_task(&update(&mut m, Msg::Revert));
        workers.settle(&mut m);
        assert_eq!(m.model.working.workspace_names, ["mine"]);
        assert_eq!(m.status, "");
        assert!(matches!(update(&mut m, Msg::Apply), Cmd::Task(_)));
    }

    /// The three Apply outcomes are the three `main.rs:136-158` shipped.
    #[test]
    fn the_three_apply_outcomes_set_status_and_the_saved_snapshot() {
        let (mut m, _dir, _workers) = model();
        m.model.working.appearance.palette.accent = "#ff00aa".to_string();

        let shipped = |m: &SettingsModel| std::sync::Arc::new(m.model.working.clone());

        let snapshot = shipped(&m);
        update(
            &mut m,
            Msg::Applied {
                shipped: snapshot,
                result: Ok((ReloadOutcome::Reloaded, Vec::new())),
            },
        );
        assert!(
            !m.is_dirty(),
            "a reload snapshots what was written into saved"
        );
        assert_eq!(m.status, "Applied");

        m.model.working.appearance.palette.accent = "#00ff00".to_string();
        let snapshot = shipped(&m);
        update(
            &mut m,
            Msg::Applied {
                shipped: snapshot,
                result: Ok((ReloadOutcome::CompositorAbsent, Vec::new())),
            },
        );
        assert!(!m.is_dirty());
        assert_eq!(m.status, "Saved; will apply when the compositor starts");

        m.model.working.appearance.palette.accent = "#0000ff".to_string();
        let snapshot = shipped(&m);
        update(
            &mut m,
            Msg::Applied {
                shipped: snapshot,
                result: Err("disk on fire".to_string()),
            },
        );
        assert!(m.is_dirty(), "a failed write leaves the edit unsaved");
        assert_eq!(m.said(), "Failed to save: disk on fire");
        assert_eq!(
            footer_text(&m),
            "Failed to save: disk on fire",
            "a failure the model stays dirty for must still be readable"
        );
    }

    /// Apply saves all but what is damaged, which stays and is named, and leaves
    /// alone what is not its own.
    // Mutation check: say "Applied" and no more, or save the displays too.
    #[test]
    fn an_apply_over_a_damaged_value_saves_the_rest_and_says_so() {
        use icedtea_registry_schema::{Config, behavior, displays, keybindings, launcher};
        let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema())
            .expect("in-memory store");
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        let registry = icedtea_registry::Registry::direct(store.clone());
        let damaged = [
            behavior::TERMINAL.to_string(),
            keybindings::path_for("newer"),
            format!("{}/DP-1", displays::ROOT),
            launcher::recency_path("foot"),
        ];
        for path in &damaged {
            let store = store.lock().expect("the store");
            store.set_raw(path, &[250, 1]).expect("a damaged value");
        }
        let (workers, _reload, _portal, _fs) = crate::ipc::handles_for_test();
        let mut m = SettingsModel::new(registry.clone(), workers);
        for path in &damaged {
            assert!(footer_text(&m).contains(path), "{path}");
        }
        m.model.working.appearance.palette.accent = "#ff00aa".to_string();
        m.model.working.behavior.terminal = "mine".to_string();
        m.model.working.keybindings.remove("close").expect("bound");

        let shipped = std::sync::Arc::new(m.model.working.clone());
        let apply = |cfg: &Config, saved: &Config| {
            let left = crate::model::apply(cfg, &[saved], &registry)?;
            Ok((ReloadOutcome::CompositorAbsent, left))
        };
        let result = apply(&shipped, &m.model.saved);
        update(&mut m, Msg::Applied { shipped, result });

        assert!(m.is_dirty(), "the terminal is not saved");
        let mut saved = m.model.working.clone();
        saved.behavior.terminal = behavior::DEFAULT_TERMINAL.to_string();
        assert_eq!(m.model.saved, saved, "and all else is");
        let status = footer_text(&m);
        assert!(status.starts_with("Saved; will apply"), "{status}");
        assert!(status.contains("but for what is damaged"), "{status}");
        for path in &damaged {
            assert_eq!(status.matches(&**path).count(), 1, "{path} in {status}");
        }
        let stored = Config::load(&registry).expect("it loads");
        m.model.working.behavior.terminal = behavior::DEFAULT_TERMINAL.to_string();
        assert_eq!(stored, m.model.working);
        assert_eq!(stored.appearance.palette.accent, "#ff00aa");
        assert!(!stored.keybindings.contains_key("close"));
        for path in &damaged {
            registry.get_stored(path).expect_err("left as it was");
        }

        // The user does as they are told, and applies again.
        m.model.working.behavior.terminal = "mine".to_string();
        registry.unset(behavior::TERMINAL).expect("unset");
        assert!(m.is_dirty());
        let shipped = std::sync::Arc::new(m.model.working.clone());
        let result = apply(&shipped, &m.model.saved);
        update(&mut m, Msg::Applied { shipped, result });
        assert!(!m.is_dirty());
        let stored = Config::load(&registry).expect("it loads");
        assert_eq!(stored.behavior.terminal, "mine");
    }

    /// The user clears what is damaged, as they are told.
    // Mutation check: go on saying that it was left out.
    #[test]
    fn what_was_left_out_is_over_once_it_is_not_damaged_any_more() {
        let (mut m, workers) = test_model();
        update(&mut m, Msg::TerminalEdited("mine".to_string()));
        let shipped = std::sync::Arc::new(m.model.working.clone());
        let left = vec![icedtea_registry_schema::behavior::TERMINAL.to_string()];
        let result = Ok((ReloadOutcome::Reloaded, left));
        update(&mut m, Msg::Applied { shipped, result });
        assert!(footer_text(&m).contains("but for what is damaged"));
        run_task(&update(&mut m, Msg::SettingsChanged));
        workers.settle(&mut m);
        assert_eq!(m.model.working.behavior.terminal, "mine");
        assert_eq!(footer_text(&m), UNSAVED);
    }

    /// An edit made while an Apply is in flight is still unsaved when the
    /// answer lands: `saved` is re-baselined from the snapshot the worker
    /// really wrote, never from the working copy as it is by then.
    ///
    /// Mutation check: `m.model.saved = m.model.working.clone()` in the
    /// `Applied` arm again (what it did) and both assertions fail — the app
    /// reports "Applied" over an edit that never reached disk.
    #[test]
    fn an_edit_folded_during_an_apply_is_not_marked_saved() {
        let (mut m, _dir, workers) = model();
        m.model.working.appearance.palette.accent = "#ff00aa".to_string();

        let cmd = update(&mut m, Msg::Apply);
        run_task(&cmd);
        let shipped = match workers.reload.try_recv() {
            Ok(crate::ipc::reload::ReloadRequest::Apply { cfg, .. }) => cfg,
            other => panic!("expected a queued Apply, got one: {}", other.is_ok()),
        };

        // The user toggles something while the worker is inside its write.
        let before = m.model.working.behavior.raise_on_focus;
        update(&mut m, Msg::RaiseOnFocusToggled(!before));

        update(
            &mut m,
            Msg::Applied {
                shipped,
                result: Ok((ReloadOutcome::Reloaded, Vec::new())),
            },
        );
        assert_eq!(
            m.model.saved.appearance.palette.accent, "#ff00aa",
            "what was written is what is baselined"
        );
        assert!(
            m.is_dirty(),
            "the toggle folded during the write never reached disk, so it is unsaved"
        );
    }

    /// Settings are changed elsewhere while the window is open. Apply writes what the
    /// user has changed in it, the same setting included, and nothing else; and what
    /// they put back while an Apply was under way is put back.
    // Mutation check: send all but the saved copy as `since`, or no earlier Apply.
    #[test]
    fn an_apply_leaves_what_was_changed_outside() {
        use icedtea_registry_schema::Config;
        let (mut m, _dir, workers) = model();
        let set = |change: &dyn Fn(&mut Config)| {
            let before = Config::load(&m.registry).expect("load");
            let mut after = before.clone();
            change(&mut after);
            after.save_changes(&[&before], &m.registry).expect("save");
        };
        set(&|config| {
            config.power.locker_command = Some("their-locker".to_string());
            config.appearance.palette.accent = "#111111".to_string();
            config.appearance.bar_height = 60;
        });
        let registry = m.registry.clone();
        let stored = || Config::load(&registry).expect("load");
        let work = |m: &mut SettingsModel| {
            let Ok(crate::ipc::reload::ReloadRequest::Apply { cfg, since, .. }) =
                workers.reload.try_recv()
            else {
                panic!("no Apply was queued");
            };
            let since: Vec<_> = since.iter().collect();
            let result = crate::model::apply(&cfg, &since, &registry);
            let result = result.map(|left| (ReloadOutcome::Reloaded, left));
            let shipped = cfg;
            update(m, Msg::Applied { shipped, result });
        };
        let bar_height = m.model.working.appearance.bar_height;
        update(&mut m, Msg::BarHeightChanged(50.0));
        run_task(&update(&mut m, Msg::Apply));
        // The worker is still at it.
        update(&mut m, Msg::BarHeightChanged(f64::from(bar_height)));
        run_task(&update(&mut m, Msg::Apply));
        work(&mut m);
        assert_eq!(
            stored().appearance.bar_height,
            50,
            "the user has the last word"
        );
        work(&mut m);
        let stored = stored();
        assert_eq!(stored.appearance.bar_height, bar_height);
        assert_eq!(stored.power.locker_command.as_deref(), Some("their-locker"));
        assert_eq!(stored.appearance.palette.accent, "#111111");
        assert!(m.applying.is_empty() && !m.is_dirty());
    }

    /// The write went through, and only its answer was lost. What the user puts back
    /// then is put back, and what they did not touch is left alone.
    // Mutation check: forget what failed, or be clean once it is put back.
    #[test]
    fn what_is_put_back_after_an_apply_that_seemed_to_fail_is_saved() {
        use icedtea_registry_schema::Config;
        let (mut m, _dir, workers) = model();
        let registry = m.registry.clone();
        let next = |m: &mut SettingsModel| {
            run_task(&update(m, Msg::Apply));
            let Ok(crate::ipc::reload::ReloadRequest::Apply { cfg, since, .. }) =
                workers.reload.try_recv()
            else {
                panic!("no Apply was queued");
            };
            let since: Vec<_> = since.iter().collect();
            let left = crate::model::apply(&cfg, &since, &registry).expect("apply");
            (cfg, left)
        };
        let before = m.model.working.appearance.bar_height;
        update(&mut m, Msg::BarHeightChanged(50.0));
        let (shipped, _) = next(&mut m);
        let result = Err("no answer".to_string());
        update(&mut m, Msg::Applied { shipped, result });
        let locker = icedtea_registry::Value::Str("theirs".to_string());
        let path = icedtea_registry_schema::power::LOCKER_COMMAND;
        registry.set(path, &locker).expect("set");

        update(&mut m, Msg::BarHeightChanged(f64::from(before)));
        assert!(m.is_dirty(), "it is not known what is stored");
        let (shipped, left) = next(&mut m);
        let result = Ok((ReloadOutcome::Reloaded, left));
        update(&mut m, Msg::Applied { shipped, result });
        assert!(!m.is_dirty());
        let stored = Config::load(&registry).expect("load");
        assert_eq!(stored.appearance.bar_height, before);
        assert_eq!(stored.power.locker_command.as_deref(), Some("theirs"));
    }

    /// The status line is what the app has to say, and it outranks the
    /// standing dirty hint until the user's next edit makes it stale.
    ///
    /// Mutation check: give `footer_text` its old "dirty wins outright" body
    /// and the first assertion fails — which is how "Failed to save: …" (an
    /// outcome that deliberately keeps the model dirty), "Applying…" and
    /// every picker message were unreadable, in the window *and* in the probe
    /// report the gates read.
    #[test]
    fn a_status_outranks_the_dirty_hint_until_the_next_edit() {
        let (mut m, _dir, _workers) = model();
        m.model.working.appearance.palette.accent = "#ff00aa".to_string();
        update(&mut m, Msg::Apply);
        assert!(m.is_dirty());
        assert_eq!(footer_text(&m), "Applying\u{2026}");

        update(&mut m, Msg::SnapGapChanged(4.0));
        assert_eq!(
            footer_text(&m),
            UNSAVED,
            "the next edit is what makes a status stale"
        );
    }

    /// A second Browse click while a chooser is already open is dropped, not
    /// queued: served afterwards it is a second dialog nobody asked for.
    ///
    /// Mutation check: drop the `browse_in_flight` guard and the second click
    /// returns a `Cmd::Task` too. Restore.
    #[test]
    fn a_browse_while_the_chooser_is_open_is_not_a_second_dialog() {
        let (mut m, _dir, workers) = model();
        let first = update(&mut m, Msg::WallpaperBrowse);
        assert!(matches!(first, Cmd::Task(_)));
        run_task(&first);
        assert!(m.browse_in_flight);
        assert!(
            is_idle(&update(&mut m, Msg::WallpaperBrowse)),
            "the latch holds while a chooser is up"
        );
        assert!(workers.portal.try_recv().is_ok(), "one request went out");
        assert!(
            workers.portal.try_recv().is_err(),
            "and only one: a second dialog is never queued behind the first"
        );

        update(&mut m, Msg::WallpaperPickerCancelled);
        assert!(!m.browse_in_flight, "an answer releases the latch");
        assert!(matches!(update(&mut m, Msg::WallpaperBrowse), Cmd::Task(_)));
    }

    /// A wallpaper that is chosen after another try was cancelled is what counts.
    // Mutation check: leave what the first one said.
    #[test]
    fn a_chosen_wallpaper_is_not_called_cancelled() {
        let (mut m, workers) = test_model();
        update(&mut m, Msg::WallpaperPickerCancelled);
        assert_eq!(footer_text(&m), "Wallpaper selection cancelled", "control");
        let dir = std::env::temp_dir().join(format!("icedtea-chosen-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory");
        let path = dir.join("a.png");
        std::fs::write(&path, b"x").expect("a file");
        update(&mut m, Msg::WallpaperBrowse);
        run_task(&update(&mut m, Msg::WallpaperChosen(path.clone())));
        workers.settle(&mut m);
        assert_eq!(m.wallpaper_text(), path.display().to_string());
        assert_eq!(footer_text(&m), UNSAVED);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// The window was opened without the settings, as the registry hung.
    // Mutation check: take an answer of any number; do not count an Apply.
    #[test]
    fn settings_that_come_late_are_taken_unless_something_was_asked_for_since() {
        let loaded = |name: &str| {
            let mut config = icedtea_registry_schema::default_config();
            config.workspace_names = vec![name.to_string()];
            (std::sync::Arc::new(config), Vec::new())
        };
        let came = |number, name: &str| Msg::ConfigLoaded {
            number,
            result: Ok(loaded(name)),
        };
        let (workers, reload, _portal, fs) = crate::ipc::handles_for_test();
        let mut m = SettingsModel::with_loaded(direct_registry(), None, workers);
        assert_eq!(footer_text(&m), super::NOT_LOADED);
        assert!(is_idle(&update(&mut m, Msg::Apply)));
        update(&mut m, came(0, "late"));
        assert_eq!(m.model.saved.workspace_names, ["late"]);
        assert!(m.model.is_loaded && m.status.is_empty());

        // This Revert takes so long that the user goes on, and applies.
        run_task(&update(&mut m, Msg::Revert));
        assert_eq!(footer_text(&m), super::READING);
        m.model.working.workspace_names = vec!["edited".to_string()];
        run_task(&update(&mut m, Msg::Apply));
        update(&mut m, came(1, "from before"));
        assert_eq!(m.model.working.workspace_names, ["edited"]);
        assert_eq!(m.status, super::APPLYING);
        assert!(reload.try_recv().is_ok() && fs.try_recv().is_ok());
    }

    fn is_disabled(m: SettingsModel, id: &str) -> bool {
        use icedtea_ui::css::node::PseudoStates;
        let probe = probe_of(m);
        let mut nodes = probe.root().descendants();
        let node = nodes.find(|node| node.id().is_some_and(|found| found.as_str() == id));
        let node = node.unwrap_or_else(|| panic!("#{id} is in the tree"));
        let is_off = |states: PseudoStates| states.contains(PseudoStates::DISABLED);
        is_off(node.states()) || node.ancestors().any(|node| is_off(node.states()))
    }

    /// Before the saved settings are there, and while a Revert reads them again, nothing can be
    /// changed that they would then replace, and the footer says why.
    // Mutation checks: leave the controls on; take what was on its way all the same; do so only
    // at the start, or only for a Revert; let another line take the place of that one.
    #[test]
    fn nothing_can_be_changed_that_the_saved_settings_would_replace() {
        let open = |is_loaded: bool, page| {
            let (workers, reload, portal, fs) = crate::ipc::handles_for_test();
            let mut m = SettingsModel::new(direct_registry(), workers);
            m.page = page;
            if is_loaded {
                m.model.working.workspace_names = vec!["mine".to_string()];
                run_task(&update(&mut m, Msg::Revert));
            } else {
                m.model.is_loaded = false;
            }
            (m, TestWorkers { reload, portal, fs })
        };
        for is_loaded in [false, true] {
            for (page, id) in [
                (PageId::Appearance, "appearance_bar_height"),
                (PageId::Behavior, "behavior_snap_gap"),
                (PageId::Workspaces, "ws_name_0"),
                (PageId::Keybindings, "kb_set_close"),
            ] {
                assert!(is_disabled(open(is_loaded, page).0, id), "{id}");
                let (mut m, workers) = open(is_loaded, page);
                run_task(&update(&mut m, Msg::Revert));
                workers.settle(&mut m);
                assert!(!is_disabled(m, id), "{id}");
            }
            let (mut m, workers) = open(is_loaded, PageId::Appearance);
            let line = footer_text(&m).to_string();
            let before = m.model.working.clone();
            m.browse_in_flight = true;
            for msg in [
                Msg::BarHeightChanged(90.0),
                Msg::CaptureArmed("close".to_string()),
                Msg::WallpaperBrowse,
                Msg::WallpaperChosen("/a.png".into()),
                Msg::SettingsChanged,
            ] {
                assert!(is_idle(&update(&mut m, msg)));
            }
            assert_eq!(m.model.working, before);
            assert!(m.capturing.is_none() && !m.browse_in_flight);
            assert!(!line.is_empty() && footer_text(&m) == line, "{line}");
            assert!(workers.portal.try_recv().is_err());
        }
    }

    /// The order of what the footer says, with all that comes later there as well.
    // Mutation check: change the order of any two.
    #[test]
    fn the_footer_says_what_is_wrong_before_all_else() {
        const FAILED: &str = "Failed to save";
        let base = |is_save_path_down: bool| {
            let (mut m, workers) = test_model();
            if is_save_path_down {
                m.workers = crate::ipc::dead_handles_for_test();
            }
            m.worker_warning = "a worker is missing".to_string();
            m.model.working.appearance.bar_height = 90;
            (m, workers)
        };
        type Set = fn(&mut SettingsModel);
        let failed: Set = |m| m.fail(Failure::Save, FAILED);
        let reverts: Set = |m| m.reverts = Some(m.asked);
        let not_loaded: Set = |m| m.model.is_loaded = false;
        let said: Set = |m| m.say("Applied");
        let clean: Set = |m| m.model.working = m.model.saved.clone();
        let missing = "a worker is missing";
        let cases: [(bool, &[Set], &str); 8] = [
            (true, &[reverts, not_loaded, failed], FAILED),
            (true, &[reverts, not_loaded, said], missing),
            (false, &[reverts, not_loaded, failed], FAILED),
            (false, &[reverts, not_loaded, said], super::READING),
            (false, &[not_loaded, said], super::NOT_LOADED),
            (false, &[said], "Applied"),
            (false, &[], UNSAVED),
            (false, &[clean], missing),
        ];
        for (is_save_path_down, there, says) in cases {
            let (mut m, _workers) = base(is_save_path_down);
            for set in there {
                set(&mut m);
            }
            assert_eq!(footer_text(&m), says);
        }
    }

    /// What fails while a Revert is under way is still there once that is answered, whatever the
    /// answer, until the user does something. A failure to read is over once it worked.
    // Mutation checks: clear it with the answer; put the answer in its place; keep it after an
    // edit, or a failure to read after the settings came.
    #[test]
    fn what_failed_during_a_revert_is_said_after_it() {
        let answer = |m: &SettingsModel, damaged: &[&str]| {
            let config = std::sync::Arc::new(icedtea_registry_schema::default_config());
            let damaged = damaged.iter().map(ToString::to_string).collect();
            Msg::ConfigLoaded {
                number: m.asked,
                result: Ok((config, damaged)),
            }
        };
        let lost = |m: &SettingsModel| Msg::ConfigLoaded {
            number: m.asked,
            result: Err("away".to_string()),
        };
        let failed = || {
            let (mut m, workers) = test_model();
            update(&mut m, Msg::BarHeightChanged(40.0));
            update(&mut m, Msg::Apply);
            update(&mut m, Msg::Revert);
            let cfg = std::sync::Arc::new(m.applying[0].clone());
            let may_be_stored = false;
            update(&mut m, Msg::ApplyDropped { cfg, may_be_stored });
            assert!(footer_text(&m).contains("not saved"), "{}", footer_text(&m));
            assert!(!m.can_edit(), "it still reads");
            (m, workers)
        };
        type Answer<'a> = &'a dyn Fn(&SettingsModel) -> Msg;
        let (fine, damaged): (Answer, Answer) = (&|m| answer(m, &[]), &|m| answer(m, &["it"]));
        for (come, says) in [(fine, ""), (damaged, "Damaged"), (&lost, "Could not read")] {
            let (mut m, _workers) = failed();
            let msg = come(&m);
            update(&mut m, msg);
            update(&mut m, Msg::WallpaperPickerCancelled);
            let line = footer_text(&m);
            assert!(
                line.contains("Restart Settings") && line.contains(says),
                "{line}"
            );
            // They are gone, if the answer has come.
            assert_eq!(line.contains("not saved"), m.is_dirty(), "{line}");
            update(&mut m, Msg::BarHeightChanged(50.0));
            let line = footer_text(&m);
            assert!(line.starts_with(UNSAVED), "{line}");
            assert_eq!(line.contains("Damaged"), says == "Damaged", "{line}");
        }

        let (workers, _reload, _portal, _fs) = crate::ipc::handles_for_test();
        let mut m = SettingsModel::with_loaded(direct_registry(), None, workers);
        update(&mut m, Msg::Revert);
        let msg = lost(&m);
        update(&mut m, msg);
        assert!(footer_text(&m).contains("Could not read"));
        update(&mut m, Msg::Revert);
        assert_eq!(footer_text(&m), super::READING);
        let msg = lost(&m);
        update(&mut m, msg);
        let (number, result) = match answer(&m, &[]) {
            Msg::ConfigLoaded { result, .. } => (0, result),
            _ => unreachable!(),
        };
        update(&mut m, Msg::ConfigLoaded { number, result });
        assert_eq!(footer_text(&m), "");
    }

    /// What could not be sent may be stored or not. Once it is read again that is known, and the
    /// line does not go on to doubt it; nor that nothing else can be saved.
    // Mutation checks: leave the text as it was; leave out why, or that it cannot be saved.
    #[test]
    fn what_was_saved_after_all_is_not_said_to_be_in_doubt() {
        for is_stored in [true, false] {
            let (mut m, _workers) = test_model();
            let before = m.model.saved.clone();
            update(&mut m, Msg::BarHeightChanged(40.0));
            update(&mut m, Msg::Apply);
            let cfg = m.applying[0].clone();
            let stored = if is_stored { cfg.clone() } else { before };
            let dropped = Msg::ApplyDropped {
                cfg: std::sync::Arc::new(cfg),
                may_be_stored: true,
            };
            update(&mut m, dropped);
            let line = footer_text(&m);
            assert!(line.contains("Your changes may not be saved"), "{line}");
            let read = Msg::ConfigLoaded {
                number: m.follows.expect("it is read again"),
                result: Ok((std::sync::Arc::new(stored), Vec::new())),
            };
            update(&mut m, read);
            let line = footer_text(&m);
            assert!(
                line.contains("Restart Settings to be able to save"),
                "{line}"
            );
            assert!(!line.contains("may not"), "{line}");
            assert_eq!(line.contains("were not saved"), !is_stored, "{line}");
        }
    }

    /// What something else saves is shown, and is not undone by the next Apply. What the user has
    /// changed here stays, and is what that Apply writes.
    // Mutation checks: do not read it; put it over what the user changed; leave `saved` as it
    // was; read during a Revert or an Apply; read twice at once; take an answer that is older
    // than a Revert; say that it failed; put it into a field where the user types.
    #[test]
    fn settings_that_are_changed_elsewhere_are_shown() {
        let elsewhere =
            |m: &SettingsModel, change: &dyn Fn(&mut icedtea_registry_schema::Config)| {
                let mut now = icedtea_registry_schema::Config::load(&m.registry).expect("load");
                change(&mut now);
                now.save(&m.registry).expect("save");
            };
        let (mut m, workers) = test_model();
        update(&mut m, Msg::BarHeightChanged(50.0));
        update(&mut m, Msg::WallpaperEdited("/not/yet".to_string()));
        elsewhere(&m, &|now| {
            now.appearance.bar_height = 60;
            now.appearance.snap_gap = 3;
            now.appearance.wallpaper = Some("/b.png".to_string());
            now.behavior.terminal = "foot".to_string();
        });
        let read = update(&mut m, Msg::SettingsChanged);
        // The answer to the first may be from before the second.
        assert!(
            is_idle(&update(&mut m, Msg::SettingsChanged)),
            "one at a time"
        );
        run_task(&read);
        workers.settle(&mut m);
        let working = &m.model.working;
        assert_eq!(working.appearance.bar_height, 50, "the user's own");
        assert_eq!(working.appearance.snap_gap, 3);
        assert_eq!(working.behavior.terminal, "foot");
        assert_eq!(m.wallpaper_text(), "/not/yet");
        assert_eq!(m.model.saved.appearance.bar_height, 60);
        assert!(m.is_dirty() && !m.is_stale);
        assert_eq!(footer_text(&m), UNSAVED);

        // Not while an Apply is under way, but after it.
        run_task(&update(&mut m, Msg::Apply));
        assert!(is_idle(&update(&mut m, Msg::SettingsChanged)));
        let request = workers.reload.try_recv().expect("an Apply");
        let crate::ipc::reload::ReloadRequest::Apply {
            cfg,
            since,
            registry,
            ..
        } = request
        else {
            panic!("another request");
        };
        let since: Vec<_> = since.iter().collect();
        let left = crate::model::apply(&cfg, &since, &registry).expect("it is written");
        let applied = Msg::Applied {
            shipped: cfg,
            result: Ok((ReloadOutcome::Reloaded, left)),
        };
        run_task(&update(&mut m, applied));
        workers.settle(&mut m);
        let stored = icedtea_registry_schema::Config::load(&m.registry).expect("load");
        assert_eq!(stored.appearance.bar_height, 50);
        assert_eq!(stored.behavior.terminal, "foot");
        assert!(!m.is_stale && !m.is_dirty());

        // Nor during a Revert, which an earlier answer does not end.
        elsewhere(&m, &|now| now.appearance.bar_height = 70);
        let read = update(&mut m, Msg::SettingsChanged);
        let number = m.asked;
        let revert = update(&mut m, Msg::Revert);
        assert!(is_idle(&update(&mut m, Msg::SettingsChanged)));
        let old = std::sync::Arc::new(icedtea_registry_schema::default_config());
        let result = Ok((old, Vec::new()));
        update(&mut m, Msg::ConfigLoaded { number, result });
        assert!(m.is_reverting());
        drop(read);
        run_task(&revert);
        workers.settle(&mut m);
        assert_eq!(m.model.working.appearance.bar_height, 70);

        // One that fails is not the user's business.
        let read = update(&mut m, Msg::SettingsChanged);
        drop(read);
        let number = m.asked;
        let result = Err("away".to_string());
        update(&mut m, Msg::ConfigLoaded { number, result });
        assert_eq!(footer_text(&m), "");
        assert_eq!(m.model.working.appearance.bar_height, 70);
    }

    /// The field is for what the user types, however else that can be written, until something
    /// else is saved. Then it shows that, unless the user still types.
    // Mutation checks: keep what was typed; show the path at once; forget it before it is known.
    #[test]
    fn a_wallpaper_that_is_changed_elsewhere_takes_the_place_of_a_typed_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let image = a_real_image(dir.path(), "wall.png");
        let link = dir.path().join("link.png");
        std::os::unix::fs::symlink(&image, &link).expect("a link");
        for typed in [link.display().to_string(), format!(" {} ", image.display())] {
            let (mut m, workers) = test_model();
            let stores = |wallpaper: &str| {
                let mut now = icedtea_registry_schema::Config::load(&m.registry).expect("load");
                now.appearance.wallpaper = Some(wallpaper.to_string());
                now.save(&m.registry).expect("save");
            };
            stores(&image.display().to_string());
            let checks = update(&mut m, Msg::WallpaperEdited(typed.clone()));
            assert_eq!(m.wallpaper_text(), typed);
            run_task(&checks);
            workers.settle(&mut m);
            let taken = m.model.working.appearance.wallpaper.clone();
            assert_eq!(taken, Some(image.display().to_string()), "control");
            run_task(&update(&mut m, Msg::SettingsChanged));
            workers.settle(&mut m);
            assert!(!m.is_dirty());
            assert_eq!(m.wallpaper_text(), typed, "it is the same one");

            let mut now = icedtea_registry_schema::Config::load(&m.registry).expect("load");
            now.appearance.wallpaper = Some("/other.png".to_string());
            now.save(&m.registry).expect("save");
            run_task(&update(&mut m, Msg::SettingsChanged));
            workers.settle(&mut m);
            assert_eq!(m.wallpaper_text(), "/other.png");

            // Nor is there anything of what was typed after a Revert.
            run_task(&update(
                &mut m,
                Msg::WallpaperEdited("/not/yet".to_string()),
            ));
            workers.settle(&mut m);
            assert_eq!(m.wallpaper_text(), "/not/yet");
            run_task(&update(&mut m, Msg::Revert));
            workers.settle(&mut m);
            assert_eq!(m.wallpaper_text(), "/other.png");
        }
    }

    /// The window beside a registry that something else writes to as well, a worker that writes,
    /// and reads that may be answered in any order.
    struct World {
        m: SettingsModel,
        workers: TestWorkers,
        store: std::sync::Arc<std::sync::Mutex<icedtea_registry::Store>>,
        /// Read, and not answered yet.
        read: Vec<Msg>,
        /// What the user has set the gap to, unless they took it back.
        gap: Option<i32>,
        /// Whether the window is yet to hear of a change.
        is_news: bool,
        seq: u64,
        next: i32,
    }

    #[derive(Clone, Copy, Debug)]
    enum Event {
        Edits,
        PutsBack,
        Applies,
        Reverts,
        /// Something else saves another setting.
        ChangedElsewhere,
        /// A setting is damaged, or is not any more.
        Damaged,
        Written,
        WriteFails,
        /// The registry has written it, but its answer is lost.
        AnswerIsLost,
        Reads,
        ReadFails,
        /// An answer to a read comes: the last of them.
        LastAnswer,
        Hears,
    }

    impl World {
        fn new() -> Self {
            let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema());
            let store = std::sync::Arc::new(std::sync::Mutex::new(store.expect("a store")));
            let (mut m, workers) = test_model();
            m.registry = icedtea_registry::Registry::direct(std::sync::Arc::clone(&store));
            let config = icedtea_registry_schema::Config::load(&m.registry).expect("load");
            m.model.working = config.clone();
            m.model.saved = config;
            let seq = m.registry.seq().expect("seq");
            World {
                m,
                workers,
                store,
                read: Vec::new(),
                gap: None,
                is_news: false,
                seq,
                next: 20,
            }
        }

        fn send(&mut self, msg: Msg) {
            let cmd = update(&mut self.m, msg);
            if !is_idle(&cmd) {
                run_task(&cmd);
            }
        }

        /// As a click: not on a button that is off.
        fn can_apply(&self) -> bool {
            self.m.is_dirty() && self.m.can_edit()
        }

        fn write(&mut self, how: Event) {
            use crate::ipc::reload::ReloadRequest;
            let Ok(ReloadRequest::Apply {
                cfg,
                since,
                registry,
                ..
            }) = self.workers.reload.try_recv()
            else {
                return;
            };
            let since: Vec<_> = since.iter().collect();
            let result = match how {
                Event::WriteFails => Err("full".to_string()),
                Event::AnswerIsLost => {
                    crate::model::apply(&cfg, &since, &registry).and(Err("no answer".to_string()))
                }
                _ => crate::model::apply(&cfg, &since, &registry)
                    .map(|left| (ReloadOutcome::Reloaded, left)),
            };
            self.send(Msg::Applied {
                shipped: cfg,
                result,
            });
        }

        fn read(&mut self, works: bool) {
            use crate::ipc::fs::FsRequest;
            let Ok(FsRequest::LoadConfig {
                registry,
                number,
                insists,
            }) = self.workers.fs.try_recv()
            else {
                return;
            };
            let result = match works || insists {
                true => crate::model::load(&registry),
                false => Err("away".to_string()),
            };
            self.read.push(Msg::ConfigLoaded { number, result });
        }

        fn does(&mut self, event: Event) {
            let terminal = icedtea_registry_schema::behavior::TERMINAL;
            match event {
                Event::Edits if self.m.can_edit() => {
                    self.next += 1;
                    self.gap = Some(self.next);
                    self.send(Msg::SnapGapChanged(self.next.into()));
                }
                Event::PutsBack if self.m.can_edit() => {
                    let gap = self.m.model.saved.appearance.snap_gap;
                    self.gap = Some(gap);
                    self.send(Msg::SnapGapChanged(gap.into()));
                }
                Event::Edits | Event::PutsBack => {}
                Event::Applies => {
                    if self.can_apply() {
                        self.send(Msg::Apply);
                    }
                }
                Event::Reverts => {
                    if self.m.is_dirty() {
                        self.send(Msg::Revert);
                    }
                }
                Event::ChangedElsewhere => {
                    self.next += 1;
                    let height = super::BAR_HEIGHTS.start() + self.next;
                    let height = icedtea_registry::Value::Uint(height.unsigned_abs().into());
                    let path = icedtea_registry_schema::appearance::BAR_HEIGHT;
                    self.m.registry.set(path, &height).expect("set");
                }
                Event::Damaged => {
                    if self.m.registry.get_stored(terminal).is_err() {
                        self.m.registry.unset(terminal).expect("unset");
                    } else {
                        let store = self.store.lock().expect("the store");
                        store.set_raw(terminal, &[250, 1]).expect("damage it");
                        drop(store);
                        self.is_news = true;
                    }
                }
                Event::Written | Event::WriteFails | Event::AnswerIsLost => self.write(event),
                Event::Reads => self.read(true),
                Event::ReadFails => self.read(false),
                Event::LastAnswer => {
                    if let Some(answer) = self.read.pop() {
                        self.answer(answer);
                    }
                }
                Event::Hears => {
                    if std::mem::take(&mut self.is_news) {
                        self.send(Msg::SettingsChanged);
                    }
                }
            }
            let seq = self.m.registry.seq().expect("seq");
            self.is_news |= std::mem::replace(&mut self.seq, seq) != seq;
        }

        fn answer(&mut self, answer: Msg) {
            let was_reverting = self.m.is_reverting();
            let worked = matches!(answer, Msg::ConfigLoaded { result: Ok(_), .. });
            self.send(answer);
            if was_reverting && !self.m.is_reverting() && worked {
                self.gap = None;
            }
        }

        /// All that is under way comes to its end.
        fn settles(&mut self) {
            for _ in 0..20 {
                self.does(Event::Written);
                self.does(Event::Reads);
                self.does(Event::LastAnswer);
                self.does(Event::Hears);
            }
            let is_over = self.read.is_empty() && self.workers.fs.is_empty() && !self.is_news;
            assert!(is_over && self.m.applying.is_empty(), "it goes on and on");
            assert!(self.m.can_edit() && !self.m.is_stale && self.m.follows.is_none());
        }

        /// The window is as what is stored, the user's own edits, and what is damaged.
        fn is_right(&self) {
            let m = &self.m;
            let (stored, damaged) = crate::model::load(&m.registry).expect("load");
            assert_eq!(m.model.saved, *stored);
            let mut working = (*stored).clone();
            if let Some(gap) = self.gap {
                working.appearance.snap_gap = gap;
            }
            assert_eq!(m.model.working, working);
            assert_eq!(m.model.damaged, damaged);
            let line = footer_text(m);
            assert_eq!(line.matches("Damaged").count(), damaged.len(), "{line}");
            let is_unsaved = working != *stored;
            assert_eq!(m.is_dirty(), is_unsaved, "{line}");
            let says_so = line.contains(UNSAVED) || line.contains("Failed to save");
            let read_failed = line.contains("Could not read");
            assert!(says_so == is_unsaved || read_failed && is_unsaved, "{line}");
            assert!(!line.contains("Applying"), "{line}");
        }
    }

    /// Whatever comes in whatever order, in the end the window shows what is stored and what the
    /// user has changed, and says what is so.
    // Mutation checks: count a change as read once that is asked for; drop an answer that an
    // Apply overtook; read at the same time; keep what failed after another read; keep what is
    // damaged, or that something failed; do not insist.
    #[test]
    fn the_window_is_right_after_any_order_of_events() {
        use Event::*;
        let all = [
            Edits,
            PutsBack,
            Applies,
            Reverts,
            ChangedElsewhere,
            Damaged,
            Written,
            WriteFails,
            AnswerIsLost,
            Reads,
            ReadFails,
            LastAnswer,
            Hears,
        ];
        // With what it takes to be under way, as there are too many longer ones.
        let starts: [&[Event]; 6] = [
            &[],
            &[Edits, Applies],
            &[Edits, ChangedElsewhere, Hears],
            &[Edits, Applies, AnswerIsLost],
            &[ChangedElsewhere, Hears, Reads, Edits],
            &[Damaged, Hears, Reads, LastAnswer, Edits],
        ];
        let run_after = |start: &[Event]| {
            for n in 0..all.len().pow(3) {
                let then = [n / 169, n / 13 % 13, n % 13].map(|i| all[i]);
                let events: Vec<Event> = start.iter().copied().chain(then).collect();
                let run = std::panic::catch_unwind(|| {
                    let mut world = World::new();
                    for event in &events {
                        world.does(*event);
                    }
                    world.settles();
                    world.is_right();
                });
                assert!(run.is_ok(), "{events:?}");
            }
        };
        std::thread::scope(|scope| {
            for start in starts {
                scope.spawn(move || run_after(start));
            }
        });
    }

    /// Whether nothing is asked for: what is said for a while only is not.
    fn is_idle(cmd: &Cmd<Msg>) -> bool {
        match cmd {
            Cmd::None | Cmd::After(..) => true,
            Cmd::Batch(cmds) => cmds.iter().all(is_idle),
            _ => false,
        }
    }

    /// A Revert disarms the row that waits for a key: the next one the user presses may be for
    /// anything. So do an Apply, also one of the displays alone, a request to close the window,
    /// and another page.
    // Mutation check: leave it armed, by each of what ends it.
    #[test]
    fn a_revert_ends_the_wait_for_a_key() {
        for end in [
            Msg::Apply,
            Msg::ApplyAll,
            Msg::RevertAll,
            Msg::CloseAsked,
            Msg::PageSelected(0),
        ] {
            for is_display in [false, true] {
                let (mut m, _workers) = test_model();
                if is_display {
                    edit_display(&mut m);
                } else {
                    update(&mut m, Msg::BarHeightChanged(50.0));
                }
                update(&mut m, Msg::CaptureArmed("close".to_string()));
                assert!(m.capturing.is_some());
                let what = format!("{end:?}");
                update(&mut m, end.clone());
                assert_eq!(m.capturing, None, "{what}, a display: {is_display}");
            }
        }
        // Its row goes, with the workspace.
        let (mut m, _workers) = test_model();
        let count = m.model.working.workspace_names.len();
        update(&mut m, Msg::CaptureArmed(format!("workspace:{count}")));
        assert!(m.capturing.is_some());
        update(&mut m, Msg::WorkspaceRemoved(0));
        assert_eq!(m.capturing, None);

        let (mut m, workers) = test_model();
        update(&mut m, Msg::CaptureArmed("close".to_string()));
        run_task(&update(&mut m, Msg::Revert));
        assert_eq!(m.capturing, None);
        workers.settle(&mut m);
        let before = m.model.working.clone();
        let mods = crate::model::CaptureMods::default();
        update(
            &mut m,
            Msg::KeyCaptured {
                keysym: 0xff09,
                mods,
            },
        );
        assert!(m.can_edit() && m.model.working == before);
    }

    /// The chooser was open before the Revert, and what is chosen in it after that is a change
    /// to what the Revert brings, or to what it leaves, or to what is applied in its place.
    // Mutation checks: drop it; take it at once; take it only with an answer; keep it over the
    // next Revert.
    #[test]
    fn a_wallpaper_chosen_during_a_revert_is_kept() {
        let chosen = || Msg::WallpaperChosen("/a.png".into());
        let lost = Msg::ConfigLoaded {
            number: 1,
            result: Err("away".to_string()),
        };
        for next in [None, Some(lost), Some(Msg::Apply)] {
            let (mut m, workers) = test_model();
            run_task(&update(&mut m, Msg::Revert));
            update(&mut m, chosen());
            update(&mut m, Msg::SettingsChanged);
            assert_eq!(m.wallpaper_text(), "", "it still reads");
            match next {
                Some(msg) => {
                    update(&mut m, msg);
                }
                None => workers.settle(&mut m),
            }
            assert_eq!(m.wallpaper_text(), "/a.png");
            assert!(m.chosen.is_none());
        }
        let (mut m, workers) = test_model();
        update(&mut m, Msg::Revert);
        update(&mut m, chosen());
        run_task(&update(&mut m, Msg::Revert));
        workers.settle(&mut m);
        assert_eq!(m.wallpaper_text(), "");
    }

    /// A Revert that fails puts nothing in place of what there is, which can be changed again.
    // Mutation check: leave the controls off.
    #[test]
    fn a_revert_that_fails_gives_the_controls_back() {
        let (mut m, _workers) = test_model();
        update(&mut m, Msg::Revert);
        assert!(!m.can_edit());
        let result = Err("away".to_string());
        update(&mut m, Msg::ConfigLoaded { number: 1, result });
        update(&mut m, Msg::BarHeightChanged(90.0));
        assert_eq!(m.model.working.appearance.bar_height, 90);
    }

    /// A Revert reads only once all that is applied is written, however that ends. The last thing
    /// asked for counts: an Apply that comes after it is not reverted.
    // Mutation checks: read at once; read after the first of two; do not read after one that
    // was dropped; read although there was another Apply.
    #[test]
    fn a_revert_waits_for_what_is_being_applied() {
        let applied = |m: &SettingsModel| Msg::Applied {
            shipped: std::sync::Arc::new(m.applying[0].clone()),
            result: Ok((ReloadOutcome::Reloaded, Vec::new())),
        };
        let dropped = |m: &SettingsModel| Msg::ApplyDropped {
            cfg: std::sync::Arc::new(m.applying[0].clone()),
            may_be_stored: true,
        };
        for last in [&applied as &dyn Fn(&SettingsModel) -> Msg, &dropped] {
            let (mut m, _workers) = test_model();
            for height in [40.0, 50.0] {
                update(&mut m, Msg::BarHeightChanged(height));
                update(&mut m, Msg::Apply);
            }
            assert!(is_idle(&update(&mut m, Msg::Revert)));
            assert_eq!(footer_text(&m), super::READING);
            let answer = applied(&m);
            assert!(is_idle(&update(&mut m, answer)));
            assert_eq!(footer_text(&m), super::READING);
            let answer = last(&m);
            run_task(&update(&mut m, answer));
        }
        let (mut m, _workers) = test_model();
        update(&mut m, Msg::BarHeightChanged(40.0));
        update(&mut m, Msg::Apply);
        update(&mut m, Msg::Revert);
        update(&mut m, Msg::Apply);
        for _ in 0..2 {
            let answer = applied(&m);
            assert!(is_idle(&update(&mut m, answer)));
        }
        assert!(m.can_edit() && m.model.working.appearance.bar_height == 40);
    }

    /// A worker that could not start is said so, rather than leaving live
    /// controls whose clicks nothing will ever answer.
    ///
    /// Mutation check: seed `status` with `String::new()` unconditionally
    /// again and this fails.
    #[test]
    fn a_worker_that_never_started_is_reported_in_the_footer() {
        let mut m = SettingsModel::new(direct_registry(), crate::ipc::dead_handles_for_test());
        assert!(
            footer_text(&m).contains("could not start"),
            "got {:?}",
            footer_text(&m)
        );
        assert!(
            !m.portal_available,
            "and Browse is insensitive rather than inert"
        );

        // The warning must survive the fold that makes Apply *matter*.
        // Seeding `status` with it (what this replaced) meant the first edit
        // — which is exactly what makes the model dirty — cleared it.
        //
        // Mutation check: seed `m.status` from `worker_warning` in
        // `SettingsModel::new` again and leave `footer_text` reading only
        // `status`; this assertion fails with UNSAVED.
        update(&mut m, Msg::SnapGapChanged(4.0));
        assert!(m.is_dirty());
        assert!(
            footer_text(&m).contains("could not start"),
            "the warning outlives the edit that makes it matter, got {:?}",
            footer_text(&m)
        );
    }

    /// What there is to apply is about to be replaced.
    // Mutation check: leave Apply on for as long as there are changes.
    #[test]
    fn apply_is_off_while_a_revert_is_under_way() {
        use icedtea_ui::css::node::PseudoStates;

        for is_reverting in [false, true] {
            let (mut m, _workers) = test_model();
            update(&mut m, Msg::BarHeightChanged(50.0));
            if is_reverting {
                update(&mut m, Msg::Revert);
            }
            let probe = probe_of(m);
            let is_off = |id: &str| {
                let mut nodes = probe.root().descendants();
                let node = nodes.find(|node| node.id().is_some_and(|it| it.as_str() == id));
                let node = node.expect("the button");
                node.states().contains(PseudoStates::DISABLED)
            };
            assert_eq!(is_off("apply"), is_reverting);
            assert!(!is_off("revert"));
        }
    }

    /// Apply and Revert are insensitive when the worker that would serve them
    /// never started, however dirty the model is: a click on either accepts a
    /// request nothing will ever answer and parks the footer on "Applying…"
    /// for the session.
    ///
    /// Mutation check: put `.sensitive(dirty)` back on either button and its
    /// assertion here fails.
    #[test]
    fn a_dead_worker_leaves_its_button_insensitive_however_dirty_the_model_is() {
        use icedtea_ui::css::node::PseudoStates;

        let mut m = SettingsModel::new(direct_registry(), crate::ipc::dead_handles_for_test());
        m.model.working.appearance.palette.accent = "#ff00aa".to_string();
        assert!(m.is_dirty(), "the precondition the buttons key off");

        let probe = probe_of(m);
        let disabled = |id: &str| {
            probe
                .root()
                .descendants()
                .find(|node| node.id().is_some_and(|found| found.as_str() == id))
                .unwrap_or_else(|| panic!("#{id} is in the tree"))
                .states()
                .contains(PseudoStates::DISABLED)
        };
        assert!(disabled("apply"), "Apply needs the reload worker");
        assert!(disabled("revert"), "Revert needs the filesystem worker");
        assert!(
            disabled("appearance_wallpaper_browse"),
            "Browse needs the portal worker"
        );
    }

    /// The status line says to press it then.
    #[test]
    fn revert_can_be_pressed_while_the_saved_settings_are_not_read() {
        for is_loaded in [true, false] {
            let (mut m, _dir, _workers) = model();
            m.model.is_loaded = is_loaded;
            assert!(!m.is_dirty(), "control");
            let probe = probe_of(m);
            let mut nodes = probe.root().descendants();
            let revert = nodes.find(|node| node.id().is_some_and(|id| id.as_str() == "revert"));
            // With all as it is saved there is nothing to revert.
            assert_eq!(revert.is_none(), is_loaded);
            if let Some(revert) = revert {
                let off = icedtea_ui::css::node::PseudoStates::DISABLED;
                assert!(!revert.states().contains(off));
            }
        }
    }

    /// The list of the pages is told which one the stack is showing.
    ///
    /// Mutation check: drop `nav`'s `.selected(current.index())`.
    #[test]
    fn the_list_marks_the_page_the_stack_is_showing() {
        let (mut m, _dir, _workers) = model();
        m.page = PageId::Behavior;
        let index = m.page.index();
        let probe = probe_of(m);

        let nav = probe
            .root()
            .descendants()
            .find(|node| node.id().is_some_and(|id| id.as_str() == "nav"))
            .expect("the list is in the tree");
        let checked: Vec<usize> = nav
            .children()
            .into_iter()
            .enumerate()
            .filter(|(_, button)| {
                button
                    .states()
                    .contains(icedtea_ui::css::node::PseudoStates::SELECTED)
            })
            .map(|(i, _)| i)
            .collect();
        assert_eq!(checked, vec![index], "exactly the shown page is marked");
    }

    /// `update` never blocks and never calls D-Bus: Apply hands the work to
    /// the worker through `Cmd::Task` (spec D8).
    ///
    /// Mutation check: make the `Apply` arm return `Cmd::None`; this fails.
    #[test]
    fn apply_queues_a_task_and_says_so() {
        let (mut m, _dir, _workers) = model();
        m.model.working.appearance.palette.accent = "#ff00aa".to_string();
        let cmd = update(&mut m, Msg::Apply);
        assert!(
            matches!(cmd, icedtea_ui::view::Cmd::Task(_)),
            "Apply must go out through Cmd::Task, never inside update"
        );
        assert_eq!(m.status, "Applying\u{2026}");
    }

    /// Run what there is to run of `cmd`, if anything.
    pub(crate) fn run_tasks(cmd: &Cmd<Msg>) {
        match cmd {
            Cmd::Task(task) => task(),
            Cmd::Batch(cmds) => cmds.iter().for_each(run_tasks),
            _ => {}
        }
    }

    /// Every way to change something: what is typed, dragged, or chosen in a list or by the keys.
    fn changes(m: &SettingsModel, image: &std::path::Path) -> Vec<Vec<Msg>> {
        use crate::model::CaptureMods;
        use pages::displays::canvas::{CANVAS_H, CANVAS_W};
        use pages::themes::Edit;
        use xkbcommon::xkb::keysyms;
        let accent = f64::from(0x0012_3456);
        let none = CaptureMods::default();
        let armed = || Msg::CaptureArmed("close".to_string());
        let another = || Some("another".to_string());
        let (left, right, y) = (CANVAS_W / 4.0, CANVAS_W - 8.0, CANVAS_H / 2.0);
        let behavior = &m.model.working.behavior;
        vec![
            vec![Msg::ColorSchemeSelected(0)],
            vec![Msg::BarPositionSelected(0)],
            vec![Msg::BarHeightChanged(50.0)],
            vec![Msg::BackgroundPicked(accent)],
            vec![Msg::BackgroundPicked(accent), Msg::ForegroundPicked(accent)],
            vec![Msg::AccentPicked(accent)],
            vec![Msg::SnapGapChanged(77.0)],
            vec![Msg::RaiseOnFocusToggled(!behavior.raise_on_focus)],
            vec![Msg::HideBarOnFullscreenToggled(
                !behavior.hide_bar_on_fullscreen,
            )],
            vec![Msg::SnapEnabledToggled(!behavior.snap_enabled)],
            vec![Msg::TerminalEdited("another".to_string())],
            vec![Msg::Themed(Edit::Gtk(another()))],
            vec![Msg::Themed(Edit::Icons(another()))],
            vec![Msg::Themed(Edit::Cursor(another()))],
            vec![Msg::Themed(Edit::CursorSize(Some(32)))],
            vec![Msg::Themed(Edit::Font(another()))],
            vec![Msg::Themed(Edit::FontSize(20.0))],
            vec![Msg::WallpaperEdited(image.display().to_string())],
            vec![Msg::WallpaperChosen(image.to_path_buf())],
            vec![Msg::WallpaperSetSelected(1)],
            vec![Msg::WorkspaceRenamed(0, "another".to_string())],
            vec![Msg::WorkspaceAdded],
            vec![Msg::WorkspaceRemoved(0)],
            vec![
                armed(),
                Msg::KeyCaptured {
                    keysym: keysyms::KEY_F9,
                    mods: none,
                },
            ],
            vec![
                armed(),
                Msg::KeyCaptured {
                    keysym: keysyms::KEY_Control_R,
                    mods: none,
                },
                Msg::KeyReleased {
                    keysym: keysyms::KEY_Control_R,
                },
            ],
            vec![Msg::HeadDragBegan(left, y), Msg::HeadDragged(right, y)],
            vec![Msg::HeadDragBegan(left, y), Msg::HeadDragEnded(right, y)],
            vec![Msg::HeadPlaced(2)],
            vec![Msg::HeadEnabledToggled(false)],
            vec![Msg::ResolutionSelected(1)],
            vec![Msg::RefreshSelected(1)],
            vec![Msg::HeadScaleChanged(2.0)],
            vec![Msg::TransformSelected(1)],
        ]
    }

    /// The two displays that there are for [`changes`].
    fn two_heads() -> Vec<Head> {
        use pages::displays::fixtures::{head_with_modes, mode};
        [("A", 0), ("B", 1920)]
            .map(|(name, x)| {
                let modes = vec![
                    mode(1920, 1080, 60_000, true),
                    mode(1920, 1080, 50_000, false),
                    mode(800, 600, 60_000, false),
                ];
                head_with_modes(name, modes, x, 0, true)
            })
            .to_vec()
    }

    /// That something went well never covers that there are changes to apply, whichever is first,
    /// whatever was changed and however. It is not back either once they are taken back. What is
    /// wrong is said all the same.
    // Mutation checks: do not have `settle` forget it; forget only the one of the settings, or of
    // the displays; go by the settings only, or by the displays only; forget what is wrong.
    #[test]
    fn what_is_to_be_applied_is_said_after_any_success() {
        let dir = tempfile::tempdir().expect("tempdir");
        let image = a_real_image(dir.path(), "a.png");
        let set_up = || {
            let (mut m, workers) = test_model();
            let heads = OutputsMsg::HeadsChanged(two_heads());
            update(&mut m, Msg::Outputs(Arc::new(heads)));
            (m, workers)
        };
        let applied = |m: &SettingsModel, outcome| Msg::Applied {
            shipped: Arc::new(m.model.saved.clone()),
            result: Ok((outcome, Vec::new())),
        };
        type Well<'a> = &'a dyn Fn(&SettingsModel) -> Msg;
        let successes: [Well; 4] = [
            &|m| applied(m, ReloadOutcome::Reloaded),
            &|m| applied(m, ReloadOutcome::CompositorAbsent),
            &|_| Msg::WallpaperPickerCancelled,
            &|_| Msg::Outputs(Arc::new(OutputsMsg::ApplySucceeded)),
        ];
        let is_changed = |m: &SettingsModel| m.is_dirty() || pages::displays::can_revert(m);
        let count = changes(&set_up().0, &image).len();
        for at in 0..count {
            let change = |m: &mut SettingsModel, workers: &TestWorkers| {
                let all = changes(m, &image).swap_remove(at);
                let what = format!("{all:?}");
                for msg in all {
                    run_tasks(&update(m, msg));
                }
                workers.settle(m);
                assert!(is_changed(m), "{what} changes nothing");
                what
            };
            for (number, success) in successes.iter().enumerate() {
                let (mut m, workers) = set_up();
                let msg = success(&m);
                let what = format!("success {number}");
                update(&mut m, msg);
                assert!(!["", UNSAVED].contains(&&*bar_text(&m)), "{what}");
                let changed = change(&mut m, &workers);
                assert_eq!(bar_text(&m), UNSAVED, "{what}, {changed}");
                let msg = success(&m);
                update(&mut m, msg);
                assert_eq!(bar_text(&m), UNSAVED, "{changed}, {what}");

                // As the displays are told anew by another program.
                let mut heads = two_heads();
                heads[1].y = 300;
                let heads = OutputsMsg::HeadsChanged(heads);
                update(&mut m, Msg::Outputs(Arc::new(heads)));
                assert_eq!(bar_text(&m), UNSAVED, "{changed}, {what}");

                run_tasks(&update(&mut m, Msg::RevertAll));
                workers.settle(&mut m);
                assert!(!is_changed(&m), "{changed}");
                assert_eq!(bar_text(&m), "", "{what}, {changed}");
            }

            // What is wrong with the one stays with a change of the other.
            let (mut m, workers) = set_up();
            m.fail(Failure::Worker, "");
            m.displays_status = pages::displays::STATUS_REJECTED.to_string();
            let failure = super::worker_text(&m);
            let changed = change(&mut m, &workers);
            let wrong = match m.is_dirty() {
                true => pages::displays::STATUS_REJECTED,
                false => failure.as_str(),
            };
            assert!(bar_text(&m).contains(wrong), "{changed}: {}", bar_text(&m));
            // So does that an Apply is under way.
            let (mut m, workers) = set_up();
            m.status = APPLYING.to_string();
            m.displays_status = APPLYING.to_string();
            m.displays_in_flight = true;
            let changed = change(&mut m, &workers);
            assert!(bar_text(&m).contains(APPLYING), "{changed}");
        }
    }

    /// A worker that is missed only for the file chooser is said after what is to be applied, also
    /// if that is a display.
    // Mutation check: leave out the displays in `footer_texts`.
    #[test]
    fn a_display_to_apply_is_said_before_a_missing_chooser() {
        let (mut m, _workers) = test_model();
        m.worker_warning = "a worker is missing".to_string();
        assert_eq!(bar_text(&m), "a worker is missing");
        edit_display(&mut m);
        assert_eq!(bar_text(&m), UNSAVED);
    }

    /// What was said before is over with a change from elsewhere, but for what is wrong and for
    /// an Apply that is not done.
    // Mutation check: say it whatever is wrong.
    #[test]
    fn a_change_from_elsewhere_takes_the_place_of_what_is_over() {
        let applied = |m: &SettingsModel, outcome, left: &[&str]| Msg::Applied {
            shipped: std::sync::Arc::new(m.model.working.clone()),
            result: Ok((
                outcome,
                left.iter().map(|path| (*path).to_string()).collect(),
            )),
        };
        let failed = |m: &SettingsModel| Msg::Applied {
            shipped: std::sync::Arc::new(m.model.working.clone()),
            result: Err("disk on fire".to_string()),
        };
        let terminal = icedtea_registry_schema::behavior::TERMINAL;
        type Said<'a> = &'a dyn Fn(&SettingsModel) -> Msg;
        let reloaded = ReloadOutcome::Reloaded;
        let absent = ReloadOutcome::CompositorAbsent;
        let cases: [(Said, bool); 9] = [
            (&|_| Msg::Apply, true),
            (&|m| applied(m, reloaded, &[]), false),
            (&|m| applied(m, absent, &[]), false),
            (&|_| Msg::WallpaperPickerCancelled, false),
            (&|_| Msg::WallpaperPickerEnded, true),
            (&|m| applied(m, reloaded, &[terminal]), true),
            (&|m| applied(m, absent, &[terminal]), true),
            // There is nothing left to save.
            (&|m| failed(m), false),
            (
                &|_| Msg::WallpaperPickerFailed("no portal".to_string()),
                true,
            ),
        ];
        for (said, stays) in cases {
            let (mut m, _dir, _workers) = model();
            let msg = said(&m);
            let what = format!("{msg:?}");
            update(&mut m, msg);
            let before = m.said();
            assert!(!before.is_empty(), "{what}");
            hear_of_other_settings(&mut m);
            let expected = match stays {
                true => before.as_str(),
                false => CHANGED_ELSEWHERE,
            };
            assert_eq!(m.said(), expected, "{what}");
        }

        let (mut m, _dir, _workers) = model();
        m.model.working.appearance.bar_height = 60;
        let msg = failed(&m);
        update(&mut m, msg);
        hear_of_other_settings(&mut m);
        assert_eq!(m.said(), "Failed to save: disk on fire");

        let (mut m, _dir, _workers) = model();
        update(&mut m, Msg::Apply);
        update(&mut m, Msg::Apply);
        update(&mut m, Msg::Apply);
        // The first two are not the last word.
        for (left, says) in [
            (&[terminal][..], ["Applying\u{2026}"; 2]),
            (&[], ["Applying\u{2026}"; 2]),
            (&[], ["Applied", CHANGED_ELSEWHERE]),
        ] {
            let done = applied(&m, reloaded, left);
            update(&mut m, done);
            assert_eq!(m.said(), says[0]);
            hear_of_other_settings(&mut m);
            assert_eq!(m.said(), says[1]);
        }
    }

    /// The registry has other settings than before, which are not from here. They are read, unless
    /// something of ours is under way.
    fn hear_of_other_settings(m: &mut SettingsModel) -> Cmd<Msg> {
        let read = update(m, Msg::SettingsChanged);
        if m.follows.is_none() {
            assert!(!m.applying.is_empty() || !m.can_edit());
            return read;
        }
        let mut now = m.model.saved.clone();
        now.appearance.snap_gap += 1;
        let loaded = (Arc::new(now), m.model.damaged.clone());
        let msg = Msg::ConfigLoaded {
            number: m.asked,
            result: Ok(loaded),
        };
        update(m, msg)
    }

    /// Whatever is applied here changes the registry too, which is told of like any other change.
    /// That it is applied stays the last word, as nothing was changed elsewhere.
    // Mutation check: say it of whatever is read.
    #[test]
    fn what_is_applied_here_is_not_changed_elsewhere() {
        let dir = tempfile::tempdir().expect("tempdir");
        let image = a_real_image(dir.path(), "a.png");
        let count = changes(&test_model().0, &image).len();
        let mut applied = 0;
        for at in 0..count {
            let (mut m, workers) = test_model();
            let all = changes(&m, &image).swap_remove(at);
            let what = format!("{all:?}");
            for msg in all {
                run_tasks(&update(&mut m, msg));
            }
            workers.settle(&mut m);
            if !m.is_dirty() {
                // It is one of a display.
                continue;
            }
            applied += 1;
            run_tasks(&update(&mut m, Msg::Apply));
            apply_as_the_worker(&mut m, &workers);
            assert_eq!(bar_text(&m), "Applied", "{what}");
            run_tasks(&update(&mut m, Msg::SettingsChanged));
            workers.settle(&mut m);
            assert!(m.follows.is_none() && !m.is_stale, "it is read");
            assert_eq!(bar_text(&m), "Applied", "{what}");
        }
        assert!(applied > 20, "{applied}");
    }

    /// Answer the Apply that waits.
    fn apply_as_the_worker(m: &mut SettingsModel, workers: &TestWorkers) {
        let request = workers.reload.try_recv().expect("an Apply");
        let crate::ipc::reload::ReloadRequest::Apply {
            cfg,
            since,
            registry,
            ..
        } = request
        else {
            panic!("another request");
        };
        let since: Vec<_> = since.iter().collect();
        let left = crate::model::apply(&cfg, &since, &registry).expect("it is written");
        let result = Ok((ReloadOutcome::Reloaded, left));
        let shipped = cfg;
        run_tasks(&update(m, Msg::Applied { shipped, result }));
    }

    /// It is said of what this window has, once it is read. What the start menu keeps, or the
    /// compositor of the displays, is no setting of these, and what an Apply wrote that seemed to
    /// fail is ours.
    // Mutation checks: say it of all that is stored; do not say it; forget what may be applied.
    #[test]
    fn only_settings_that_are_changed_elsewhere_are_said_to_be() {
        type Change = fn(&mut icedtea_registry_schema::Config);
        let ours: Change = |cfg| cfg.appearance.bar_height = 60;
        let cases: [(&str, Change, &str); 6] = [
            ("nothing", |_| {}, ""),
            (
                "the mode",
                |cfg| cfg.appearance.color_scheme = icedtea_registry_schema::ColorScheme::Light,
                CHANGED_ELSEWHERE,
            ),
            (
                "a shortcut",
                |cfg| drop(cfg.keybindings.remove("close")),
                CHANGED_ELSEWHERE,
            ),
            (
                "a pinned program",
                |cfg| cfg.launcher.pinned.push("another.desktop".to_string()),
                "",
            ),
            (
                "a display",
                |cfg| {
                    cfg.displays.push(icedtea_registry_schema::DisplayConfig {
                        name: "DP-9".to_string(),
                        enabled: true,
                        width: 1920,
                        height: 1080,
                        refresh_mhz: 60000,
                        place: None,
                        scale: 1.0,
                        transform: 0,
                    });
                },
                "",
            ),
            ("ours", ours, ""),
        ];
        for (what, change, says) in cases {
            let (mut m, workers) = test_model();
            let mut now = m.model.saved.clone();
            change(&mut now);
            if what == "ours" {
                m.maybe_applied.push(now.clone());
                m.model.working = now.clone();
            }
            let read = update(&mut m, Msg::SettingsChanged);
            assert_eq!(footer_text(&m), if what == "ours" { UNSAVED } else { "" });
            drop(read);
            let msg = Msg::ConfigLoaded {
                number: m.asked,
                result: Ok((Arc::new(now.clone()), Vec::new())),
            };
            update(&mut m, msg);
            assert_eq!(m.model.saved, now, "{what}");
            assert_eq!(footer_text(&m), says, "{what}");
            // What the user is about to apply is of more use to them.
            update(&mut m, Msg::BarHeightChanged(90.0));
            hear_of_other_settings(&mut m);
            assert_eq!(footer_text(&m), UNSAVED, "{what}");
            workers.settle(&mut m);
        }
    }

    /// Run a `Cmd::Task`'s closure, the way `App::drain` does after the fold.
    fn run_task(cmd: &Cmd<Msg>) {
        match cmd {
            Cmd::Task(task) => task(),
            Cmd::Batch(cmds) if !is_idle(cmd) => {
                cmds.iter().filter(|cmd| !is_idle(cmd)).for_each(run_task);
            }
            other => panic!("expected a Cmd::Task, got {other:?}"),
        }
    }

    /// Every node the tree lays out, by id.
    fn node_ids(probe: &icedtea_ui::view::app::Probe<Msg>) -> Vec<String> {
        let mut out = Vec::new();
        for node in probe.root().descendants() {
            if let Some(id) = node.id() {
                out.push(id.as_str().to_string());
            }
        }
        out
    }

    pub(crate) fn probe_of(mut m: SettingsModel) -> icedtea_ui::view::app::Probe<Msg> {
        // As the first frame would tell it.
        m.is_narrow = true;
        probe_in(m, (480, 420))
    }

    /// The same in a window of that `size`.
    pub(crate) fn probe_in(
        m: SettingsModel,
        size: (u32, u32),
    ) -> icedtea_ui::view::app::Probe<Msg> {
        let sheet = crate::style::sheet_in(
            icedtea_ui::app::ThemeEnv::default(),
            ColorScheme::Dark,
            &icedtea_registry_schema::Palette::default(),
        );
        icedtea_ui::view::App::new(m, update, view)
            .probe(
                size,
                sheet,
                icedtea_ui::text::FontDatabase::probe_only(),
                icedtea_ui::icons::IconTheme::with_name_and_roots("hicolor", vec![]),
                std::rc::Rc::new(icedtea_ui::anim::ManualClock::new()),
            )
            .expect("the settings tree lays out")
    }

    /// A text field is as wide whatever is in it.
    // Mutation checks: do not have it fill its row; leave out the least width.
    #[test]
    fn a_text_field_does_not_shrink_to_its_text() {
        for (page, id) in [
            (PageId::Appearance, "appearance_wallpaper_entry"),
            (PageId::Behavior, "behavior_terminal"),
            (PageId::Workspaces, "ws_name_0"),
        ] {
            let width = |text: &str| {
                let (mut m, _workers) = test_model();
                m.page = page;
                m.model.working.behavior.terminal = text.to_string();
                m.model.working.workspace_names[0] = text.to_string();
                m.wallpaper_typed = Some((text.to_string(), None));
                m.wallpaper_error = Some("An error that is wider than the field is. ".repeat(3));
                let probe = probe_of(m);
                let mut nodes = probe.root().descendants();
                let node = nodes.find(|node| node.id().is_some_and(|it| it.as_str() == id));
                let node = node.expect(id);
                let row = node.parent().expect("a row");
                let [is, all] = [&node, &row].map(|node| {
                    let allocation = probe.allocation(node).expect("an allocation");
                    allocation.border_box.x + allocation.border_box.width
                });
                let left = probe.allocation(&node).expect("one").border_box.x;
                if page == PageId::Appearance {
                    assert!(all - is < 1.0, "{id} ends at {is} of {all}");
                }
                is - left
            };
            assert!(width("a") >= 200.0, "{id}");
            assert!((width("a") - width("foot")).abs() < 0.5, "{id}");
        }
    }

    /// The list of the pages has only their icons in a window that is narrow, and is at its left
    /// from its top to its bottom; the page has the rest.
    // Mutation checks: do not make it narrower; have it as high as its rows.
    #[test]
    fn the_list_of_the_pages_gets_narrow() {
        for (is_narrow, width) in [(false, 212.0), (true, 52.0)] {
            let (mut m, _dir, _workers) = model();
            update(&mut m, Msg::Narrowed(is_narrow));
            let probe = probe_in(m, (480, 420));
            let [list, page, row] =
                ["sidebar", "appearance", "nav_displays"].map(|id| box_of(&probe, id));
            assert_eq!(
                (list.x, list.y, list.width, list.height),
                (0.0, 0.0, width, 420.0)
            );
            assert_eq!((page.x, page.width), (width, 480.0 - width));
            assert!(row.width == width && row.bottom() <= 420.0, "{row:?}");
        }
    }

    /// Every control is as wide as it is to be, and all there is on each page is in the window,
    /// from the smallest that there is: nothing scrolls sideways.
    // Mutation checks: keep the wide column of names, or the wide padding, in a narrow window; have
    // it narrow only below 800 px; put the button beside the colours; have the page scroll sideways.
    #[test]
    fn there_is_room_for_the_controls() {
        let closing = (PageId::Appearance, super::Closing::Asked { is_seen: true });
        let pages = PageId::ALL.map(|page| (page, super::Closing::No));
        for (page, closing) in pages.into_iter().chain([closing]) {
            let layout = |width: u32| {
                let (mut m, _dir, _workers) = model();
                m.page = page;
                m.closing = closing;
                m.is_narrow = width < super::WIDE_PX;
                // A colour more than there is by itself.
                m.model.working.appearance.palette.accent = "#123456".to_string();
                m.model.saved.appearance.palette.accent = "#654321".to_string();
                m.model.working.appearance.bar_height += 1;
                m.capturing = Some("snap:left".to_string());
                edit_display(&mut m);
                let mut second = head("DP-2");
                second.description = "Some Great Company Inc. PA32UCDM 0x1234".to_string();
                second.x = 5000;
                m.displays.heads.push(second);
                let probe = probe_in(m, (width, super::MIN_SIZE.1));
                let shown = probe.root().descendants();
                let shown =
                    shown.filter_map(|node| Some((probe.allocation(&node)?.border_box, node)));
                shown.collect::<Vec<_>>()
            };
            let controls = |all: &[(icedtea_ui::layout::Rect, icedtea_ui::css::node::Node)]| {
                let nodes = all.iter();
                let nodes = nodes.filter(|(_, node)| ["button", "switch"].contains(&&*node.name()));
                let named =
                    nodes.filter_map(|(at, node)| Some((node.id()?.as_str().to_string(), *at)));
                named.collect::<Vec<_>>()
            };
            let free = controls(&layout(1400));
            assert!(!free.is_empty());
            let least = super::MIN_SIZE.0;
            let widths = (least..960).step_by(30).chain([super::WIDE_PX - 1, 960]);
            for width in widths {
                let all = layout(width);
                for (at, node) in &all {
                    let is_within = at.x >= -0.5 && at.right() <= width as f32 + 0.5;
                    let what = (node.name(), node.id(), node.classes());
                    assert!(
                        is_within || at.width < 0.5,
                        "{page:?} in {width}: {what:?} {at:?}"
                    );
                    let is_bar = node.classes().iter().any(|it| it.as_str() == "horizontal")
                        && &*node.name() == "scrollbar";
                    assert!(!is_bar || at.height < 0.5, "{page:?} in {width}: {at:?}");
                }
                for ((id, it), (_, free)) in controls(&all).iter().zip(&free) {
                    let is_whole = (it.width - free.width).abs() < 0.5;
                    let is_within = it.right() <= width as f32 - 12.0;
                    assert!(is_whole && is_within, "{id} in {width}: {it:?}, {free:?}");
                }
            }
        }
    }

    /// Each row holds what is in it, in any window: with too little room it would be in the middle
    /// of that, and further to the left than the other rows.
    // Mutation check: have a text field be 200 px at least, without its padding.
    #[test]
    fn a_row_begins_where_the_others_do() {
        for page in PageId::ALL {
            // Narrower than is asked for, too: on a small screen it gets no more.
            for width in (480..960).step_by(30) {
                let (mut m, _dir, _workers) = model();
                m.page = page;
                m.is_narrow = width < super::WIDE_PX;
                let picture = "/a/folder/with a name/that is not short/picture.png";
                m.model.working.appearance.wallpaper = Some(picture.to_string());
                edit_display(&mut m);
                let probe = probe_in(m, (width, super::MIN_SIZE.1));
                let nodes = probe.root().descendants();
                let mut rows = 0;
                for row in
                    nodes.filter(|node| node.classes().iter().any(|it| it.as_str() == "setting"))
                {
                    let Some(at) = probe
                        .allocation(&row)
                        .filter(|at| at.border_box.width > 0.5)
                    else {
                        continue;
                    };
                    rows += 1;
                    for part in row.children() {
                        let is = probe.allocation(&part).expect("laid out").border_box;
                        let all = at.border_box;
                        assert!(
                            is.x >= all.x - 0.5 && is.right() <= all.right() + 0.5,
                            "{page:?} in {width}: {is:?} in {all:?}, {:?}",
                            part.id()
                        );
                    }
                }
                assert!(rows > 0 || page == PageId::Keybindings, "{page:?} has none");
            }
        }
    }

    /// In the smallest window the bar is there with all of its buttons, and what of a page has no
    /// room above it scrolls.
    // Mutation checks: have the pages be as high as they would; keep the text of the bar from
    // scrolling.
    #[test]
    fn the_bar_is_in_the_smallest_window() {
        for page in PageId::ALL {
            let (mut m, _dir, _workers) = model();
            m.page = page;
            m.is_narrow = true;
            edit_display(&mut m);
            m.status = "This is a rather long text for what went wrong. ".repeat(30);
            let probe = probe_in(m, super::MIN_SIZE);
            let [pages, footer] = ["pages", "footer"].map(|id| box_of(&probe, id));
            let buttons = ["revert", "apply"].map(|id| box_of(&probe, id));
            let height = super::MIN_SIZE.1 as f32;
            assert!(pages.height >= 100.0, "{page:?}: {pages:?}");
            assert!(pages.bottom() <= footer.y, "{page:?}: {pages:?} {footer:?}");
            for it in [footer].iter().chain(&buttons) {
                assert!(it.height > 0.0 && it.bottom() <= height, "{page:?}: {it:?}");
            }
        }
    }

    /// The frame every page hangs off. The bar is there for as long as there is something to say,
    /// and its buttons for as long as there is something that they are for: a change of a display
    /// counts as well, and there is one pair for all.
    // Mutation checks: leave out the bar; have it always; have the buttons always; leave out the
    // displays.
    #[test]
    fn the_bar_is_there_when_there_is_something_to_say() {
        let has = |m: SettingsModel| {
            let ids = node_ids(&probe_of(m));
            assert!(
                ["root", "nav", "pages"]
                    .iter()
                    .all(|id| ids.contains(&(*id).to_string()))
            );
            let count = |id: &str| ids.iter().filter(|it| *it == id).count();
            ["footer", "revert", "apply"].map(count)
        };
        let of = |change: fn(&mut SettingsModel)| {
            let (mut m, _dir, _workers) = model();
            change(&mut m);
            has(m)
        };
        assert_eq!(of(|_| {}), [0, 0, 0]);
        assert_eq!(of(|m| m.status = "Applied".to_string()), [1, 0, 0]);
        assert_eq!(
            of(|m| m.model.working.appearance.bar_height = 50),
            [1, 1, 1]
        );
        assert_eq!(of(edit_display), [1, 1, 1]);
    }

    /// Have a display that is moved, which is not applied.
    fn edit_display(m: &mut SettingsModel) {
        m.outputs_available = true;
        m.displays.heads = vec![head("DP-1")];
        crate::pages::displays::state::place(&mut m.displays, 0, (640, 480));
    }

    /// The one Apply is for all pages, and each part of it only where there is something to apply
    /// and nothing in its way: a shortcut in conflict keeps no display from it.
    // Mutation checks: send both always; none if one of them cannot be; leave one of them out of
    // `RevertAll`.
    #[test]
    fn apply_and_revert_are_for_all_pages() {
        for (saves, in_conflict, moves) in [
            (true, false, false),
            (false, false, true),
            (true, false, true),
            (true, true, true),
        ] {
            let (mut m, _workers) = test_model();
            if moves {
                edit_display(&mut m);
            }
            if saves {
                update(&mut m, Msg::BarHeightChanged(50.0));
            }
            if in_conflict {
                let keys = &mut m.model.working.keybindings;
                let combo = keys["close"].clone();
                keys.insert("quit".to_string(), combo);
            }
            assert!(!bar_text(&m).is_empty());
            let displays = pages::displays::can_apply(&m);
            assert_eq!((m.can_save(), displays), (saves && !in_conflict, moves));
            update(&mut m, Msg::ApplyAll);
            assert_eq!(m.status == APPLYING, saves && !in_conflict);
            update(&mut m, Msg::RevertAll);
            assert!(!pages::displays::can_revert(&m));
            assert_eq!(m.is_reverting(), saves);
        }
    }

    /// What is well is said for a while, and what is wrong until something is done about it.
    // Mutation checks: do not start the wait; clear what came since; clear a failure.
    #[test]
    fn what_is_well_is_not_said_for_good() {
        fn waits(cmd: &Cmd<Msg>) -> Option<Msg> {
            match cmd {
                Cmd::After(_, msg) => Some(msg()),
                Cmd::Batch(all) => all.iter().find_map(waits),
                _ => None,
            }
        }
        let (mut m, _workers) = test_model();
        let first = waits(&update(&mut m, Msg::WallpaperPickerCancelled)).expect("a wait");
        assert_eq!(bar_text(&m), "Wallpaper selection cancelled");
        m.displays_status = pages::displays::STATUS_APPLIED.to_string();
        let second = waits(&update(&mut m, Msg::PageSelected(0)));
        // Leaving the page has cleared that again, and it is the first text still.
        assert!(second.is_none());
        update(&mut m, first.clone());
        assert_eq!(bar_text(&m), "");
        update(&mut m, Msg::WallpaperPickerCancelled);
        update(&mut m, first);
        assert_eq!(bar_text(&m), "Wallpaper selection cancelled", "a later one");

        let (mut m, _workers) = test_model();
        m.fail(Failure::Chooser, "It did not work");
        assert!(waits(&hear_of_other_settings(&mut m)).is_none());
        assert!(bar_text(&m).contains("It did not work"));
    }

    /// Another page is no answer to what went wrong with the displays. That it went well is read
    /// by then.
    // Mutation checks: clear it all; clear nothing.
    #[test]
    fn what_is_wrong_with_the_displays_is_said_on_another_page() {
        use pages::displays::{STATUS_APPLIED, STATUS_DROPPED, STATUS_REJECTED};
        for (status, stays) in [
            (STATUS_REJECTED, true),
            ("Apply failed: no way", true),
            (STATUS_APPLIED, false),
            (STATUS_DROPPED, false),
        ] {
            let (mut m, _workers) = test_model();
            m.displays_status = status.to_string();
            update(&mut m, Msg::PageSelected(PageId::Workspaces.index()));
            assert_eq!(bar_text(&m), if stays { status } else { "" });
        }
    }

    /// The bar says each thing once, though the settings and the displays are applied together.
    // Mutation checks: compare only what is all the same; leave out what is damaged.
    #[test]
    fn the_bar_does_not_repeat_itself() {
        let (mut m, _workers) = test_model();
        m.model.damaged = vec!["/org/icedtea/a".to_string()];
        let damage = super::damage_text(&m.model.damaged);
        m.displays_status = pages::displays::STATUS_APPLIED.to_string();
        m.status = "Applied".to_string();
        assert_eq!(bar_text(&m), format!("Applied. {damage}"));
        m.status = String::new();
        assert_eq!(bar_text(&m), format!("Applied. {damage}"));
        m.displays_status = String::new();
        assert_eq!(bar_text(&m), damage);
        edit_display(&mut m);
        assert_eq!(bar_text(&m), format!("{UNSAVED}. {damage}"));
    }

    fn quits(cmd: &Cmd<Msg>) -> bool {
        match cmd {
            Cmd::Quit => true,
            Cmd::Batch(all) => all.iter().any(quits),
            _ => false,
        }
    }

    /// The window asks before it closes over changes that are not applied, once: to be asked again
    /// closes it, so nothing waits for it for good. What is sent to be written is not lost.
    // Mutation checks: never ask; ask each time; ask with an Apply under way; do not look at the
    // displays; ask while the settings are being reverted; take a question for seen that was asked
    // while the user was at another window, or for not seen by one who came and left.
    #[test]
    fn a_window_with_changes_asks_before_it_closes() {
        let asks = |m: &SettingsModel| super::instead_of_closing(m).is_some();
        let (mut m, _workers) = test_model();
        assert!(!asks(&m), "nothing is changed");
        update(&mut m, Msg::BarHeightChanged(50.0));
        let asked = super::instead_of_closing(&m).expect("it asks");
        let cmd = update(&mut m, asked);
        assert!(matches!(cmd, Cmd::FocusId(id) if id == "close_apply"));
        assert!(!asks(&m), "the second time it closes");
        m.closing = super::Closing::Asked { is_seen: false };
        assert!(asks(&m), "nobody has seen that");
        update(&mut m, Msg::Activated(false));
        assert!(asks(&m));
        update(&mut m, Msg::Activated(true));
        update(&mut m, Msg::Activated(false));
        assert!(!asks(&m), "the user has been there");
        update(&mut m, Msg::CloseAsked);
        assert!(asks(&m), "and is not by now");
        assert!(bar_text(&m).contains("Unsaved changes"));
        let ids = node_ids(&probe_of(m));
        let has = |id: &str| ids.iter().any(|it| it == id);
        assert!(has("close_cancel") && has("close_discard") && has("close_apply"));
        assert!(!has("apply") && !has("revert"));

        let (mut m, _workers) = test_model();
        update(&mut m, Msg::BarHeightChanged(50.0));
        update(&mut m, Msg::Apply);
        assert!(!asks(&m), "it is on its way");
        update(&mut m, Msg::BarHeightChanged(51.0));
        assert!(asks(&m), "and that is not");
        update(&mut m, Msg::Revert);
        assert!(!asks(&m), "the user has dropped it");

        let (mut m, _workers) = test_model();
        edit_display(&mut m);
        assert!(asks(&m));
        m.displays.submitted = Some(m.displays.wishes.clone());
        m.displays_in_flight = true;
        assert!(!asks(&m), "it is on its way");

        // The user puts it back by hand, or stays.
        let (mut m, _workers) = test_model();
        let height = m.model.working.appearance.bar_height;
        update(&mut m, Msg::BarHeightChanged(50.0));
        update(&mut m, Msg::CloseAsked);
        update(&mut m, Msg::BarHeightChanged(f64::from(height)));
        assert_eq!((m.closing, bar_text(&m).as_str()), (super::Closing::No, ""));
        update(&mut m, Msg::BarHeightChanged(50.0));
        update(&mut m, Msg::CloseAsked);
        assert!(!quits(&update(&mut m, Msg::CloseCancelled)));
        assert!(asks(&m) && bar_text(&m) == UNSAVED);
        update(&mut m, Msg::CloseAsked);
        assert!(quits(&update(&mut m, Msg::CloseDiscarded)));
    }

    /// Apply closes the window once all is applied, and not if it is not.
    // Mutation checks: close at once; close whatever comes of it; do not wait for the displays, or
    // for whether the compositor leaves it at that; stay for good.
    #[test]
    fn apply_before_closing_closes_only_when_it_worked() {
        let answer = |m: &SettingsModel, works: bool| Msg::Applied {
            shipped: std::sync::Arc::new(m.model.working.clone()),
            result: match works {
                true => Ok((ReloadOutcome::Reloaded, Vec::new())),
                false => Err("no room".to_string()),
            },
        };
        for works in [true, false] {
            let (mut m, _workers) = test_model();
            update(&mut m, Msg::BarHeightChanged(50.0));
            update(&mut m, Msg::CloseAsked);
            assert!(!quits(&update(&mut m, Msg::CloseApplied)));
            assert_eq!(bar_text(&m), APPLYING);
            let msg = answer(&m, works);
            assert_eq!(quits(&update(&mut m, msg)), works);
            assert_eq!(m.closing, super::Closing::No);
            assert_eq!(bar_text(&m).contains("no room"), !works);
        }

        let reply = |msg| Msg::Outputs(std::sync::Arc::new(msg));
        for works in [true, false] {
            use crate::outputs::OutputsMsg;
            let (mut m, _workers) = test_model();
            update(&mut m, Msg::BarHeightChanged(50.0));
            edit_display(&mut m);
            m.closing = super::Closing::Applying;
            m.displays_in_flight = true;
            m.displays.submitted = Some(m.displays.wishes.clone());
            update(&mut m, Msg::Apply);
            let msg = answer(&m, true);
            assert!(!quits(&update(&mut m, msg)), "the displays are to come");
            let msg = match works {
                true => OutputsMsg::ApplySucceeded,
                false => OutputsMsg::ApplyFailed,
            };
            let is_over = quits(&update(&mut m, reply(msg)));
            assert!(!is_over, "the compositor may take it back");
            assert_eq!(m.closing == super::Closing::Applying, works);
        }
        for is_kept in [true, false] {
            use crate::outputs::OutputsMsg;
            let (mut m, _workers) = test_model();
            edit_display(&mut m);
            m.closing = super::Closing::Applying;
            m.displays_in_flight = true;
            m.displays.submitted = Some(m.displays.wishes.clone());
            update(&mut m, reply(OutputsMsg::ApplySucceeded));
            let heads = m.displays.heads.clone();
            let msg = match is_kept {
                true => OutputsMsg::Settled,
                false => OutputsMsg::NotApplied(heads),
            };
            assert_eq!(quits(&update(&mut m, reply(msg))), is_kept);
            assert_eq!(m.closing, super::Closing::No);
        }

        // What cannot be applied says why, and is there still.
        let (mut m, _workers) = test_model();
        let combo = m.model.working.keybindings["close"].clone();
        m.model.working.keybindings.insert("quit".into(), combo);
        let cmd = update(&mut m, Msg::CloseAsked);
        assert!(matches!(cmd, Cmd::FocusId(id) if id == "close_cancel"));
        assert!(bar_text(&m).contains("is set for"));
        assert!(!quits(&update(&mut m, Msg::CloseApplied)));
        assert_eq!(m.closing, super::Closing::No);
    }

    /// One that is to close once all is applied stays if somebody wants it meanwhile. What was
    /// asked before it closes is still to be answered.
    // Mutation checks: let it close, with a page or without; answer the question.
    #[test]
    fn a_window_that_is_wanted_again_does_not_close() {
        for page in [None, Some(PageId::Displays)] {
            let (mut m, _workers) = test_model();
            let was = m.page;
            update(&mut m, Msg::BarHeightChanged(50.0));
            update(&mut m, Msg::CloseAsked);
            let asked = m.closing;
            update(&mut m, Msg::Wanted(page));
            assert_eq!(m.closing, asked);
            update(&mut m, Msg::CloseApplied);
            assert_eq!(m.closing, super::Closing::Applying);
            update(&mut m, Msg::Wanted(page));
            let shipped = std::sync::Arc::new(m.model.working.clone());
            let result = Ok((ReloadOutcome::Reloaded, Vec::new()));
            let msg = Msg::Applied { shipped, result };
            assert!(!quits(&update(&mut m, msg)));
            assert!(!m.is_unsaved(), "it is applied");
            assert_eq!(
                (m.closing, m.page),
                (super::Closing::No, page.unwrap_or(was))
            );
        }
    }

    /// A window that is to close does not wait for good for a compositor, or a worker, that does not
    /// answer: it closes if all was applied as far as is known, and else it stays.
    // Mutation checks: do not start the wait; take that of an earlier time; close whatever is
    // still to come; stay when only the last word is.
    #[test]
    fn a_window_that_closes_does_not_wait_for_good() {
        fn waited(cmd: &Cmd<Msg>) -> Option<Msg> {
            match cmd {
                Cmd::After(after, msg) if *after == super::CLOSING_TAKES => {
                    Some(msg()).filter(|msg| matches!(msg, Msg::CloseWaited(_)))
                }
                Cmd::Batch(all) => all.iter().find_map(waited),
                _ => None,
            }
        }
        for (is_unsettled, closes) in [(true, true), (false, false)] {
            let (mut m, _workers) = test_model();
            update(&mut m, Msg::BarHeightChanged(50.0));
            update(&mut m, Msg::CloseAsked);
            let old = waited(&update(&mut m, Msg::CloseApplied)).expect("a wait");
            update(&mut m, Msg::CloseCancelled);
            let new = waited(&update(&mut m, Msg::CloseApplied)).expect("a wait");
            m.displays_unsettled = is_unsettled;
            while is_unsettled && !m.applying.is_empty() {
                let shipped = std::sync::Arc::new(m.model.working.clone());
                let result = Ok((ReloadOutcome::Reloaded, Vec::new()));
                update(&mut m, Msg::Applied { shipped, result });
            }
            assert!(!quits(&update(&mut m, old)));
            assert_eq!(m.closing, super::Closing::Applying);
            assert_eq!(quits(&update(&mut m, new)), closes);
            assert_eq!(m.closing, super::Closing::No);
            assert!(super::instead_of_closing(&m).is_none());
        }
    }

    /// What went wrong before, and is no matter of what is applied, keeps no window open. It is said
    /// until then.
    // Mutation checks: keep either, or one that is of no page; drop them with the question already.
    #[test]
    fn an_old_failure_does_not_keep_the_window_open() {
        let (mut m, _workers) = test_model();
        update(&mut m, Msg::BarHeightChanged(50.0));
        m.fail(Failure::Chooser, "no chooser");
        m.displays_status = pages::displays::STATUS_REJECTED.to_string();
        update(&mut m, Msg::CloseAsked);
        assert_eq!(m.failures.len(), 1);
        update(&mut m, Msg::CloseApplied);
        let shipped = std::sync::Arc::new(m.model.working.clone());
        let result = Ok((ReloadOutcome::Reloaded, Vec::new()));
        assert!(quits(&update(&mut m, Msg::Applied { shipped, result })));

        // Only a display is to be applied, so that no answer about a save takes it back.
        let (mut m, _workers) = test_model();
        edit_display(&mut m);
        for what in [Failure::Chooser, Failure::Read, Failure::Worker] {
            m.fail(what, "it did not work");
        }
        update(&mut m, Msg::CloseAsked);
        update(&mut m, Msg::CloseApplied);
        assert!(m.failures.is_empty());
    }

    /// The small picture of the wallpaper is made elsewhere, for each wallpaper once: not again
    /// for the palette, which takes the place of the page. One that cannot be made says why.
    // Mutation checks: ask with each message; take an answer for another wallpaper; keep the
    // picture of the last one; do not say what is wrong.
    #[test]
    fn the_picture_of_the_wallpaper_is_made_once_and_elsewhere() {
        use crate::ipc::fs::FsRequest;
        fn run_all(cmd: &Cmd<Msg>) {
            match cmd {
                Cmd::Batch(all) => all.iter().for_each(run_all),
                Cmd::Task(task) => task(),
                _ => {}
            }
        }
        let says = |m: &SettingsModel| {
            let page = pages::appearance::view(m);
            let status = pages::find::by_id(&page, "appearance_wallpaper_status");
            pages::find::texts(status.expect("a status")).join(" ")
        };
        let (mut m, workers) = test_model();
        let asked = |workers: &TestWorkers| {
            let asked = workers.fs.try_iter().flat_map(|request| match request {
                FsRequest::PreviewWallpapers { paths } => paths,
                _ => panic!("not asked for"),
            });
            asked.collect::<Vec<_>>()
        };
        m.model.working.appearance.wallpaper = Some("/a.png".to_string());
        run_all(&update(&mut m, Msg::PageSelected(0)));
        assert_eq!(asked(&workers), ["/a.png"]);
        let whole = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../ui/tests/fixtures/images/red-2x2.png"
        );
        let picture = crate::wallpaper::preview(std::path::Path::new(whole)).expect("a picture");
        let answer = |path: &str, result| Msg::WallpaperPreviewed {
            path: path.to_string(),
            result,
        };
        run_all(&update(&mut m, answer("/a.png", Ok(picture.clone()))));
        assert!(matches!(m.preview, Some(Ok(_))));
        run_all(&update(&mut m, Msg::ColorPickerOpened(ColorSlot::Accent)));
        run_all(&update(&mut m, Msg::ColorPickerClosed));
        run_all(&update(&mut m, Msg::BarHeightChanged(50.0)));
        assert!(asked(&workers).is_empty() && m.preview.is_some());
        assert_eq!(says(&m), "In /");

        m.model.working.appearance.wallpaper = Some("/b.png".to_string());
        run_all(&update(&mut m, Msg::PageSelected(0)));
        assert!(m.preview.is_none());
        assert_eq!(asked(&workers), ["/b.png"]);
        update(&mut m, answer("/a.png", Ok(picture)));
        assert!(m.preview.is_none(), "that was for the last one");
        let missing = crate::wallpaper::MISSING;
        update(&mut m, answer("/b.png", Err(missing.to_string())));
        assert_eq!(says(&m), missing);
        run_all(&update(&mut m, Msg::WallpaperCleared));
        assert!(m.preview.is_none() && asked(&workers).is_empty());

        // The one that the program starts with.
        let mut cfg = icedtea_registry_schema::default_config();
        cfg.appearance.wallpaper = Some("/c.png".to_string());
        let loaded = (std::sync::Arc::new(cfg), Vec::new());
        let (handles, _reload, _portal, fs) = crate::ipc::handles_for_test();
        let _m = SettingsModel::with_loaded(direct_registry(), Some(loaded), handles);
        let first = fs.try_recv();
        assert!(matches!(first, Ok(FsRequest::PreviewWallpapers { paths }) if paths == ["/c.png"]));
    }

    /// The page has a small picture of each set in the mode that is chosen, made once for each mode,
    /// and says so where the desktop has only a plain colour: if the set is not there, or is none.
    // Mutation checks: do not ask in `with_wallpapers`, or with another mode; ask each time; take
    // the other mode's; look only for the path in `has_set`; do not keep the answers.
    #[test]
    fn the_sets_are_shown_as_they_are_in_the_mode() {
        use crate::ipc::fs::FsRequest;
        let is_plain = |m: &SettingsModel| {
            let texts = pages::find::texts(&pages::appearance::view(m)).join("\n");
            assert!(
                ["Waves", "Ice cubes", "Ripples"]
                    .iter()
                    .all(|it| texts.contains(it))
            );
            texts.contains("one plain colour")
        };
        let path = |set: WallpaperSet, scheme: ColorScheme| {
            format!("/{}-{}.png", set.name(), scheme.name())
        };
        let (m, workers) = test_model();
        assert!(is_plain(&m));
        assert!(workers.fs.is_empty());
        let all = WallpaperSet::ALL.into_iter();
        let all = all.flat_map(|set| ColorScheme::ALL.map(|scheme| (set, scheme)));
        let mut m = m.with_wallpapers(all.map(|it| (it, path(it.0, it.1))).collect());
        assert!(!is_plain(&m));
        let asked = || {
            let all = workers.fs.try_iter().map(|request| match request {
                FsRequest::PreviewWallpapers { paths } => paths,
                _ => panic!("not asked for"),
            });
            all.collect::<Vec<_>>()
        };
        let of = |scheme| WallpaperSet::ALL.map(|set| path(set, scheme)).to_vec();
        assert_eq!(asked(), [of(ColorScheme::Dark)]);

        let whole = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../ui/tests/fixtures/images/red-2x2.png"
        );
        let picture = crate::wallpaper::preview(std::path::Path::new(whole)).expect("a picture");
        let answer = |set, scheme, result| Msg::WallpaperPreviewed {
            path: path(set, scheme),
            result,
        };
        let ripples = WallpaperSet::Ripples;
        update(&mut m, answer(ripples, ColorScheme::Dark, Ok(picture)));
        assert!(m.set_preview(ripples).is_some());
        assert!(m.set_preview(WallpaperSet::Waves).is_none());
        run_tasks(&update(&mut m, Msg::ColorSchemeSelected(0)));
        assert_eq!(asked(), [of(ColorScheme::Light)]);
        assert!(m.set_preview(ripples).is_none());
        run_tasks(&update(&mut m, Msg::ColorSchemeSelected(1)));
        assert!(asked().is_empty());
        assert!(m.set_preview(ripples).is_some());

        let broken = Err(crate::wallpaper::BROKEN.to_string());
        update(
            &mut m,
            answer(WallpaperSet::Waves, ColorScheme::Dark, broken),
        );
        assert!(is_plain(&m), "nor has the desktop that one");
        update(&mut m, Msg::WallpaperSetSelected(2));
        assert!(!is_plain(&m));
    }

    /// A set takes the place of the user's own picture, and the other way round, and the one that
    /// there is is marked. "Remove" is back to the default.
    // Mutation checks: keep the picture with a set; mark the set beside a picture; have "Remove"
    // leave the set.
    #[test]
    fn there_is_one_wallpaper_that_is_marked() {
        use icedtea_ui::view::{Prop, PropName};
        let dir = tempfile::tempdir().expect("tempdir");
        let image = a_real_image(dir.path(), "a.png");
        let marked = |m: &SettingsModel| {
            let page = pages::appearance::view(m);
            let sets = pages::appearance::SETS.iter().filter(|(set, _)| {
                let id = format!("appearance_wallpaper_{}", set.name());
                let pick = pages::find::by_id(&page, &id).expect("a pick");
                let classes = pick.props.get(PropName::Classes);
                matches!(classes, Some(Prop::Classes(all)) if all.iter().any(|c| &**c == "chosen"))
            });
            sets.map(|(_, name)| *name).collect::<Vec<_>>()
        };
        let (mut m, workers) = test_model();
        assert_eq!(marked(&m), ["Waves"]);
        update(&mut m, Msg::WallpaperSetSelected(2));
        assert_eq!(marked(&m), ["Ripples"]);
        update(&mut m, Msg::WallpaperSetSelected(3));
        assert_eq!(marked(&m), ["Ripples"], "there is none");
        let own = |m: &mut SettingsModel| {
            run_tasks(&update(m, Msg::WallpaperChosen(image.clone())));
            workers.settle(m);
            assert_eq!(m.wallpaper_text(), image.display().to_string());
            assert!(marked(m).is_empty());
        };
        own(&mut m);
        update(&mut m, Msg::WallpaperSetSelected(1));
        assert_eq!(marked(&m), ["Ice cubes"]);
        assert_eq!(m.wallpaper_text(), "");
        own(&mut m);
        update(&mut m, Msg::WallpaperCleared);
        assert_eq!(marked(&m), ["Waves"]);
        assert!(!m.is_dirty());
    }

    /// Only the selected page's body is in the tree the stack shows, and the
    /// selection follows the model.
    #[test]
    fn the_stack_shows_the_selected_page() {
        let (m, _dir, _workers) = model();
        assert_eq!(m.page, PageId::Appearance);
        let ids = node_ids(&probe_of(m));
        assert!(ids.contains(&"appearance".to_string()));

        let (mut m2, _dir2, _workers2) = model();
        m2.page = PageId::Displays;
        let ids = node_ids(&probe_of(m2));
        assert!(ids.contains(&"displays".to_string()));
    }

    /// Where the node with this id is in the window of [`probe_of`].
    fn box_of(probe: &icedtea_ui::view::app::Probe<Msg>, id: &str) -> icedtea_ui::layout::Rect {
        let node = probe
            .root()
            .descendants()
            .find(|node| node.id().is_some_and(|it| it.as_str() == id))
            .unwrap_or_else(|| panic!("no #{id}"));
        probe.allocation(&node).expect("it is laid out").border_box
    }

    /// In a small window the list has more lines, and then a scrollbar, and the buttons stay
    /// where they are.
    // Mutation checks: one line; no most; the buttons in the middle.
    #[test]
    fn a_long_list_of_damaged_settings_can_be_read_to_its_end() {
        let layout = |damaged: usize| {
            let (mut m, _dir, _workers) = model();
            // For the bar to be there in any case.
            m.model.working.appearance.bar_height += 1;
            m.model.damaged = (0..damaged)
                .map(|n| format!("/org/icedtea/appearance/some_long_setting_{n}"))
                .collect();
            m.is_narrow = true;
            let probe = probe_in(m, (640, 420));
            ["status", "status_scroll", "apply"].map(|id| box_of(&probe, id))
        };
        let [one, view, apply] = layout(0);
        let middle = |it: icedtea_ui::layout::Rect| it.y + it.height / 2.0;
        assert!(
            (middle(view) - middle(apply)).abs() <= 1.0,
            "{view:?}, {apply:?}"
        );
        for (damaged, scrolls) in [(2, false), (40, true)] {
            let [text, view, buttons] = layout(damaged);
            assert!(text.height > one.height * 2.0, "{text:?}");
            assert!(view.x + text.width <= 640.0, "{text:?} in {view:?}");
            assert_eq!(
                text.height > view.height + 1.0,
                scrolls,
                "{text:?} in {view:?}"
            );
            assert!(
                view.height <= 100.0 && view.y + view.height <= 420.0,
                "{view:?}"
            );
            assert_eq!(buttons, apply);
        }
    }

    /// A picture of 1200x2000 does not push the fields away.
    // Mutation check: lay it out at its own size.
    #[test]
    fn a_large_wallpaper_has_a_small_preview() {
        const IMAGE: &[u8] = b"\x52\x49\x46\x46\x88\x00\x00\x00\x57\x45\x42\x50\x56\x50\x38\x4c\x7c\x00\x00\x00\x2f\xaf\xc4\xf3\x01\x07\x50\x8f\x22\xd7\xa3\xff\x01\x01\x49\xd2\xff\xfd\x81\x11\xfd\xcf\xf8\xcf\x7f\xfe\xf3\x9f\xff\xfc\xe7\x3f\xff\xf9\xcf\x7f\xfe\xf3\x9f\xff\xfc\xe7\x3f\xff\xf9\xcf\x7f\xfe\xf3\x9f\xff\xfc\xe7\x3f\xff\xf9\xcf\x7f\xfe\xf3\x9f\xff\xfc\xe7\x3f\xff\xf9\xcf\x7f\xfe\xf3\x9f\xff\xfc\xe7\x3f\xff\xf9\xcf\x7f\xfe\xf3\x9f\xff\xfc\xe7\x3f\xff\xf9\xcf\x7f\xfe\xf3\x9f\xff\xfc\xe7\x3f\xff\xf9\xcf\x7f\xfe\xf3\x9f\xff\xfc\xe7\x3f\xff\xf9\xcf\x7f\xfe\xf3\x9f\xff\xfc\xe7\x3f\xff\xf9\xff\x09";
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("wall.webp");
        std::fs::write(&path, IMAGE).expect("write the image");
        let layout = |is_made: bool| {
            let (mut m, _dir, _workers) = model();
            m.model.working.appearance.wallpaper = Some(path.display().to_string());
            if is_made {
                m.preview = Some(crate::wallpaper::preview(&path));
            }
            let probe = probe_of(m);
            let ids = ["appearance_wallpaper_preview", "appearance_wallpaper_entry"];
            ids.map(|id| box_of(&probe, id))
        };
        // Nothing moves when it comes.
        let [_, field] = layout(false);
        let [picture, beside] = layout(true);
        assert_eq!((picture.width, picture.height), (144.0, 81.0));
        assert_eq!((beside.x, beside.width), (field.x, field.width));
    }

    /// The footer is computed, not pushed: that there are changes is what
    /// `is_dirty()` says, and Revert/Apply are insensitive while clean —
    /// `main.rs:73-84`'s `update_footer` closure, with the Rc<dyn Fn()> gone.
    ///
    /// Mutation check: make `footer` always render `m.status`; this fails.
    #[test]
    fn the_footer_reports_dirtiness_without_a_flag() {
        let (mut m, _dir, _workers) = model();
        let clean = footer_text(&m);
        assert_eq!(clean, "");
        m.model.working.appearance.palette.accent = "#ff00aa".to_string();
        assert_eq!(footer_text(&m), UNSAVED);
        m.status = "Applied".to_string();
        m.model.saved = m.model.working.clone();
        assert_eq!(footer_text(&m), "Applied");
    }

    use crate::outputs::{Head, Mode, OutputsMsg};
    use std::sync::Arc;

    fn head(name: &str) -> Head {
        let mode = Mode {
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            preferred: true,
        };
        Head {
            name: name.to_string(),
            description: format!("{name} test head"),
            enabled: true,
            modes: vec![mode],
            current_mode: Some(mode),
            x: 0,
            y: 0,
            scale: 1.0,
            transform: 0,
        }
    }

    /// The glib source's `match` on OutputsMsg becomes six `update` arms
    /// (contract §2.5). Mutation check: drop the `outputs_available = true`
    /// in the `HeadsChanged` arm; this test fails. Restore.
    #[test]
    fn heads_changed_reconciles_and_marks_output_management_available() {
        let (mut m, _dir, _workers) = model();
        update(
            &mut m,
            Msg::Outputs(Arc::new(OutputsMsg::HeadsChanged(vec![head("DP-1")]))),
        );
        assert!(m.outputs_available);
        assert_eq!(m.displays.heads.len(), 1);
        assert_eq!(m.displays.selected, Some(0));
    }

    /// Neither arm can unwatch anything with no pump attached — the id lives
    /// on the pump. `Disconnected`'s `Cmd::Unwatch` is gated on a real pump in
    /// `tests/outputs_pump.rs`.
    #[test]
    fn losing_the_manager_or_the_connection_takes_the_page_out_of_service() {
        for msg in [OutputsMsg::ManagerUnavailable, OutputsMsg::Disconnected] {
            let (mut m, _dir, _workers) = model();
            m.outputs_available = true;
            m.displays_in_flight = true;
            let cmd = update(&mut m, Msg::Outputs(Arc::new(msg)));
            assert!(!m.outputs_available);
            assert!(
                !m.displays_in_flight,
                "an in-flight request can never complete now"
            );
            assert!(matches!(cmd, icedtea_ui::view::Cmd::None));
        }
    }

    /// The answer to an Apply reaches the page as any message does.
    // Mutation check: fold nothing of it but `Disconnected`.
    #[test]
    fn an_apply_reply_ends_what_is_in_flight() {
        let (mut m, _dir, _workers) = model();
        let is_edited = |m: &SettingsModel| crate::pages::displays::state::is_edited(&m.displays);
        m.displays.heads = vec![head("DP-1")];
        crate::pages::displays::state::place(&mut m.displays, 0, (640, 480));
        assert!(is_edited(&m));
        m.displays_in_flight = true;
        m.displays.submitted = Some(m.displays.wishes.clone());
        update(&mut m, Msg::Outputs(Arc::new(OutputsMsg::ApplySucceeded)));
        assert!(!m.displays_in_flight);
        assert!(
            !is_edited(&m),
            "a successful apply is no longer pending work"
        );
        assert_eq!(m.displays_status, "Applied");
    }

    fn a_real_image(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, b"pixels").expect("write the image");
        path
    }

    #[test]
    fn a_valid_typed_path_reaches_the_model_and_clears_the_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let image = a_real_image(dir.path(), "wall.png");
        let (mut m, workers) = test_model();
        m.wallpaper_error = Some("stale".to_string());

        // The `stat(2)` runs on the filesystem worker (spec D8), so the
        // verdict lands as a second message; `settle` is that round trip.
        let cmd = update(&mut m, Msg::WallpaperEdited(image.display().to_string()));
        run_task(&cmd);
        workers.settle(&mut m);

        assert_eq!(m.wallpaper_text(), image.display().to_string());
        assert_eq!(m.wallpaper_error, None);
        assert_eq!(
            m.model.working.appearance.wallpaper,
            Some(image.display().to_string())
        );
    }

    #[test]
    fn an_invalid_typed_path_shows_an_error_and_never_touches_the_model() {
        let (mut m, workers) = test_model();
        let before = m.model.working.appearance.wallpaper.clone();

        let cmd = update(
            &mut m,
            Msg::WallpaperEdited("/nonexistent/icedtea/wall.png".to_string()),
        );
        run_task(&cmd);
        workers.settle(&mut m);

        assert_eq!(m.wallpaper_text(), "/nonexistent/icedtea/wall.png");
        assert!(m.wallpaper_error.is_some(), "the field shows why");
        assert_eq!(
            m.model.working.appearance.wallpaper, before,
            "an invalid path is never written to the working copy"
        );
    }

    #[test]
    fn clearing_the_field_clears_the_wallpaper() {
        let dir = tempfile::tempdir().expect("tempdir");
        let image = a_real_image(dir.path(), "wall.png");
        let (mut m, workers) = test_model();
        let cmd = update(&mut m, Msg::WallpaperEdited(image.display().to_string()));
        run_task(&cmd);
        workers.settle(&mut m);

        update(&mut m, Msg::WallpaperEdited("   ".to_string()));
        workers.settle(&mut m);
        assert_eq!(m.model.working.appearance.wallpaper, None);
        assert_eq!(m.wallpaper_error, None, "empty is not an error");

        let cmd = update(&mut m, Msg::WallpaperEdited(image.display().to_string()));
        run_task(&cmd);
        workers.settle(&mut m);
        update(&mut m, Msg::WallpaperCleared);
        workers.settle(&mut m);
        assert!(m.wallpaper_text().is_empty());
        assert_eq!(m.model.working.appearance.wallpaper, None);
        assert_eq!(m.wallpaper_error, None);
    }

    #[test]
    fn a_portal_answer_goes_through_the_same_validation() {
        let (mut m, workers) = test_model();
        let cmd = update(
            &mut m,
            Msg::WallpaperChosen(std::path::PathBuf::from("/nonexistent/portal/wall.png")),
        );
        run_task(&cmd);
        workers.settle(&mut m);
        assert!(
            m.wallpaper_error.is_some(),
            "the portal is not trusted more than the keyboard"
        );
        assert_eq!(m.model.working.appearance.wallpaper, None);
    }

    /// Not for good: the portal may have been late, or was started since.
    // Mutation checks: do not turn it on again; turn it on without a worker; keep what
    // was said of the last try.
    #[test]
    fn a_failed_picker_disables_browse_without_touching_the_model() {
        let (mut m, _workers) = test_model();
        let before = m.model.working.clone();

        let cmd = update(
            &mut m,
            Msg::WallpaperPickerFailed("No file portal available".to_string()),
        );

        assert!(!m.portal_available, "Browse is greyed");
        assert_eq!(m.said(), "No file portal available");
        assert_eq!(m.model.working, before, "the working copy is untouched");
        assert!(!m.model.is_dirty());

        let Cmd::After(_, rested) = cmd else {
            panic!("nothing turns it on again: {cmd:?}");
        };
        update(&mut m, rested());
        assert!(m.portal_available, "Browse can be tried again");
        assert!(matches!(update(&mut m, Msg::WallpaperBrowse), Cmd::Task(_)));
        assert_eq!(m.said(), "", "of the last try");

        m.workers = crate::ipc::dead_handles_for_test();
        update(&mut m, Msg::WallpaperPickerRested);
        assert!(!m.portal_available, "nobody is there to ask the portal");
    }

    /// Amendment P2-D16: Escape in a working chooser is not a portal failure.
    ///
    /// Mutation check: give `Msg::WallpaperPickerCancelled` the same body as
    /// `WallpaperPickerFailed` (what the code did before the amendment, via
    /// `response_to_outcome`'s `Err`) and the `portal_available` assertion
    /// fails. Restore.
    #[test]
    fn a_cancelled_picker_says_so_and_leaves_browse_live() {
        let (mut m, _workers) = test_model();
        let before = m.model.working.clone();

        update(&mut m, Msg::WallpaperPickerCancelled);

        assert!(
            m.portal_available,
            "cancelling once must not grey Browse for the session"
        );
        assert_eq!(m.status, "Wallpaper selection cancelled");
        assert_eq!(m.model.working, before, "the working copy is untouched");
        assert!(!m.model.is_dirty());
    }

    #[test]
    fn browsing_without_a_portal_is_a_status_line_not_a_task() {
        let (mut m, _workers) = test_model();
        m.portal_available = false;
        let cmd = update(&mut m, Msg::WallpaperBrowse);
        assert!(
            matches!(cmd, Cmd::None),
            "no Cmd::Task is issued once the portal is known missing"
        );
        assert!(!m.said().is_empty());
    }

    #[test]
    fn browsing_with_a_portal_issues_a_task() {
        let (mut m, _workers) = test_model();
        let cmd = update(&mut m, Msg::WallpaperBrowse);
        assert!(
            matches!(cmd, Cmd::Task(_)),
            "the outbound call runs on the worker, never inside update"
        );
    }

    #[test]
    fn each_behavior_switch_writes_its_own_field() {
        let (mut m, _workers) = test_model();
        let defaults = icedtea_registry_schema::default_config().behavior;

        update(&mut m, Msg::RaiseOnFocusToggled(!defaults.raise_on_focus));
        assert_eq!(
            m.model.working.behavior.raise_on_focus,
            !defaults.raise_on_focus
        );
        assert_eq!(
            m.model.working.behavior.hide_bar_on_fullscreen, defaults.hide_bar_on_fullscreen,
            "the other two switches are untouched"
        );
        assert_eq!(m.model.working.behavior.snap_enabled, defaults.snap_enabled);

        update(
            &mut m,
            Msg::HideBarOnFullscreenToggled(!defaults.hide_bar_on_fullscreen),
        );
        update(&mut m, Msg::SnapEnabledToggled(!defaults.snap_enabled));
        assert_eq!(
            m.model.working.behavior.hide_bar_on_fullscreen,
            !defaults.hide_bar_on_fullscreen
        );
        assert_eq!(
            m.model.working.behavior.snap_enabled,
            !defaults.snap_enabled
        );
    }

    #[test]
    fn toggling_a_switch_makes_the_model_dirty_and_toggling_back_makes_it_clean() {
        let (mut m, _workers) = test_model();
        let before = m.model.working.behavior.raise_on_focus;
        update(&mut m, Msg::RaiseOnFocusToggled(!before));
        assert!(m.model.is_dirty());
        update(&mut m, Msg::RaiseOnFocusToggled(before));
        assert!(
            !m.model.is_dirty(),
            "dirty is computed from working != saved, never a latched flag"
        );
    }

    /// Mutation check: drop the `displays.position` line from
    /// `state_report_lines`; the drag interaction gate (Task 11) has nothing
    /// to read and this fails. Restore.
    ///
    /// Reconciliation (Task 8): the brief's `SettingsModel::for_test()` is not
    /// a name this crate exposes; `test_model()` (P1-D8's `pub(crate)`
    /// constructor, already used throughout this module and by
    /// `pages::displays`'s own tests) is the equivalent it does, returning the
    /// model alongside the worker queues.
    #[test]
    fn the_state_report_lines_carry_the_displays_model() {
        let (mut m, _workers) = test_model();
        m.displays.heads = Vec::new();
        m.displays.selected = None;
        let none = super::state_report_lines(&m);
        assert!(none.iter().any(|l| l == "state displays.selected none"));
        assert!(none.iter().any(|l| l == "state displays.dirty false"));
        assert!(none.iter().any(|l| l == "state displays.in_flight false"));
        assert!(
            none.iter().any(|l| l == "state displays.position none"),
            "no selection reports `none`, not a coordinate; got {none:?}"
        );

        let head = crate::outputs::Head {
            name: "DP-1".to_string(),
            description: "DP-1".to_string(),
            enabled: true,
            modes: Vec::new(),
            current_mode: None,
            x: 0,
            y: 0,
            scale: 1.0,
            transform: 0,
        };
        m.displays.heads = vec![head];
        m.displays.selected = Some(0);
        crate::pages::displays::state::place(&mut m.displays, 0, (1920, -180));
        let lines = super::state_report_lines(&m);
        assert!(
            lines
                .iter()
                .any(|l| l == "state displays.position 1920 -180")
        );
        assert!(lines.iter().any(|l| l == "state displays.selected 0"));
        assert!(lines.iter().any(|l| l == "state displays.dirty true"));
    }

    #[test]
    fn the_snap_gap_spin_writes_appearance_snap_gap_clamped() {
        let (mut m, _workers) = test_model();
        update(&mut m, Msg::SnapGapChanged(11.5));
        assert_eq!(
            m.model.working.appearance.snap_gap, 12,
            "snap_gap lives on Appearance in the config even though the control is on Behavior"
        );
        update(&mut m, Msg::SnapGapChanged(-1.0));
        assert_eq!(m.model.working.appearance.snap_gap, 0);
    }
}
