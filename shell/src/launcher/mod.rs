//! Pure launcher core: `.desktop` index, fuzzy matcher, pin/tile/recency stores.
//!
//! No Wayland imports here by design — the view renders what this module
//! returns, and every behavior is unit-testable without a compositor.

pub mod menu_store;
pub mod opener;
pub mod provider;
pub mod recent;
pub mod user_dirs;

pub use icedtea_ui::icons::entry::{
    DesktopEntry, Locale, SHOW_IN_ENV, app_dirs as default_dirs, parse_entry, parse_entry_with_id,
    parse_entry_with_id_and_locale,
};
pub use provider::{
    AppsProvider, FileEntry, FilesProvider, ProviderKind, SearchProvider, SearchResult,
    SettingsProvider, default_recent_path, rank_results,
};

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use icedtea_ui::icons::desktop::AppIcon;
use icedtea_ui::icons::entry::{find, scan};

use icedtea_contract::SESSION_CLI_ANSWER;
use icedtea_registry_schema::{TileGroup, default_tile_size};

/// Cap on distinct apps tracked by [`RecencyStore`]; oldest prune first.
pub const MAX_RECENCY_ENTRIES: usize = 200;

/// Half-life-style window for [`RecencyStore::adaptive_score`]: an entry
/// `DECAY_WINDOW` launches old scores about half of a fresh one of the same
/// launch count. Fixed and integer-only so the ordering is deterministic.
pub const DECAY_WINDOW: u64 = 32;

/// Index of visible desktop entries.
#[derive(Debug, Default)]
pub struct DesktopIndex {
    apps: Vec<DesktopEntry>,
}

impl DesktopIndex {
    /// Build an index, keeping only entries visible in [`SHOW_IN_ENV`].
    pub fn from_entries(entries: Vec<DesktopEntry>) -> Self {
        Self {
            apps: entries
                .into_iter()
                .filter(|entry| entry.visible_in(SHOW_IN_ENV))
                .collect(),
        }
    }

    /// The apps under `dirs` that show here, sorted by id for a deterministic
    /// order. [`scan`] says which copy counts of an app that several dirs have.
    pub fn scan(dirs: &[PathBuf]) -> Vec<DesktopEntry> {
        let mut apps = scan(dirs);
        apps.retain(DesktopEntry::shown);
        apps.sort_by(|a, b| a.id.cmp(&b.id));
        apps
    }

    /// Give each app the icon `icon` has for its id, keeping the others'.
    pub fn set_icons(&mut self, icon: impl Fn(&str) -> Option<AppIcon>) {
        for app in &mut self.apps {
            if let Some(image) = icon(&app.id) {
                app.image = Some(image);
            }
        }
    }

    /// Visible entries in index order.
    pub fn apps(&self) -> &[DesktopEntry] {
        &self.apps
    }

    /// Look up one entry by app id.
    pub fn find(&self, id: &str) -> Option<&DesktopEntry> {
        self.apps.iter().find(|entry| entry.id == id)
    }
}

/// Launch-frequency/recency counts: app id → (launch count, last-seen seq).
/// Capped at [`MAX_RECENCY_ENTRIES`] distinct ids; the stalest prune first.
#[derive(Debug, Default)]
pub struct RecencyStore {
    counts: HashMap<String, (u64, u64)>,
    seq: u64,
}

impl RecencyStore {
    /// Record one successful launch of `app_id`, pruning the stalest
    /// (least-recently-recorded) ids past [`MAX_RECENCY_ENTRIES`].
    pub fn record(&mut self, app_id: &str) {
        self.seq = self.seq.saturating_add(1);
        let seen = self.seq;
        let (count, _) = self.counts.get(app_id).copied().unwrap_or((0, 0));
        self.counts
            .insert(app_id.to_string(), (count.saturating_add(1), seen));
        while self.counts.len() > MAX_RECENCY_ENTRIES {
            let Some(stalest) = self
                .counts
                .iter()
                .min_by_key(|(_, (_, seen))| *seen)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            self.counts.remove(&stalest);
        }
    }

    /// Restore persisted `(count, last-seen)` pairs (config seeding).
    /// Later [`RecencyStore::record`] calls keep the restored counts and
    /// continue the sequence past the restored maximum, so ranking order
    /// survives a restart.
    pub fn restore(&mut self, entries: &HashMap<String, (u64, u64)>) {
        for (id, (count, seen)) in entries {
            self.counts.insert(id.clone(), (*count, *seen));
            self.seq = self.seq.max(*seen);
        }
    }

    /// The whole `(count, last-seen)` map: what the launcher's write-back
    /// persists through `Config::save`, and what [`RecencyStore::restore`]
    /// reads back on the next open.
    pub fn snapshot(&self) -> HashMap<String, (u64, u64)> {
        self.counts.clone()
    }

    /// Launch count for `app_id` (0 when never recorded).
    pub fn count(&self, app_id: &str) -> u64 {
        self.counts
            .get(app_id)
            .map(|(count, _)| *count)
            .unwrap_or(0)
    }

    /// Adaptive ordering weight for `app_id`: launch frequency decayed by
    /// staleness, the ordering signal beyond the raw count tiebreak.
    ///
    /// Formula (integer-only, pure, deterministic):
    ///
    /// ```text
    /// age    = seq - last_seen            (saturating)
    /// weight = count * (DECAY_WINDOW + 1) / (DECAY_WINDOW + age)
    /// ```
    ///
    /// A just-used entry scores its count; an entry `DECAY_WINDOW` launches
    /// old scores about half; a never-recorded id scores 0. Frequency raises
    /// the weight, staleness lowers it, so a frequent recent app outranks an
    /// equally-matching stale one.
    pub fn adaptive_score(&self, app_id: &str) -> u64 {
        let Some((count, seen)) = self.counts.get(app_id) else {
            return 0;
        };
        let age = self.seq.saturating_sub(*seen);
        count.saturating_mul(DECAY_WINDOW + 1) / (DECAY_WINDOW + age)
    }

    /// Number of distinct apps currently tracked.
    pub fn len(&self) -> usize {
        self.counts.len()
    }

    /// True when no launch has been recorded.
    pub fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }
}

/// Fuzzy matcher over one index.
///
/// The best of the scores of the name ([`name_score`]), the command ([`command_score`]),
/// the generic name and each keyword ([`keyword_score`]) counts.
/// Ties break on the adaptive recency weight
/// ([`RecencyStore::adaptive_score`]), then case-insensitive name, then id.
#[derive(Debug, Clone, Copy)]
pub struct Matcher<'a> {
    index: &'a DesktopIndex,
    recency: Option<&'a RecencyStore>,
}

impl<'a> Matcher<'a> {
    /// Match against `index` with no recency signal.
    pub fn new(index: &'a DesktopIndex) -> Self {
        Self {
            index,
            recency: None,
        }
    }

    /// Add the recency store used as a ranking tiebreak.
    pub fn with_recency(mut self, recency: &'a RecencyStore) -> Self {
        self.recency = Some(recency);
        self
    }

    /// Ranked matches for `query`. Empty/blank query returns every app in
    /// index order; queries with no match return an empty vec.
    pub fn rank(&self, query: &str) -> Vec<&'a DesktopEntry> {
        let normalized = query.trim().to_lowercase();
        if normalized.is_empty() {
            return self.index.apps.iter().collect();
        }
        let mut scored: Vec<(u32, u64, &DesktopEntry)> = Vec::new();
        for app in &self.index.apps {
            let best = entry_score(app, &normalized);
            if best > 0 {
                let recency = self
                    .recency
                    .map(|store| store.adaptive_score(&app.id))
                    .unwrap_or(0);
                scored.push((best, recency, app));
            }
        }
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(b.1.cmp(&a.1))
                .then(a.2.name.to_lowercase().cmp(&b.2.name.to_lowercase()))
                .then(a.2.id.cmp(&b.2.id))
        });
        scored.into_iter().map(|(_, _, app)| app).collect()
    }
}

/// Which of `scores` one lowercased field has against a lowercased query, for: all of
/// it, its start, the start of a word in it, the middle of one. Else 0.
/// Words break on any non-alphanumeric character.
fn field_score(field: &str, query: &str, scores: [u32; 4]) -> u32 {
    let [exact, start, word, middle] = scores;
    if field == query {
        exact
    } else if field.starts_with(query) {
        start
    } else if field
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| !word.is_empty() && word.starts_with(query))
    {
        word
    } else if field.contains(query) {
        middle
    } else {
        0
    }
}

/// The score of what the menu shows a result as. It counts before what is not shown, but
/// for a query that is all of an app's command, or in the middle of a word.
fn name_score(name: &str, query: &str) -> u32 {
    field_score(name, query, [EXACT, 400, 300, 100])
}

/// The score of a file's name. Unless the query is all of it, an app that has it for a keyword or
/// generic name is what is meant.
fn file_score(name: &str, query: &str) -> u32 {
    field_score(name, query, [EXACT, 240, 220, 100])
}

/// All of a name, or of an app's command.
const EXACT: u32 = 600;

/// The score of an app's keyword or generic name, where a whole word is worth more than the
/// start of a file's name.
fn keyword_score(keyword: &str, query: &str) -> u32 {
    let is_whole = keyword.match_indices(query).any(|(at, _)| {
        let (before, after) = (&keyword[..at], &keyword[at + query.len()..]);
        !before.ends_with(char::is_alphanumeric) && !after.starts_with(char::is_alphanumeric)
    });
    let score = field_score(keyword, query, KEYWORD);
    if is_whole { score.max(245) } else { score }
}

const KEYWORD: [u32; 4] = [250, 200, 200, 50];

/// The score of an app's command: that of a keyword, unless the query is all of it. An
/// argument makes it another command, like that of `thunar --bulk-rename`, and the version
/// in one like `gimp-3.0` does not.
fn command_score(entry: &DesktopEntry, query: &str) -> u32 {
    let program = entry.exec_basename().to_lowercase();
    let has_version = |c: char| c.is_ascii_digit() || c == '.';
    let unversioned = program.trim_end_matches(has_version).strip_suffix('-');
    let is_all = program == query || unversioned == Some(query);
    if is_all && entry.display_exec().split_whitespace().nth(1).is_none() {
        return EXACT;
    }
    field_score(&program, query, KEYWORD)
}

/// Best field score for one entry against a lowercased, non-empty query:
/// the best of the display name, the command, the generic name and the keywords.
/// Shared by [`Matcher`] and the provider seam so app scoring stays one rule.
pub(crate) fn entry_score(entry: &DesktopEntry, normalized: &str) -> u32 {
    let mut best = name_score(&entry.name.to_lowercase(), normalized);
    for keyword in entry.keywords.iter().chain(&entry.generic_name) {
        best = best.max(keyword_score(&keyword.to_lowercase(), normalized));
    }
    best.max(command_score(entry, normalized))
}

/// Rank `query` against `index` with no recency signal.
pub fn rank<'a>(index: &'a DesktopIndex, query: &str) -> Vec<&'a DesktopEntry> {
    Matcher::new(index).rank(query)
}

/// Ordered pinned app-id list.
#[derive(Debug, Default, Clone)]
pub struct PinStore {
    pinned: Vec<String>,
}

impl PinStore {
    /// Pin `app_id`. Already-pinned ids keep their position.
    pub fn pin(&mut self, app_id: &str) {
        if !self.is_pinned(app_id) {
            self.pinned.push(app_id.to_string());
        }
    }

    /// Unpin `app_id`. Unknown ids are a no-op.
    pub fn unpin(&mut self, app_id: &str) {
        self.pinned.retain(|pinned| pinned != app_id);
    }

    /// True when `app_id` is pinned.
    pub fn is_pinned(&self, app_id: &str) -> bool {
        self.pinned.iter().any(|pinned| pinned == app_id)
    }

    /// Pinned ids in pin order.
    pub fn pinned(&self) -> &[String] {
        &self.pinned
    }
}

/// One app pinned to the taskbar, as the bar needs it: the bar has no desktop
/// index of its own.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TaskbarPin {
    /// The desktop file id, which is what launches it.
    pub id: String,
    /// What the app calls itself, for the button's label.
    pub name: String,
    /// The app id its windows report when that is not the desktop file id.
    pub wm_class: Option<String>,
}

impl TaskbarPin {
    /// Whether a window reporting `app_id` belongs to this app.
    pub fn owns(&self, app_id: &str) -> bool {
        self.id.eq_ignore_ascii_case(app_id)
            || self
                .wm_class
                .as_deref()
                .is_some_and(|class| class.eq_ignore_ascii_case(app_id))
    }
}

impl From<&str> for TaskbarPin {
    fn from(id: &str) -> Self {
        Self {
            id: id.to_string(),
            name: id.to_string(),
            wm_class: None,
        }
    }
}

/// Pair each pinned id with its desktop file's `Name` and `StartupWMClass`, reading only
/// the pinned apps' files.
///
/// A pin whose app is gone, or that the compositor would refuse to launch, is
/// left out: its button could not do anything. The saved list keeps it, so the
/// pin is back when the app is.
pub fn resolve_taskbar_pins(ids: &[String], dirs: &[PathBuf]) -> Vec<TaskbarPin> {
    ids.iter()
        .filter_map(|id| {
            let (_, entry) =
                find(id, dirs).filter(|(_, entry)| entry.shown() && entry.launchable())?;
            Some(TaskbarPin {
                id: id.clone(),
                name: entry.name,
                wm_class: entry.wm_class,
            })
        })
        .collect()
}

/// Named tile groups (ordered) with ordered member ids.
///
/// The group shape is `icedtea_registry_schema::TileGroup` (single owner: the config
/// crate persists it, this core operates on it).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct TileStore {
    groups: Vec<TileGroup>,
}

impl TileStore {
    /// Groups in order.
    pub fn groups(&self) -> &[TileGroup] {
        &self.groups
    }

    /// Assign `app_id` to `group`, creating the group at the end when it is
    /// new. Already-assigned ids keep their position.
    pub fn assign(&mut self, group: &str, app_id: &str) {
        if let Some(slot) = self.groups.iter_mut().find(|slot| slot.name == group) {
            if !slot.ids.iter().any(|id| id == app_id) {
                slot.ids.push(app_id.to_string());
            }
            return;
        }
        self.groups.push(TileGroup {
            name: group.to_string(),
            ids: vec![app_id.to_string()],
            size: default_tile_size(),
        });
    }

    /// Restore one persisted group whole (config seeding): replaces any
    /// group of the same name, keeping its stored tile `size`. An app is a tile once, in
    /// the first group that has it.
    pub fn ingest(&mut self, group: &str, ids: &[String], size: u32) {
        let others = self.groups.iter().filter(|slot| slot.name != group);
        let mut members: Vec<String> = Vec::new();
        for id in ids {
            if !members.contains(id) && !others.clone().any(|slot| slot.ids.contains(id)) {
                members.push(id.clone());
            }
        }
        if let Some(slot) = self.groups.iter_mut().find(|slot| slot.name == group) {
            slot.ids = members;
            slot.size = size;
            return;
        }
        self.groups.push(TileGroup {
            name: group.to_string(),
            ids: members,
            size,
        });
    }

    /// Move `source` to beside `target`, in the group of that one: right after it, or right before.
    /// Returns whether the store changed, which it does not for unknown ids, for `source` itself,
    /// or when it is there already.
    ///
    /// A group the move empties is pruned, so a cross-group move never
    /// leaves a ghost group behind. The ordering this writes is exactly
    /// what [`LauncherModel::snapshot`](crate::launcher_view::LauncherModel)
    /// persists through `LauncherConfig::tile_groups`.
    pub fn place(&mut self, source: &str, target: &str, is_after: bool) -> bool {
        if source == target {
            return false;
        }
        let Some((src_group, src_index)) = self.locate(source) else {
            return false;
        };
        let Some((dst_group, dst_index)) = self.locate(target) else {
            return false;
        };
        let mut insert_at = dst_index + usize::from(is_after);
        // Without it, what is after it is one further to the left.
        if src_group == dst_group && src_index < insert_at {
            insert_at -= 1;
        }
        if (src_group, src_index) == (dst_group, insert_at) {
            return false;
        }
        let moved = self.groups[src_group].ids.remove(src_index);
        self.groups[dst_group].ids.insert(insert_at, moved);
        self.groups.retain(|group| !group.ids.is_empty());
        true
    }

    /// Remove `id`'s tile from every group holding it, pruning a group that
    /// leaves empty.
    pub fn remove(&mut self, id: &str) {
        for group in &mut self.groups {
            group.ids.retain(|assigned| assigned != id);
        }
        self.groups.retain(|group| !group.ids.is_empty());
    }

    /// The `(group index, member index)` of `id`, if assigned anywhere.
    fn locate(&self, id: &str) -> Option<(usize, usize)> {
        self.groups
            .iter()
            .enumerate()
            .find_map(|(group, slot)| slot.ids.iter().position(|x| x == id).map(|i| (group, i)))
    }
}

/// The launcher's power/session actions (spec §Layout, bottom row).
///
/// Lives in the pure core so the argv contract is unit-testable without a
/// compositor; the view (`launcher_view`) renders the row and folds the
/// messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    Lock,
    Logout,
    Suspend,
    Reboot,
    PowerOff,
}

/// The session CLI's binary name, as configured in the default power-key
/// bindings and installed by the `session` crate.
const SESSION_CLI_NAME: &str = "icedtea-session";

/// Resolve [`SESSION_CLI_NAME`] to an absolute path once per process.
///
/// The launcher's power actions are privileged (lock/suspend/reboot/poweroff),
/// so they must not run whichever `icedtea-session` happens to be first on a
/// `PATH` that could be shadowed or mutated between load and click. The first
/// executable found is cached in a `OnceLock`; if the binary is genuinely not
/// installed the bare name is kept, so the spawn fails with `NotFound` and the
/// failure surfaces as a launcher status line rather than silently doing
/// nothing.
fn session_cli_program() -> &'static str {
    static RESOLVED: OnceLock<Option<PathBuf>> = OnceLock::new();
    RESOLVED
        .get_or_init(|| resolve_on_path(SESSION_CLI_NAME, std::env::var_os("PATH").as_deref()))
        .as_deref()
        .and_then(Path::to_str)
        .unwrap_or(SESSION_CLI_NAME)
}

/// The first executable named `name` in `path_env` (a `PATH` value), or `None`.
/// Pure over its arguments so the resolution rule is testable without touching
/// the real environment. Empty `PATH` entries (which mean "the current
/// directory") are skipped: a privileged action must not pick up a binary
/// dropped in the launcher's working directory.
fn resolve_on_path(name: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path_env?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

/// Is `path` a regular file with at least one execute bit set? Close enough to
/// `which` for a same-user daemon binary; an unreadable directory or missing
/// file simply means "not here, keep looking".
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// The exact CLI invocation a [`PowerAction`] runs: program plus subcommand.
///
/// Each action calls the A3 `icedtea-session` helper, which forwards to
/// `org.icedtea.Session`, or for `Logout` to the compositor, over the session bus. The program is the absolute
/// path resolved once by [`session_cli_program`] (falling back to the bare
/// name only when the binary is not installed), so a privileged action never
/// depends on the `PATH` in effect at click time.
#[must_use]
pub fn power_argv(action: PowerAction) -> (&'static str, &'static [&'static str]) {
    let args: &[&str] = match action {
        PowerAction::Lock => &["lock"],
        PowerAction::Logout => &["logout"],
        PowerAction::Suspend => &["suspend"],
        PowerAction::Reboot => &["reboot"],
        PowerAction::PowerOff => &["poweroff"],
    };
    (session_cli_program(), args)
}

/// The launcher status line for a failed [`PowerAction`]: it names the
/// action and carries the underlying cause, so a failed session-CLI call is
/// never silent (spec §Spawn+power). Tested as a pure mapping, not via exec.
#[must_use]
pub fn power_error_message(action: PowerAction, detail: &str) -> String {
    let name = power_name(action).to_lowercase();
    format!("Could not {name}: {detail}")
}

/// What the menu calls it, on its button and in its status line.
pub(crate) fn power_name(action: PowerAction) -> &'static str {
    match action {
        PowerAction::Lock => "Lock",
        PowerAction::Logout => "Log out",
        PowerAction::Suspend => "Suspend",
        PowerAction::Reboot => "Restart",
        PowerAction::PowerOff => "Shut down",
    }
}

/// What to say if there was no answer in time: it is not done any more.
#[must_use]
pub fn power_timeout_message(action: PowerAction) -> String {
    let name = power_name(action).to_lowercase();
    format!("No answer to {name}. It was given up")
}

/// What to say if logind has it and does not say, or the daemon has ended with it.
#[must_use]
pub fn power_silent_message(action: PowerAction) -> String {
    let name = power_name(action).to_lowercase();
    format!("No answer to {name}. It may still happen")
}

/// What to say if an earlier one of the same kind still waits, as of a key.
#[must_use]
pub fn power_earlier_message(action: PowerAction) -> String {
    let name = power_name(action);
    format!("{name} was asked for before, and still waits")
}

/// What to say as long as there is no answer.
#[must_use]
pub fn power_waiting_message(action: PowerAction) -> String {
    let name = power_name(action);
    format!("{name}: waiting for the session\u{2026}")
}

/// Run one [`power_argv`] command until it says what it exits with, and why, or does so. It has a
/// limit of its own, but for a lock. What else it says goes where our own log goes.
///
/// It has the user to tell after its answer, and nobody is to wait for that but the thread that
/// runs it. Without such a thread nothing is asked.
///
/// The sibling view calls this instead of spawning directly, so the
/// argv contract ([`power_argv`]) and the execution live together in
/// the unit-testable core.
pub(crate) fn run_power_command(
    program: &str,
    args: &[&str],
) -> std::io::Result<(Option<i32>, String)> {
    let mut command = std::process::Command::new(program);
    command.args(args).stderr(std::process::Stdio::piped());
    let program = program.to_string();
    let (tell, answer) = std::sync::mpsc::channel();
    let mut run = move |tell: &std::sync::mpsc::Sender<_>| {
        let mut child = command.spawn()?;
        let mut said = child.stderr.take().map(std::io::BufReader::new);
        while let Some(answer) = said.as_mut().and_then(pass_on_until_answered) {
            let _ = tell.send(Ok(answer));
        }
        let status = child.wait()?;
        Ok((status.code(), format!("{program} exited with {status}")))
    };
    std::thread::Builder::new()
        .name("launcher-power-run".into())
        .spawn(move || {
            let last = run(&tell);
            let _ = tell.send(last);
        })?;
    answer.recv().map_err(std::io::Error::other)?
}

/// Write what comes from `said` to our own stderr, until there is the
/// [answer](SESSION_CLI_ANSWER) or no more.
fn pass_on_until_answered(said: &mut impl std::io::BufRead) -> Option<(Option<i32>, String)> {
    let mut line = Vec::new();
    while said.read_until(b'\n', &mut line).is_ok_and(|read| read > 0) {
        let text = String::from_utf8_lossy(&line);
        let answer = text.trim_end().strip_prefix(SESSION_CLI_ANSWER);
        let answer = answer.and_then(|answer| answer.split_once(' ').or(Some((answer, ""))));
        if let Some((Ok(code), why)) = answer.map(|(code, why)| (code.parse(), why)) {
            return Some((Some(code), why.to_string()));
        }
        let _ = std::io::stderr().write_all(&line);
        line.clear();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mutation check: have any of them as it is on the button.
    #[test]
    fn an_action_is_in_lower_case_within_a_sentence() {
        let says = [
            power_error_message(PowerAction::PowerOff, "no"),
            power_timeout_message(PowerAction::PowerOff),
            power_silent_message(PowerAction::Logout),
            power_earlier_message(PowerAction::Logout),
        ];
        let wanted = [
            "Could not shut down: no",
            "No answer to shut down. It was given up",
            "No answer to log out. It may still happen",
            "Log out was asked for before, and still waits",
        ];
        assert_eq!(says, wanted);
    }
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn entry(name: &str, id: &str) -> DesktopEntry {
        DesktopEntry {
            id: id.into(),
            name: name.into(),
            generic_name: None,
            exec: id.into(),
            icon: None,
            categories: Vec::new(),
            keywords: Vec::new(),
            nodisplay: false,
            hidden: false,
            only_show_in: Vec::new(),
            not_show_in: Vec::new(),
            wm_class: None,
            terminal: false,
            try_exec: None,
            application: true,
            mime_types: Vec::new(),
            autostart: None,
            image: None,
        }
    }

    fn tmpdir() -> PathBuf {
        let n = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "icedtea-launcher-test-{}-{}",
            std::process::id(),
            n
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_skips_nodisplay_and_honors_onlyshowin() {
        let e = parse_entry("[Desktop Entry]\nName=Foo\nExec=foo\nNoDisplay=true\n").unwrap();
        assert!(e.nodisplay);
        let idx = DesktopIndex::from_entries(vec![e]);
        assert!(idx.apps().is_empty());
    }

    #[test]
    fn rank_prefers_prefix_over_substring() {
        let idx = DesktopIndex::from_entries(vec![
            entry("x Firefox", "firefox"),
            entry("y Fire tools", "firetools"),
        ]);
        assert_eq!(rank(&idx, "fire")[0].name, "x Firefox");
    }

    /// What the menu shows comes before what it does not, the start of a word before any
    /// middle of one, and only then what is used most.
    // Mutation checks: have a keyword count as much as a name; go by the use first.
    #[test]
    fn rank_prefers_the_name_to_the_keywords() {
        let mut bulk = entry("Bulk Rename", "thunar-bulk-rename");
        bulk.keywords = vec!["files".into(), "manager".into()];
        let mut preferences = entry("Thunar Preferences", "thunar-settings");
        preferences.keywords = vec!["settings-manager".into()];
        let idx = DesktopIndex::from_entries(vec![
            bulk,
            preferences,
            entry("Profile editor", "profiles"),
            entry("Thunar File Manager", "thunar"),
            entry("icedtea Settings", "org.icedtea.Settings"),
        ]);
        let mut used = RecencyStore::default();
        for id in ["thunar-bulk-rename", "thunar-settings", "profiles"] {
            used.record(id);
            used.record(id);
        }
        used.record("thunar");
        let rank = |query: &str| -> Vec<&str> {
            let all = Matcher::new(&idx).with_recency(&used).rank(query);
            all.into_iter().map(|app| app.name.as_str()).collect()
        };
        assert_eq!(
            rank("file"),
            ["Thunar File Manager", "Bulk Rename", "Profile editor"]
        );
        assert_eq!(rank("settings"), ["icedtea Settings", "Thunar Preferences"]);
        // All of its command.
        assert_eq!(rank("profiles"), ["Profile editor"]);
    }

    #[test]
    fn parse_reads_all_key_types() {
        let e = parse_entry(
            "[Desktop Entry]\n\
             Name=Terminal\n\
             Exec=gnome-terminal %F\n\
             Icon=terminal\n\
             Categories=System;TerminalEmulator;\n\
             Keywords=shell;prompt;\n",
        )
        .unwrap();
        assert_eq!(e.name, "Terminal");
        assert_eq!(e.exec, "gnome-terminal %F");
        assert_eq!(e.icon.as_deref(), Some("terminal"));
        assert_eq!(e.categories, vec!["System", "TerminalEmulator"]);
        assert_eq!(e.keywords, vec!["shell", "prompt"]);
        assert!(!e.nodisplay);
    }

    #[test]
    fn parse_takes_a_name_from_either_key() {
        let e = parse_entry("[Desktop Entry]\nName[de]=Dateien\nExec=files\n").unwrap();
        assert_eq!(e.name, "Dateien", "for want of a plain one");
        let e = parse_entry("[Desktop Entry]\nName=Files\nExec=files\n").unwrap();
        assert_eq!(e.name, "Files");
    }

    #[test]
    fn parse_exec_field_codes_stripped_for_display_raw_kept() {
        let e =
            parse_entry("[Desktop Entry]\nName=F\nExec=foo %f %F %u %U %i %c %k bar\n").unwrap();
        assert!(e.exec.contains("%f"), "raw Exec keeps field codes");
        assert_eq!(e.display_exec(), "foo bar");
    }

    #[test]
    fn display_exec_unescapes_escaped_percent_after_stripping() {
        // `%%` is an escaped literal percent, not a field code: stripping
        // runs first (no `%x` code here), then `%%` → `%`.
        let e = parse_entry("[Desktop Entry]\nName=F\nExec=foo %%f bar\n").unwrap();
        assert_eq!(e.display_exec(), "foo %f bar");
        let e = parse_entry("[Desktop Entry]\nName=F\nExec=100%% done\n").unwrap();
        assert_eq!(e.display_exec(), "100% done");
    }

    #[test]
    fn display_exec_keeps_a_literal_placeholder_char_verbatim() {
        // The old implementation used U+E000 as an internal `%%` stand-in
        // and rewrote it back afterwards, corrupting input that genuinely
        // contained it. The single-pass push has no stand-in to leak.
        let mut e = entry("F", "f");
        e.exec = "foo\u{e000} %f bar".to_string();
        assert_eq!(e.display_exec(), "foo\u{e000} bar");
    }

    #[test]
    fn display_exec_strips_embedded_codes_and_keeps_unknown_sequences() {
        // Rule: `%x` for a known field code is dropped wherever it occurs;
        // `%%` unescapes after; any other `%x` and a lone `%` stay verbatim.
        let e = parse_entry("[Desktop Entry]\nName=F\nExec=foo%fbar\n").unwrap();
        assert_eq!(e.display_exec(), "foobar");
        let e = parse_entry("[Desktop Entry]\nName=F\nExec=run %d %Q 50% off\n").unwrap();
        assert_eq!(e.display_exec(), "run %d %Q 50% off");
    }

    #[test]
    fn locale_exact_match_wins_over_first_variant() {
        let text = "[Desktop Entry]\nName=Files\nName[fr]=Fichiers\nName[de]=Dateien\nExec=files\n";
        let de = Locale {
            lang: Some("de_DE.UTF-8".into()),
            language: vec![],
        };
        let e = parse_entry_with_id_and_locale("files", text, Some(&de)).unwrap();
        assert_eq!(e.name, "Dateien");
        let fr = Locale {
            lang: None,
            language: vec!["fr".into(), "de".into()],
        };
        let e = parse_entry_with_id_and_locale("files", text, Some(&fr)).unwrap();
        assert_eq!(e.name, "Fichiers", "LANGUAGE order decides");
    }

    #[test]
    fn locale_selection_follows_the_documented_precedence_table() {
        // Rule (desktop-entry): each `$LANGUAGE` entry in order, then the
        // locale of messages (each as its full value, then without the
        // codeset/modifier, then the bare language) → plain `Name` → first
        // `Name[xx]` in file order.
        let text = "[Desktop Entry]\nName=Files\nName[fr]=Fichiers\nName[de]=Dateien\nExec=files\n";
        let plain = "[Desktop Entry]\nName=Files\nExec=files\n";
        let locale = |lang: Option<&str>, language: &[&str]| Locale {
            lang: lang.map(str::to_string),
            language: language.iter().map(|s| s.to_string()).collect(),
        };
        let cases: &[(&str, Option<Locale>, &str, &str)] = &[
            (
                "bare LANG beats a later variant",
                Some(locale(Some("de"), &[])),
                text,
                "Dateien",
            ),
            (
                "full LANG strips codeset/modifier to the bare language",
                Some(locale(Some("de_DE.UTF-8"), &[])),
                text,
                "Dateien",
            ),
            (
                "LANGUAGE order decides when LANG matches nothing",
                Some(locale(Some("es"), &["de", "fr"])),
                text,
                "Dateien",
            ),
            (
                "LANGUAGE is before LANG, and of a country is its language",
                Some(locale(Some("de_DE.UTF-8"), &["fr_CH"])),
                text,
                "Fichiers",
            ),
            (
                "no exact match anywhere falls back to plain Name",
                Some(locale(Some("es"), &[])),
                text,
                "Files",
            ),
            ("no locale falls back to plain Name", None, text, "Files"),
            (
                "an empty plain Name is none: the first variant that says one",
                Some(locale(Some("es"), &[])),
                "[Desktop Entry]\nName[it]=\nName=\nName[fr]=Fichiers\nName[de]=Dateien\nExec=files\n",
                "Fichiers",
            ),
            (
                "no variant at all falls back to plain Name",
                Some(locale(Some("de"), &["fr"])),
                plain,
                "Files",
            ),
        ];
        for (desc, loc, input, expected) in cases {
            let e = parse_entry_with_id_and_locale("files", input, loc.as_ref()).unwrap();
            assert_eq!(e.name, *expected, "{desc}");
        }
    }

    #[test]
    fn parse_returns_none_without_name_or_exec() {
        assert!(parse_entry("[Desktop Entry]\nName=NoExec\n").is_none());
        assert!(parse_entry("[Desktop Entry]\nExec=no-name\n").is_none());
        assert!(parse_entry("[Other]\nName=X\nExec=x\n").is_none());
        assert!(parse_entry("not a desktop file").is_none());
        assert!(parse_entry("").is_none());
    }

    #[test]
    fn parse_ignores_comments_other_groups_and_blank_lines() {
        let e = parse_entry(
            "# comment\n\
             \n\
             [Desktop Entry]\n\
             Name=Foo\n\
             # Name=Wrong\n\
             Exec=foo\n\
             \n\
             [Desktop Action X]\n\
             Name=Shadow\n",
        )
        .unwrap();
        assert_eq!(e.name, "Foo");
        assert_eq!(e.exec, "foo");
    }

    #[test]
    fn showin_lists_gate_visibility() {
        let mut e = entry("G", "g");
        e.only_show_in = vec!["GNOME".into()];
        assert!(!e.visible_in(SHOW_IN_ENV));
        e.only_show_in = vec!["icedtea".into()];
        assert!(e.visible_in(SHOW_IN_ENV));
        e.only_show_in.clear();
        e.not_show_in = vec!["icedtea".into()];
        assert!(!e.visible_in(SHOW_IN_ENV));
        e.not_show_in.clear();
        assert!(e.visible_in(SHOW_IN_ENV));
    }

    #[test]
    fn onlyshowin_file_is_filtered_from_index() {
        let mut e = entry("G", "g");
        e.only_show_in = vec!["GNOME".into()];
        let idx = DesktopIndex::from_entries(vec![e]);
        assert!(idx.apps().is_empty());
    }

    #[test]
    fn scan_reads_desktop_files_and_skips_nodisplay() {
        let dir = tmpdir();
        std::fs::write(
            dir.join("a.desktop"),
            "[Desktop Entry]\nName=App A\nExec=a\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("hidden.desktop"),
            "[Desktop Entry]\nName=Hidden\nExec=h\nNoDisplay=true\n",
        )
        .unwrap();
        std::fs::write(dir.join("junk.txt"), "not a desktop entry\n").unwrap();
        let apps = DesktopIndex::scan(std::slice::from_ref(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "a");
        assert_eq!(apps[0].name, "App A");
    }

    #[test]
    fn scan_dedupes_same_app_id_across_dirs_first_dir_wins() {
        let sys = tmpdir();
        let user = tmpdir();
        std::fs::write(
            sys.join("dup.desktop"),
            "[Desktop Entry]\nName=System Copy\nExec=sys-dup\n",
        )
        .unwrap();
        std::fs::write(
            user.join("dup.desktop"),
            "[Desktop Entry]\nName=User Copy\nExec=user-dup\n",
        )
        .unwrap();
        std::fs::write(
            user.join("only-user.desktop"),
            "[Desktop Entry]\nName=U\nExec=u\n",
        )
        .unwrap();
        let apps = DesktopIndex::scan(&[sys.clone(), user.clone()]);
        std::fs::remove_dir_all(&sys).unwrap();
        std::fs::remove_dir_all(&user).unwrap();
        assert_eq!(apps.len(), 2);
        let dup = apps.iter().find(|e| e.id == "dup").expect("one dup entry");
        assert_eq!(dup.name, "System Copy", "first dir wins");
        assert_eq!(dup.exec, "sys-dup");
    }

    #[test]
    fn scan_missing_dir_yields_empty_without_panicking() {
        let apps = DesktopIndex::scan(&[PathBuf::from("/nonexistent-icedtea-dir")]);
        assert!(apps.is_empty());
    }

    #[test]
    fn rank_empty_query_returns_everything() {
        let idx = DesktopIndex::from_entries(vec![entry("B", "b"), entry("A", "a")]);
        assert_eq!(rank(&idx, "").len(), 2);
        assert_eq!(rank(&idx, "   ").len(), 2);
    }

    #[test]
    fn rank_no_match_returns_empty() {
        let idx = DesktopIndex::from_entries(vec![entry("Firefox", "firefox")]);
        assert!(rank(&idx, "zzzz").is_empty());
    }

    #[test]
    fn rank_matches_keywords_and_exec_basename() {
        let mut pdf = entry("Document Viewer", "evince");
        pdf.keywords = vec!["pdf".into()];
        let idx = DesktopIndex::from_entries(vec![pdf, entry("Music", "music")]);
        assert_eq!(rank(&idx, "pdf")[0].id, "evince");
        assert_eq!(rank(&idx, "evin")[0].id, "evince");
    }

    #[test]
    fn rank_recency_breaks_score_ties() {
        let idx = DesktopIndex::from_entries(vec![
            entry("Fire Alpha", "fire-alpha"),
            entry("Fire Beta", "fire-beta"),
        ]);
        assert_eq!(rank(&idx, "fire")[0].id, "fire-alpha");
        let mut rec = RecencyStore::default();
        rec.record("fire-beta");
        let m = Matcher::new(&idx).with_recency(&rec);
        assert_eq!(m.rank("fire")[0].id, "fire-beta");
    }

    #[test]
    fn pin_store_pins_unpins_in_order() {
        let mut pins = PinStore::default();
        pins.pin("b");
        pins.pin("a");
        pins.pin("a");
        assert!(pins.is_pinned("a"));
        assert_eq!(pins.pinned(), &["b".to_string(), "a".to_string()]);
        pins.unpin("b");
        assert!(!pins.is_pinned("b"));
        assert_eq!(pins.pinned(), &["a".to_string()]);
        pins.unpin("missing");
        assert_eq!(pins.pinned(), &["a".to_string()]);
    }

    #[test]
    fn tile_store_assigns_groups_in_order() {
        let mut tiles = TileStore::default();
        tiles.assign("Web", "firefox");
        tiles.assign("Web", "firefox");
        tiles.assign("Media", "music");
        let groups = tiles.groups();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].name, "Web");
        assert_eq!(groups[0].ids, vec!["firefox".to_string()]);
        assert_eq!(groups[1].name, "Media");
    }

    #[test]
    fn tile_store_assign_uses_default_size() {
        let mut tiles = TileStore::default();
        tiles.assign("Web", "firefox");
        assert_eq!(tiles.groups().len(), 1);
        assert_eq!(tiles.groups()[0].size, default_tile_size());
    }

    #[test]
    fn tile_store_ingest_restores_a_group_with_its_size() {
        let mut tiles = TileStore::default();
        tiles.ingest("Web", &["firefox".to_string(), "epiphany".to_string()], 2);
        let groups = tiles.groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "Web");
        assert_eq!(
            groups[0].ids,
            vec!["firefox".to_string(), "epiphany".to_string()]
        );
        assert_eq!(groups[0].size, 2);
    }

    #[test]
    fn tile_store_ingest_replaces_an_existing_group() {
        let mut tiles = TileStore::default();
        tiles.assign("Web", "firefox");
        tiles.ingest("Web", &["epiphany".to_string()], 3);
        let groups = tiles.groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].ids, vec!["epiphany".to_string()]);
        assert_eq!(groups[0].size, 3);
    }

    #[test]
    fn tile_store_place_moves_within_a_group() {
        let mut tiles = TileStore::default();
        tiles.ingest(
            "Web",
            &["a".to_string(), "b".to_string(), "c".to_string()],
            1,
        );
        assert!(tiles.place("c", "a", false));
        assert_eq!(
            tiles.groups()[0].ids,
            vec!["c".to_string(), "a".to_string(), "b".to_string()]
        );
        assert!(
            !tiles.place("c", "a", false),
            "already immediately before a: a no-op reports no change"
        );
        assert_eq!(
            tiles.groups()[0].ids,
            vec!["c".to_string(), "a".to_string(), "b".to_string()],
            "repeating the move leaves the order unchanged"
        );
    }

    #[test]
    fn tile_store_place_puts_a_tile_after_another() {
        let mut tiles = TileStore::default();
        tiles.ingest("Web", &["a", "b", "c"].map(String::from), 1);
        assert!(tiles.place("a", "b", true));
        assert_eq!(tiles.groups()[0].ids, ["b", "a", "c"]);
        assert!(tiles.place("b", "c", true), "the last place");
        assert_eq!(tiles.groups()[0].ids, ["a", "c", "b"]);
        assert!(!tiles.place("b", "c", true), "it is there");
        assert!(!tiles.place("a", "c", false), "it is there");
        assert_eq!(tiles.groups()[0].ids, ["a", "c", "b"]);
    }

    #[test]
    fn tile_store_place_moves_across_groups_and_prunes_the_emptied_one() {
        let mut tiles = TileStore::default();
        tiles.ingest("Web", &["a".to_string()], 1);
        tiles.ingest("Media", &["b".to_string(), "c".to_string()], 2);
        assert!(tiles.place("a", "c", false));
        assert_eq!(tiles.groups().len(), 1, "the emptied Web group is pruned");
        let media = &tiles.groups()[0];
        assert_eq!(media.name, "Media");
        assert_eq!(
            media.ids,
            vec!["b".to_string(), "a".to_string(), "c".to_string()]
        );
        assert_eq!(media.size, 2, "the destination group keeps its size");
    }

    #[test]
    fn tile_store_place_rejects_unknown_ids_and_self_moves() {
        let mut tiles = TileStore::default();
        tiles.ingest("Web", &["a".to_string(), "b".to_string()], 1);
        assert!(!tiles.place("a", "a", false), "self move");
        assert!(!tiles.place("a", "missing", false), "unknown target");
        assert!(!tiles.place("missing", "a", false), "unknown source");
        assert_eq!(
            tiles.groups()[0].ids,
            vec!["a".to_string(), "b".to_string()],
            "no rejected call mutated the store"
        );
    }

    #[test]
    fn adaptive_score_is_frequency_weighted_and_decays_with_age() {
        let mut rec = RecencyStore::default();
        rec.record("twice");
        rec.record("twice");
        rec.record("once");
        assert_eq!(rec.adaptive_score("twice"), 2, "age 0: weight is the count");
        assert_eq!(rec.adaptive_score("once"), 1);
        assert_eq!(rec.adaptive_score("never"), 0);
        // Age the entries by recording other launches.
        for i in 0..DECAY_WINDOW {
            rec.record(&format!("filler-{i}"));
        }
        let aged_twice = rec.adaptive_score("twice");
        let aged_once = rec.adaptive_score("once");
        assert!(
            aged_twice < 2 && aged_once < 1,
            "staleness must decay the weight: twice={aged_twice} once={aged_once}"
        );
        assert!(
            aged_twice >= aged_once,
            "frequency still leads at equal age: {aged_twice} >= {aged_once}"
        );
    }

    #[test]
    fn adaptive_score_recent_beats_stale_at_equal_count() {
        let mut rec = RecencyStore::default();
        rec.record("stale");
        for i in 0..DECAY_WINDOW {
            rec.record(&format!("filler-{i}"));
        }
        rec.record("recent");
        assert!(
            rec.adaptive_score("recent") > rec.adaptive_score("stale"),
            "equal count, fresher must win: {} > {}",
            rec.adaptive_score("recent"),
            rec.adaptive_score("stale")
        );
    }

    #[test]
    fn matcher_adaptive_ordering_prefers_the_frequent_recent_app() {
        let idx = DesktopIndex::from_entries(vec![
            entry("Fire Alpha", "fire-alpha"),
            entry("Fire Beta", "fire-beta"),
        ]);
        let mut rec = RecencyStore::default();
        rec.record("fire-beta");
        rec.record("fire-beta");
        rec.record("fire-alpha");
        let ranked = Matcher::new(&idx).with_recency(&rec).rank("fire");
        assert_eq!(ranked[0].id, "fire-beta", "two fresh launches outrank one");
    }

    #[test]
    fn adaptive_score_snapshot_round_trips_through_restore() {
        let mut rec = RecencyStore::default();
        rec.record("a");
        rec.record("b");
        rec.record("a");
        let score = rec.adaptive_score("a");
        let mut back = RecencyStore::default();
        back.restore(&rec.snapshot());
        assert_eq!(back.adaptive_score("a"), score);
    }

    #[test]
    fn recency_record_counts_and_caps_at_200() {
        let mut rec = RecencyStore::default();
        rec.record("a");
        rec.record("a");
        assert_eq!(rec.count("a"), 2);
        assert_eq!(rec.count("missing"), 0);
        for i in 0..210 {
            rec.record(&format!("app-{i}"));
        }
        assert_eq!(rec.len(), MAX_RECENCY_ENTRIES);
        assert_eq!(rec.count("a"), 0, "stalest pruned first");
        assert_eq!(rec.count("app-209"), 1);
    }

    #[test]
    fn recency_restore_reloads_persisted_counts() {
        let mut saved = HashMap::new();
        saved.insert("firefox".to_string(), (4u64, 9u64));
        saved.insert("music".to_string(), (1u64, 3u64));
        let mut rec = RecencyStore::default();
        rec.restore(&saved);
        assert_eq!(rec.count("firefox"), 4);
        assert_eq!(rec.count("music"), 1);
        assert_eq!(rec.len(), 2);
        // A fresh record keeps the restored count and bumps it.
        rec.record("firefox");
        assert_eq!(rec.count("firefox"), 5);
    }

    #[test]
    fn power_argv_matches_the_session_cli_contract() {
        for (action, subcommand) in [
            (PowerAction::Lock, "lock"),
            (PowerAction::Logout, "logout"),
            (PowerAction::Suspend, "suspend"),
            (PowerAction::Reboot, "reboot"),
            (PowerAction::PowerOff, "poweroff"),
        ] {
            let (program, args) = power_argv(action);
            assert_eq!(
                args,
                [subcommand].as_slice(),
                "{action:?} forwards to the `icedtea-session {subcommand}` CLI"
            );
            assert!(
                program.ends_with(SESSION_CLI_NAME),
                "{action:?}: program must be the session CLI, got {program:?}"
            );
            assert!(
                program == SESSION_CLI_NAME || program.starts_with('/'),
                "{action:?}: program must be an absolute path when installed, \
                 or the bare name when not, got {program:?}"
            );
        }
    }

    /// The resolution rule: the first executable of the name wins, an
    /// empty `PATH` entry (cwd) is skipped, and a non-executable earlier
    /// candidate does not shadow a later executable one.
    #[test]
    fn resolve_on_path_prefers_the_first_executable() {
        use std::os::unix::fs::PermissionsExt;

        let first = tmpdir();
        let second = tmpdir();
        let no_exec = first.join(SESSION_CLI_NAME);
        std::fs::write(&no_exec, b"not executable").unwrap();
        std::fs::set_permissions(&no_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        let executable = second.join(SESSION_CLI_NAME);
        std::fs::write(&executable, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();

        // The empty middle entry stands for "the current directory" and must
        // be ignored.
        let path_env =
            std::ffi::OsString::from(format!("{}::{}", first.display(), second.display()));
        assert_eq!(
            resolve_on_path(SESSION_CLI_NAME, Some(&path_env)),
            Some(executable)
        );
    }

    #[test]
    fn resolve_on_path_returns_none_when_absent_or_unset() {
        let dir = tmpdir();
        let path_env = dir.into_os_string();
        assert_eq!(resolve_on_path(SESSION_CLI_NAME, Some(&path_env)), None);
        assert_eq!(resolve_on_path(SESSION_CLI_NAME, None), None);
    }

    #[test]
    fn power_error_names_the_action_and_the_cause() {
        for (action, name) in [
            (PowerAction::Lock, "lock"),
            (PowerAction::Logout, "log out"),
            (PowerAction::Suspend, "suspend"),
            (PowerAction::Reboot, "restart"),
            (PowerAction::PowerOff, "shut down"),
        ] {
            let msg = power_error_message(action, "permission denied");
            assert_eq!(msg, format!("Could not {name}: permission denied"));
        }
    }

    #[test]
    fn recency_snapshot_round_trips_through_restore() {
        let mut rec = RecencyStore::default();
        rec.record("a");
        rec.record("b");
        rec.record("a");
        let snap = rec.snapshot();
        assert_eq!(snap.get("a").map(|(count, _)| *count), Some(2));
        assert_eq!(snap.get("b").map(|(count, _)| *count), Some(1));
        // The snapshot feeds `Config::save` and comes back through
        // `restore` with counts and order intact.
        let mut back = RecencyStore::default();
        back.restore(&snap);
        assert_eq!(back.count("a"), 2);
        assert_eq!(back.count("b"), 1);
    }

    #[test]
    fn a_taskbar_pin_owns_windows_by_id_or_startup_wm_class() {
        let dir = tmpdir();
        std::fs::write(
            dir.join("code.desktop"),
            "[Desktop Entry]\nName=Code\nExec=code\nStartupWMClass=code-url\n",
        )
        .unwrap();
        let pins = resolve_taskbar_pins(
            &["code".to_string(), "gone".to_string()],
            std::slice::from_ref(&dir),
        );
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(pins.len(), 1, "an uninstalled app has no button");
        assert_eq!(pins[0].name, "Code", "not its id");
        for app_id in ["code", "Code", "Code-URL"] {
            assert!(pins[0].owns(app_id), "{app_id}");
        }
        assert!(!pins[0].owns("codeblocks"));
    }

    #[test]
    fn an_app_the_compositor_would_refuse_has_no_taskbar_button() {
        let dir = tmpdir();
        let write = |id: &str, extra: &str| {
            std::fs::write(
                dir.join(format!("{id}.desktop")),
                format!("[Desktop Entry]\nName=A\nExec=a\n{extra}"),
            )
            .unwrap();
        };
        write("plain", "TryExec=sh\n");
        write("terminal", "Terminal=true\n");
        write("missing", "TryExec=icedtea-no-such-binary\n");
        write("odd name", "");
        write("odd\nname", "");
        std::os::unix::fs::symlink(dir.join("plain.desktop"), dir.join("link.desktop")).unwrap();
        write("other", "");
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o666);
        std::fs::set_permissions(dir.join("other.desktop"), mode).unwrap();
        std::os::unix::fs::symlink(dir.join("other.desktop"), dir.join("bad.desktop")).unwrap();
        let ids = [
            "plain",
            "terminal",
            "missing",
            "odd name",
            "odd\nname",
            "link",
            "bad",
        ]
        .map(String::from);
        let pins = resolve_taskbar_pins(&ids, std::slice::from_ref(&dir));
        let index = DesktopIndex::from_entries(DesktopIndex::scan(std::slice::from_ref(&dir)));
        let launchable = ids
            .iter()
            .filter(|id| index.find(id).is_some_and(DesktopEntry::launchable))
            .collect::<Vec<_>>();
        std::fs::remove_dir_all(&dir).unwrap();
        let pinned: Vec<&str> = pins.iter().map(|pin| pin.id.as_str()).collect();
        assert_eq!(pinned, ["plain", "terminal", "odd name", "link"]);
        assert_eq!(
            launchable,
            ["plain", "terminal", "odd name", "link"],
            "the index agrees"
        );
    }
}
