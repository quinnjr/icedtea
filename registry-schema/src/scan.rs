//! The registration ingestion scanner (design §"Registrations").
//!
//! Reads `.desktop` files, autostart entries, and shared-MIME-info's `globs2`
//! index, and writes normalized records into the registry: `/apps/<id>`,
//! `/desktop/mime/<type>/handlers`, `/desktop/scheme/<scheme>/handlers`,
//! `/desktop/autostart/<id>`, plus the DE's own `/desktop/daemons/<name>` seed.
//!
//! The `.desktop` files are read by [`icedtea_desktop_entry`], as the Start
//! menu and the compositor read them, so the three agree on what an app is and
//! on which of its entries counts. Listed here is what they show and launch,
//! if its `Exec` parses; whether its `TryExec` is installed is not looked at,
//! as that changes without its entry.
//!
//! Three properties are load-bearing and pinned by tests:
//!
//! * **Idempotent** — a second run over unchanged inputs writes nothing (no
//!   `seq` bump).
//! * **A user's default is never reordered** — existing handler entries keep
//!   their position; new vendor claims are appended.
//! * **A removed association is never resurrected** — an id in
//!   `/desktop/mime/<type>/removed` is neither re-added nor kept.
//!
//! A run writes nothing until it knows all it is to write. A stored value that
//! cannot be read is left as it is, with what depends on it, and so is an entry
//! the registry cannot hold: the summary names them, and the rest goes on.
//!
//! Hostile input: `Exec` is parsed, never shell-evaluated, and the only MIME
//! source read is the line-based `globs2` text index — there is no XML parser
//! here, so entity-expansion/XXE surface simply does not exist. Every file is
//! size-capped and every malformed entry is skipped with a warning.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

pub use icedtea_desktop_entry::app_dirs;
use icedtea_desktop_entry::{self as entry, DesktopEntry, SHOW_IN_ENV};
use icedtea_registry::limits::check_value;

use icedtea_registry::{
    Batch, Registry, RegistryError, Value, app_path, autostart_path, mime_path, scheme_path,
    validate_path,
};

/// Largest `globs2` file read, in bytes.
const MAX_FILE_BYTES: u64 = 1 << 20;
/// Largest accepted `Exec` argument list.
const MAX_EXEC_ARGS: usize = 64;
/// Largest accepted individual argument length.
const MAX_ARG_LEN: usize = 4096;

/// One normalized application, as parsed from a `.desktop` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppEntry {
    /// The `.desktop` basename without the extension.
    pub id: String,
    pub name: String,
    pub icon: String,
    pub exec: Vec<String>,
    pub categories: Vec<String>,
    pub mime_types: Vec<String>,
}

/// One autostart entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartEntry {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub exec: Vec<String>,
    pub enabled: bool,
}

/// What one ingest run did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScanSummary {
    pub apps: usize,
    pub handler_lists_changed: usize,
    pub autostart: usize,
    /// True when the run wrote nothing at all.
    pub unchanged: bool,
    /// What was left out, each with the reason.
    pub skipped: Vec<String>,
}

/// The XDG autostart directories, highest priority first.
pub fn default_autostart_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(config_home) = icedtea_registry::config_home() {
        dirs.push(config_home.join("autostart"));
    }
    dirs.push(PathBuf::from("/etc/xdg/autostart"));
    dirs
}

/// The shared-MIME-info `globs2` index files.
fn default_globs_files() -> Vec<PathBuf> {
    let dirs = entry::data_dirs().into_iter();
    dirs.map(|dir| dir.join("mime/globs2")).collect()
}

/// Parse a desktop `Exec` value into argv: whitespace-separated, honoring
/// double quotes and backslash escapes, dropping field codes (`%f`, `%u`, …;
/// `%%` is a literal percent). Returns `None` on unbalanced quotes, an empty
/// command, or an over-long argument — the caller skips the entry.
///
/// This never invokes a shell: the result is an argv the caller execs directly.
pub fn parse_exec(exec: &str) -> Option<Vec<String>> {
    let mut args: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut has_current = false;
    let mut in_quotes = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    has_current = true;
                }
            }
            '"' => {
                in_quotes = !in_quotes;
                has_current = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_current {
                    push_arg(&mut args, &mut current)?;
                    has_current = false;
                }
            }
            '%' => match chars.next() {
                Some('%') => {
                    current.push('%');
                    has_current = true;
                }
                // A field code (`%f`, `%u`, `%i`, …) is dropped entirely.
                Some(_) => {}
                None => {}
            },
            c => {
                current.push(c);
                has_current = true;
            }
        }
    }
    if in_quotes {
        return None;
    }
    if has_current {
        push_arg(&mut args, &mut current)?;
    }
    if args.is_empty() || args.len() > MAX_EXEC_ARGS {
        return None;
    }
    Some(args)
}

fn push_arg(args: &mut Vec<String>, current: &mut String) -> Option<()> {
    if current.len() > MAX_ARG_LEN || current.contains('\0') {
        return None;
    }
    args.push(std::mem::take(current));
    Some(())
}

/// Scan application directories, highest priority first, for the apps this
/// desktop [shows](DesktopEntry::shown). Their names are untranslated.
pub fn scan_applications(dirs: &[PathBuf]) -> Vec<AppEntry> {
    let mut apps = entry::scan_in(dirs, None);
    apps.retain(DesktopEntry::shown);
    apps.sort_by(|a, b| a.id.cmp(&b.id));
    apps.into_iter()
        .filter_map(|app| {
            let Some(exec) = parse_exec(&app.exec) else {
                tracing::debug!(id = %app.id, "skipping an app with an unparsable Exec");
                return None;
            };
            Some(AppEntry {
                id: app.id,
                name: app.name,
                icon: app.icon.unwrap_or_default(),
                exec,
                categories: app.categories,
                mime_types: app.mime_types,
            })
        })
        .collect()
}

/// Scan autostart directories, highest priority first, for the entries that
/// are for this desktop.
pub fn scan_autostart(dirs: &[PathBuf]) -> Vec<AutostartEntry> {
    let mut found = entry::scan_autostart(dirs, None);
    found.retain(|entry| entry.is_for(SHOW_IN_ENV));
    found.sort_by(|a, b| a.id.cmp(&b.id));
    found
        .into_iter()
        .filter_map(|entry| {
            Some(AutostartEntry {
                exec: parse_exec(&entry.exec)?,
                name: entry.name,
                id: entry.id,
                icon: entry.icon.unwrap_or_default(),
                enabled: entry.autostart.unwrap_or(true),
            })
        })
        .collect()
}

/// Parse the `globs2` index (`weight:glob:mime:flags` per line) into
/// `mime -> [glob]`. Malformed lines are skipped; the file is size-capped.
pub fn parse_globs2(text: &str) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // `weight:mime:glob:flags`
        let mut parts = line.splitn(4, ':');
        let (_weight, mime, glob) = match (parts.next(), parts.next(), parts.next()) {
            (Some(w), Some(m), Some(g)) => (w, m, g),
            _ => continue,
        };
        if glob.is_empty() || mime.is_empty() {
            continue;
        }
        map.entry(mime.to_string())
            .or_default()
            .push(glob.to_string());
    }
    map
}

fn scan_globs() -> BTreeMap<String, Vec<String>> {
    let mut merged: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in default_globs_files() {
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for (mime, globs) in parse_globs2(&text) {
            merged.entry(mime).or_default().extend(globs);
        }
    }
    merged
}

/// Where a `.desktop` `MimeType` claim points: a regular MIME handler list, or
/// a URI-scheme handler list for `x-scheme-handler/<scheme>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum HandlerTarget {
    Mime(String),
    Scheme(String),
}

fn handler_target(claim: &str) -> Option<HandlerTarget> {
    let claim = claim.trim();
    if claim.is_empty() {
        return None;
    }
    if let Some(scheme) = claim.strip_prefix("x-scheme-handler/") {
        if scheme.is_empty() {
            return None;
        }
        return Some(HandlerTarget::Scheme(scheme.to_ascii_lowercase()));
    }
    if claim.contains('/') {
        return Some(HandlerTarget::Mime(claim.to_ascii_lowercase()));
    }
    None
}

/// The path a target's `handlers` and `removed` lists are under.
fn target_path(target: &HandlerTarget) -> String {
    match target {
        HandlerTarget::Mime(mime) => mime_path(mime),
        HandlerTarget::Scheme(scheme) => scheme_path(scheme),
    }
}

fn record(fields: &[(&str, Value)]) -> Value {
    let mut row = BTreeMap::new();
    for (key, value) in fields {
        row.insert((*key).to_string(), value.clone());
    }
    Value::Record(row)
}

fn str_list(items: &[String]) -> Value {
    Value::StrList(items.to_vec())
}

fn row_str(row: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    match row.get(key) {
        Some(Value::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

#[cfg(test)]
fn row_str_list(row: &BTreeMap<String, Value>, key: &str) -> Vec<String> {
    match row.get(key) {
        Some(Value::StrList(list)) => list.clone(),
        _ => Vec::new(),
    }
}

fn app_record(app: &AppEntry) -> Value {
    record(&[
        ("name", Value::Str(app.name.clone())),
        ("icon", Value::Str(app.icon.clone())),
        ("exec", str_list(&app.exec)),
        ("categories", str_list(&app.categories)),
        ("mime_types", str_list(&app.mime_types)),
        ("source", Value::Str("vendor".into())),
    ])
}

fn autostart_record(entry: &AutostartEntry) -> Value {
    record(&[
        ("name", Value::Str(entry.name.clone())),
        ("icon", Value::Str(entry.icon.clone())),
        ("exec", str_list(&entry.exec)),
        ("enabled", Value::Bool(entry.enabled)),
        ("source", Value::Str("vendor".into())),
    ])
}

fn handler_record(id: &str, source: &str) -> Value {
    record(&[
        ("id", Value::Str(id.to_string())),
        ("source", Value::Str(source.to_string())),
    ])
}

/// What a run is to write, once it knows all of it.
struct Plan<'a> {
    reg: &'a Registry,
    sets: Vec<(String, Value)>,
    unsets: Vec<String>,
    skipped: Vec<String>,
}

impl Plan<'_> {
    fn skip(&mut self, what: &str, why: impl std::fmt::Display) {
        tracing::warn!(what, %why, "left out of the scan");
        self.skipped.push(format!("{what}: {why}"));
    }

    /// The value at `path`, if there is one. `None` when it cannot be read: then
    /// nothing is to be written there, as that would replace it. That the
    /// registry does not answer is an error.
    fn stored(&mut self, path: &str) -> Result<Option<Option<Value>>, RegistryError> {
        match self.reg.get_stored(path) {
            Ok(value) => Ok(Some(value)),
            Err(RegistryError::Corrupt { path, reason }) => {
                let mut why = format!("unreadable, {reason}; `registry unset {path}` clears it");
                if path.ends_with("/removed") {
                    why += ", and what was removed there comes back";
                }
                self.skip(&path, why);
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// The list at `path`, as `take` has it, or an empty one where there is none.
    /// `None` when what is there is no such list, or cannot be read.
    fn list<T>(
        &mut self,
        path: &str,
        take: impl Fn(Value) -> Option<Vec<T>>,
    ) -> Result<Option<Vec<T>>, RegistryError> {
        let Some(stored) = self.stored(path)? else {
            return Ok(None);
        };
        let Some(value) = stored else {
            return Ok(Some(Vec::new()));
        };
        let tag = value.tag().name();
        let list = take(value);
        if list.is_none() {
            let why = format!("a {tag} where a list belongs; `registry set {path}` to one");
            self.skip(path, why);
        }
        Ok(list)
    }

    /// Whether the registry takes `value` at `path`. One it does not would have it
    /// refuse all the others with it.
    fn fits(&mut self, path: &str, value: &Value) -> bool {
        let refused = validate_path(path).and_then(|()| check_value(value)).err();
        if let Some(error) = &refused {
            self.skip(path, error);
        }
        refused.is_none()
    }

    /// Write `desired`, which [fits](Self::fits), to `path` unless it is there.
    fn set(&mut self, path: String, desired: Value) -> Result<(), RegistryError> {
        if let Some(stored) = self.stored(&path)?
            && stored.as_ref() != Some(&desired)
        {
            self.sets.push((path, desired));
        }
        Ok(())
    }

    /// Remove the vendor records under `root` that are not `present`: their
    /// `.desktop` is gone.
    fn unset_gone(&mut self, root: &str, present: &HashSet<String>) -> Result<(), RegistryError> {
        for (path, _) in self.reg.list(root, false)? {
            if !present.contains(&path)
                && let Some(Some(Value::Record(row))) = self.stored(&path)?
                && row_str(&row, "source").as_deref() == Some("vendor")
            {
                self.unsets.push(path);
            }
        }
        Ok(())
    }
}

/// Ingest `.desktop`, autostart, and `globs2` inputs into `reg`. Idempotent: a
/// second run over unchanged inputs writes nothing. All is written as one commit, so
/// after an error, which is that the registry does not answer, nothing is.
pub fn ingest(
    reg: &Registry,
    app_dirs: &[PathBuf],
    autostart_dirs: &[PathBuf],
) -> Result<ScanSummary, RegistryError> {
    // What someone else writes meanwhile, such as the user's choice of an app, is
    // not to be replaced by what follows from the value before it.
    for _ in 0..MAX_PLANS {
        let seq = reg.seq()?;
        let (plan, summary) = plan(reg, app_dirs, autostart_dirs)?;
        if summary.unchanged {
            return Ok(summary);
        }
        let batch = Batch {
            set: plan.sets,
            unset: plan.unsets,
            since: Some(seq),
            ..Batch::default()
        };
        match reg.commit(&batch) {
            Ok(_) => return Ok(summary),
            Err(RegistryError::Stale) => {}
            Err(err) => return Err(err),
        }
    }
    Err(RegistryError::Unavailable(
        "it is being changed all the time; scan again later".into(),
    ))
}

/// How often a scan starts over because the registry was changed meanwhile.
const MAX_PLANS: usize = 5;

/// What there is to write for the inputs, given what `reg` holds now.
fn plan<'a>(
    reg: &'a Registry,
    app_dirs: &[PathBuf],
    autostart_dirs: &[PathBuf],
) -> Result<(Plan<'a>, ScanSummary), RegistryError> {
    let mut plan = Plan {
        reg,
        sets: Vec::new(),
        unsets: Vec::new(),
        skipped: Vec::new(),
    };

    // Upsert each app record, and collect mime/scheme claims per handler list.
    let mut claims: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // Also the lists there are that no app claims a place in any more.
    for root in ["/desktop/mime", "/desktop/scheme"] {
        for (path, _) in reg.list(root, true)? {
            if let Some(target) = path.strip_suffix("/handlers") {
                claims.insert(target.to_string(), Vec::new());
            }
        }
    }
    let mut apps = 0;
    let mut present = HashSet::new();
    // These are there, though not as they are now. What is registered of them stays.
    let mut too_big = HashSet::new();
    for app in scan_applications(app_dirs) {
        let path = app_path(&app.id);
        let desired = app_record(&app);
        present.insert(path.clone());
        if !plan.fits(&path, &desired) {
            too_big.insert(app.id);
            continue;
        }
        apps += 1;
        plan.set(path, desired)?;
        for claim in &app.mime_types {
            if let Some(target) = handler_target(claim) {
                claims
                    .entry(target_path(&target))
                    .or_default()
                    .push(app.id.clone());
            }
        }
    }
    plan.unset_gone("/apps", &present)?;

    // Handler lists: merge, preserving order and the `removed` suppression.
    let before = plan.sets.len();
    for (target, mut claimed) in claims {
        claimed.sort();
        claimed.dedup();
        merge_handler_list(&mut plan, &target, &claimed, &too_big)?;
    }
    let handler_lists_changed = plan.sets.len() - before;

    // The mime-type index from globs2 (informational; not a handler list).
    for (mime, globs) in scan_globs() {
        let path = format!("{}/globs", mime_path(&mime));
        let desired = str_list(&globs);
        if plan.fits(&path, &desired) {
            plan.set(path, desired)?;
        }
    }

    // Autostart.
    let mut autostart = 0;
    let mut present = HashSet::new();
    for entry in scan_autostart(autostart_dirs) {
        let path = autostart_path(&entry.id);
        let desired = autostart_record(&entry);
        present.insert(path.clone());
        if plan.fits(&path, &desired) {
            autostart += 1;
            plan.set(path, desired)?;
        }
    }
    plan.unset_gone("/desktop/autostart", &present)?;

    seed_daemons(&mut plan)?;

    let summary = ScanSummary {
        apps,
        handler_lists_changed,
        autostart,
        unchanged: plan.sets.is_empty() && plan.unsets.is_empty(),
        skipped: std::mem::take(&mut plan.skipped),
    };
    Ok((plan, summary))
}

/// Merge vendor claims into one handler list. Existing entries keep their
/// position and source; a vendor entry no longer claimed (or now `removed`) is
/// dropped, unless it is of an app whose claims are not known (`kept`); newly
/// claimed ids are appended.
fn merge_handler_list(
    plan: &mut Plan<'_>,
    target: &str,
    claimed: &[String],
    kept: &HashSet<String>,
) -> Result<(), RegistryError> {
    let path = format!("{target}/handlers");
    // An app's claim can be too long to be one.
    if !plan.fits(&path, &Value::Null) {
        return Ok(());
    }
    let removed = plan.list(&format!("{target}/removed"), |value| match value {
        Value::StrList(list) => Some(list),
        _ => None,
    })?;
    let existing = plan.list(&path, |value| match value {
        Value::RecordList(rows) => Some(rows),
        _ => None,
    })?;
    let (Some(removed), Some(existing)) = (removed, existing) else {
        return Ok(());
    };

    let mut result: Vec<(String, String)> = existing
        .iter()
        .filter_map(|row| {
            let id = row_str(row, "id")?;
            let source = row_str(row, "source").unwrap_or_else(|| "user".to_string());
            Some((id, source))
        })
        .collect();

    result.retain(|(id, source)| {
        let is_claimed = claimed.contains(id) || kept.contains(id);
        source != "vendor" || (is_claimed && !removed.contains(id))
    });
    for id in claimed {
        if removed.contains(id) {
            continue;
        }
        if !result.iter().any(|(existing, _)| existing == id) {
            result.push((id.clone(), "vendor".to_string()));
        }
    }

    let desired = Value::RecordList(
        result
            .iter()
            .map(|(id, source)| {
                let Value::Record(row) = handler_record(id, source) else {
                    unreachable!()
                };
                row
            })
            .collect(),
    );
    if desired != Value::RecordList(existing) && plan.fits(&path, &desired) {
        plan.sets.push((path, desired));
    }
    Ok(())
}

/// Seed the DE's own service registry if a name is absent (never overwrites a
/// user edit).
fn seed_daemons(plan: &mut Plan<'_>) -> Result<(), RegistryError> {
    const DAEMONS: [(&str, &str); 4] = [
        ("clipboard", "org.icedtea.Clipboard"),
        ("notifications", "org.icedtea.Notifications"),
        ("session", "org.icedtea.Session"),
        ("registry", "org.icedtea.Registry"),
    ];
    for (name, bus_name) in DAEMONS {
        let path = format!("/desktop/daemons/{name}");
        if plan.stored(&path)? == Some(None) {
            let row = record(&[
                ("bus_name", Value::Str(bus_name.to_string())),
                ("enabled", Value::Bool(true)),
            ]);
            plan.sets.push((path, row));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use icedtea_registry::{mime_handlers_path, mime_removed_path};
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    fn registry() -> Registry {
        let store = icedtea_registry::Store::in_memory(crate::schema()).expect("store");
        Registry::direct(Arc::new(Mutex::new(store)))
    }

    fn write_desktop(dir: &Path, id: &str, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(format!("{id}.desktop")), body).unwrap();
    }

    #[test]
    fn exec_parsing_quotes_escapes_and_field_codes() {
        assert_eq!(parse_exec("firefox %u"), Some(vec!["firefox".to_string()]));
        assert_eq!(
            parse_exec("sh -c \"echo hi\" %f"),
            Some(vec!["sh".into(), "-c".into(), "echo hi".into()])
        );
        assert_eq!(
            parse_exec("app --path=/a\\ b"),
            Some(vec!["app".into(), "--path=/a b".into()])
        );
        assert_eq!(
            parse_exec("app 100%%"),
            Some(vec!["app".into(), "100%".into()])
        );
        assert_eq!(parse_exec(""), None);
        assert_eq!(parse_exec("\"unbalanced"), None);
    }

    #[test]
    fn handler_targets_split_mime_and_scheme() {
        assert_eq!(
            handler_target("text/html"),
            Some(HandlerTarget::Mime("text/html".into()))
        );
        assert_eq!(
            handler_target("x-scheme-handler/http"),
            Some(HandlerTarget::Scheme("http".into()))
        );
        assert_eq!(handler_target("nonsense"), None);
    }

    #[test]
    fn globs2_parsing_skips_malformed_lines() {
        let text = "50:text/html:*.html\n# comment\nbadline\n60:image/png:image/*\n";
        let map = parse_globs2(text);
        assert_eq!(map.get("text/html"), Some(&vec!["*.html".to_string()]));
        assert_eq!(map.get("image/png"), Some(&vec!["image/*".to_string()]));
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn ingest_is_idempotent_and_writes_handlers() {
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("applications");
        write_desktop(
            &apps,
            "firefox",
            "[Desktop Entry]\nType=Application\nName=Firefox\nExec=firefox %u\nMimeType=text/html;x-scheme-handler/http;\n",
        );
        let reg = registry();

        let first = ingest(&reg, std::slice::from_ref(&apps), &[]).unwrap();
        assert_eq!(first.apps, 1);
        assert!(first.handler_lists_changed >= 1);
        assert!(!first.unchanged);

        let seq_after_first = reg.seq().unwrap();
        let second = ingest(&reg, std::slice::from_ref(&apps), &[]).unwrap();
        assert!(second.unchanged, "second run writes nothing");
        assert_eq!(reg.seq().unwrap(), seq_after_first, "no seq bump");

        // The handler lists are populated.
        let (mime, _) = reg.get(&mime_handlers_path("text/html")).unwrap();
        let Value::RecordList(rows) = mime else {
            panic!("expected a handler list");
        };
        assert_eq!(row_str(&rows[0], "id").as_deref(), Some("firefox"));
        let (scheme, _) = reg
            .get(&icedtea_registry::scheme_handlers_path("http"))
            .unwrap();
        assert!(matches!(scheme, Value::RecordList(rows) if !rows.is_empty()));
    }

    #[test]
    fn a_user_default_is_not_reordered() {
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("applications");
        write_desktop(
            &apps,
            "chromium",
            "[Desktop Entry]\nType=Application\nName=Chromium\nExec=chromium\nMimeType=text/html;\n",
        );
        write_desktop(
            &apps,
            "firefox",
            "[Desktop Entry]\nType=Application\nName=Firefox\nExec=firefox\nMimeType=text/html;\n",
        );
        let reg = registry();
        // The user picked chromium as the default (it sorts after firefox, so a
        // naive sort would move firefox first).
        reg.set(
            &mime_handlers_path("text/html"),
            &Value::RecordList(vec![match handler_record("chromium", "user") {
                Value::Record(r) => r,
                _ => unreachable!(),
            }]),
        )
        .unwrap();

        ingest(&reg, &[apps], &[]).unwrap();

        let (value, _) = reg.get(&mime_handlers_path("text/html")).unwrap();
        let Value::RecordList(rows) = value else {
            panic!("expected a handler list");
        };
        assert_eq!(
            row_str(&rows[0], "id").as_deref(),
            Some("chromium"),
            "the user's default stays first"
        );
        assert_eq!(row_str(&rows[0], "source").as_deref(), Some("user"));
        assert_eq!(row_str(&rows[1], "id").as_deref(), Some("firefox"));
    }

    #[test]
    fn a_removed_association_is_not_resurrected() {
        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("applications");
        write_desktop(
            &apps,
            "firefox",
            "[Desktop Entry]\nType=Application\nName=Firefox\nExec=firefox\nMimeType=text/html;\n",
        );
        let reg = registry();
        reg.set(
            &mime_removed_path("text/html"),
            &Value::StrList(vec!["firefox".into()]),
        )
        .unwrap();

        let firefox_absent = |reg: &Registry| -> bool {
            match reg.get(&mime_handlers_path("text/html")) {
                Ok((Value::RecordList(rows), _)) => rows
                    .iter()
                    .all(|r| row_str(r, "id").as_deref() != Some("firefox")),
                // No handler list at all also means firefox is not present.
                _ => true,
            }
        };

        ingest(&reg, std::slice::from_ref(&apps), &[]).unwrap();
        assert!(
            firefox_absent(&reg),
            "a removed association must not come back"
        );

        // And a second run still does not add it.
        ingest(&reg, std::slice::from_ref(&apps), &[]).unwrap();
        assert!(firefox_absent(&reg), "still suppressed on a re-scan");
    }

    const COMPLETE: &str = "Name=System\nExec=system\n";

    /// What is listed of the app or autostart entry `x`, whose copies are
    /// these, the user's first. `None` is an unreadable one, and one that
    /// starts with `@` a symlink.
    fn listed<T>(copies: &[Option<&str>], scan: impl Fn(&[PathBuf]) -> Vec<T>) -> Option<T> {
        let root = tempfile::tempdir().unwrap();
        let mut dirs = Vec::new();
        for (at, copy) in copies.iter().enumerate() {
            let dir = root.path().join(at.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("x.desktop");
            match copy {
                None => std::fs::create_dir(&file).unwrap(),
                Some(body) => {
                    let (file, body) = match body.strip_prefix('@') {
                        Some(body) => {
                            std::os::unix::fs::symlink(dir.join("target"), &file).unwrap();
                            (dir.join("target"), body)
                        }
                        None => (file, *body),
                    };
                    std::fs::write(file, format!("[Desktop Entry]\n{body}")).unwrap();
                }
            }
            dirs.push(dir);
        }
        let mut found = scan(&dirs);
        assert!(found.len() < 2);
        found.pop()
    }

    /// The first copy that says anything has the last word, also when it says
    /// that the app is not to be seen, or cannot be run.
    // Mutation check: give both kinds of dir the same reason to be off, or
    // leave out `is_for`, and a case fails.
    #[test]
    fn the_first_copy_that_says_anything_counts() {
        for (first, app, autostart) in [
            (Some("Name=User\nExec=user\n"), Some("User"), Some("User")),
            (
                Some("Name[de]=User\nExec = user\n"),
                Some("User"),
                Some("User"),
            ),
            (Some("Name=User\nExec=\"user\n"), None, None),
            (Some("Hidden=true\n"), None, None),
            (Some("Name=User\nExec=user\nHidden=true\n"), None, None),
            (
                Some("Name=User\nExec=user\nHidden=true\nHidden=false\n"),
                None,
                None,
            ),
            (Some("NoDisplay=true\n"), None, Some("System")),
            (
                Some("Name=User\nExec=user\nNoDisplay=true\n"),
                None,
                Some("User"),
            ),
            (
                Some("X-GNOME-Autostart-enabled=false\n"),
                Some("System"),
                None,
            ),
            // These say nothing.
            (None, Some("System"), Some("System")),
            (Some(""), Some("System"), Some("System")),
            (Some("Name=User\n"), Some("System"), Some("System")),
            (Some("@Name=User\nExec=user\n"), Some("User"), Some("User")),
            (Some("Type=Link\nName=User\nExec=user\n"), None, None),
            (
                Some("Name=User\nExec=user\nOnlyShowIn=GNOME;\n"),
                None,
                None,
            ),
            (
                Some("NoDisplay=true\nNotShowIn=icedtea;\nName=User\nExec=user\n"),
                None,
                None,
            ),
        ] {
            let copies = [first, Some(COMPLETE)];
            let found = listed(&copies, scan_applications).map(|app| app.name);
            assert_eq!(found.as_deref(), app, "the app of {first:?}");
            let found = listed(&copies, scan_autostart).map(|entry| entry.name);
            assert_eq!(
                found.as_deref(),
                autostart,
                "the autostart entry of {first:?}"
            );
        }
        // The menu could not list this one.
        assert_eq!(listed(&[Some("Exec=user\n")], scan_applications), None);
    }

    /// A translation is the user's; the registry has the name itself.
    // Mutation check: scan in the process's locale.
    #[test]
    fn an_app_is_registered_with_all_it_says_and_its_untranslated_name() {
        let body = "Name=Files\nName[de]=Dateien\nExec=files --new %U\nIcon=folder\n\
                    Categories=System;Utility;\nMimeType=inode/directory;text/html;\n";
        let words = |words: &[&str]| words.iter().map(|word| word.to_string()).collect();
        assert_eq!(
            listed(&[Some(body)], scan_applications),
            Some(AppEntry {
                id: "x".into(),
                name: "Files".into(),
                icon: "folder".into(),
                exec: words(&["files", "--new"]),
                categories: words(&["System", "Utility"]),
                mime_types: words(&["inode/directory", "text/html"]),
            })
        );
    }

    /// Nor is anything read that is not a file: a pipe would never end.
    // Mutation check: drop the `is_file` test and this hangs.
    #[test]
    fn a_pipe_is_no_entry() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("x.desktop");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        assert_eq!(scan_applications(&[dir.path().to_path_buf()]), []);
    }

    /// Hiding an app takes back what it was registered for, also where it was
    /// the only one, but not what the user registered it for.
    // Mutation check: merge only the lists some app still claims a place in.
    #[test]
    fn a_hidden_app_handles_nothing_any_more() {
        let root = tempfile::tempdir().unwrap();
        let (user, system) = (root.path().join("user"), root.path().join("system"));
        write_desktop(
            &system,
            "viewer",
            "[Desktop Entry]\nName=Viewer\nExec=viewer\nMimeType=image/png;x-scheme-handler/view;\n",
        );
        let reg = registry();
        let gif = mime_handlers_path("image/gif");
        let Value::Record(own) = handler_record("viewer", "user") else {
            unreachable!()
        };
        let own = Value::RecordList(vec![own]);
        reg.set(&gif, &own).unwrap();
        let dirs = [user.clone(), system];
        ingest(&reg, &dirs, &[]).unwrap();
        let png = mime_handlers_path("image/png");
        let view = icedtea_registry::scheme_handlers_path("view");
        let handlers = |path: &str| match reg.get(path).unwrap().0 {
            Value::RecordList(rows) => rows.len(),
            other => panic!("{other:?}"),
        };
        assert_eq!((handlers(&png), handlers(&view)), (1, 1));

        write_desktop(&user, "viewer", "[Desktop Entry]\nHidden=true\n");
        let summary = ingest(&reg, &dirs, &[]).unwrap();
        assert_eq!((summary.apps, summary.handler_lists_changed), (0, 2));
        assert_eq!((handlers(&png), handlers(&view)), (0, 0));
        assert_eq!(reg.get_stored("/apps/viewer").unwrap(), None);
        assert_eq!(reg.get(&gif).unwrap().0, own);
        assert!(ingest(&reg, &dirs, &[]).unwrap().unchanged);
    }

    /// Mutation check: write the handler lists, or anything else, as the scan gets
    /// to them; or take any value that cannot be read for none.
    #[test]
    fn nothing_is_written_when_the_registry_does_not_answer() {
        let dir = tempfile::tempdir().unwrap();
        let (apps, autostart) = (dir.path().join("apps"), dir.path().join("autostart"));
        let body = "[Desktop Entry]\nName=New\nExec=new\nMimeType=text/html;image/png;\n";
        write_desktop(&apps, "new", body);
        write_desktop(&autostart, "new", body);
        let store = icedtea_registry::Store::in_memory(crate::schema()).expect("store");
        let store = Arc::new(Mutex::new(store));
        let reg = Registry::direct(store.clone());
        let handlers = ["mine", "other"].map(|id| match handler_record(id, "user") {
            Value::Record(row) => row,
            _ => unreachable!(),
        });
        let own = [
            (
                mime_handlers_path("text/html"),
                Value::RecordList(handlers.to_vec()),
            ),
            (
                mime_removed_path("text/html"),
                Value::StrList(vec!["new".into()]),
            ),
            (
                "/desktop/daemons/clipboard".into(),
                record(&[("bus_name", Value::Str("custom.Clip".into()))]),
            ),
        ];
        reg.set_many(&own).unwrap();
        let run = |failing: &str| {
            let failing = failing.to_owned();
            let reg = Registry::direct_failing(store.clone(), move |call, path| {
                matches!(call, "get" | "get_stored" | "list") && path == failing
            });
            let dirs = [
                std::slice::from_ref(&apps),
                std::slice::from_ref(&autostart),
            ];
            ingest(&reg, dirs[0], dirs[1])
        };
        let seq = reg.seq().unwrap();
        for failing in own.iter().map(|(path, _)| path.as_str()).chain([
            "/apps",
            "/apps/new",
            "/desktop/mime",
            "/desktop/autostart",
            "/desktop/autostart/new",
        ]) {
            let error = run(failing).expect_err(failing);
            assert!(matches!(error, RegistryError::Unavailable(_)), "{error}");
            assert_eq!(reg.seq().unwrap(), seq, "without {failing}");
            for (path, value) in &own {
                assert_eq!(
                    &reg.get(path).unwrap().0,
                    value,
                    "{path}, without {failing}"
                );
            }
        }
        run("").expect("nothing fails");
        assert_eq!(reg.get(&own[0].0).unwrap().0, own[0].1);
        assert!(run("").unwrap().unchanged);
    }

    /// An update that makes an app's entry one the registry cannot hold leaves it as
    /// it was, with what it is registered for, until it is gone.
    // Mutation check: take one that does not fit for gone, or its claims for given up.
    #[test]
    fn an_app_whose_new_entry_does_not_fit_stays_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let apps = [dir.path().to_path_buf()];
        let body = "[Desktop Entry]\nName=Old\nExec=old\nMimeType=a/b;\n";
        write_desktop(&apps[0], "x", body);
        let reg = registry();
        ingest(&reg, &apps, &[]).unwrap();
        let paths = ["/apps/x".to_string(), mime_handlers_path("a/b")];
        let stored = || paths.clone().map(|path| reg.get_stored(&path).unwrap());
        let before = stored();
        assert!(before.iter().all(Option::is_some), "control");

        let many = "a;".repeat(1 << 18);
        write_desktop(&apps[0], "x", &format!("{body}Categories={many}\n"));
        let summary = ingest(&reg, &apps, &[]).unwrap();
        assert_eq!(summary.skipped.len(), 1, "{:?}", summary.skipped);
        assert_eq!((summary.apps, summary.unchanged), (0, true));
        assert_eq!(stored(), before);

        std::fs::remove_file(apps[0].join("x.desktop")).unwrap();
        ingest(&reg, &apps, &[]).unwrap();
        assert_eq!(stored(), [None, Some(Value::RecordList(Vec::new()))]);
    }

    /// Whatever the user does just before the scan writes, it writes both what is new
    /// and what is gone, or neither.
    // Mutation check: commit without `since`, or in two parts.
    #[test]
    fn a_scan_is_one_commit_on_what_it_has_read() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let entry = |id: &str| {
            let body = format!("[Desktop Entry]\nName={id}\nExec=x\nMimeType=a/b;\n");
            write_desktop(dir.path(), id, &body);
        };
        let apps = [dir.path().to_path_buf()];
        let store = icedtea_registry::Store::in_memory(crate::schema()).expect("store");
        let store = Arc::new(Mutex::new(store));
        let user = Registry::direct(store.clone());
        entry("old");
        ingest(&user, &apps, &[]).unwrap();
        std::fs::remove_file(dir.path().join("old.desktop")).unwrap();
        entry("new");
        let before = user.seq().unwrap();
        let (other, done) = (user.clone(), AtomicBool::new(false));
        let reg = Registry::direct_failing(store, move |call, _| {
            if call == "commit" && !done.swap(true, Ordering::SeqCst) {
                let removed = Value::StrList(vec!["new".into()]);
                other.set(&mime_removed_path("a/b"), &removed).unwrap();
            }
            false
        });
        ingest(&reg, &apps, &[]).unwrap();
        assert_eq!(user.seq().unwrap(), before + 2, "the user's and the scan's");
        assert_eq!(user.get_stored("/apps/old").unwrap(), None);
        assert!(user.get_stored("/apps/new").unwrap().is_some());
        let handlers = user.get(&mime_handlers_path("a/b")).unwrap().0;
        assert_eq!(handlers, Value::RecordList(Vec::new()), "it was removed");
    }

    /// Mutation check: write whatever was committed meanwhile.
    #[test]
    fn a_choice_made_during_a_scan_stays() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let dir = tempfile::tempdir().unwrap();
        write_desktop(
            dir.path(),
            "new",
            "[Desktop Entry]\nName=New\nExec=new\nMimeType=a/b;\n",
        );
        let path = mime_handlers_path("a/b");
        // How often the user changes the list just after the scan has read it.
        let run = |changes: u32| {
            let store = icedtea_registry::Store::in_memory(crate::schema()).expect("store");
            let store = Arc::new(Mutex::new(store));
            let user = Registry::direct(store.clone());
            let choose = |id: &str| {
                let Value::Record(row) = handler_record(id, "user") else {
                    unreachable!()
                };
                Value::RecordList(vec![row])
            };
            user.set(&path, &choose("before")).unwrap();
            let (seen, at) = (AtomicU32::new(0), path.clone());
            let other = user.clone();
            // The scan reads the list and then `/desktop/daemons`.
            let reg = Registry::direct_failing(store, move |call, path| {
                if (call, path) == ("get_stored", "/desktop/daemons/session")
                    && seen.fetch_add(1, Ordering::SeqCst) < changes
                {
                    other.set(&at, &choose("mine")).unwrap();
                }
                false
            });
            let result = ingest(&reg, &[dir.path().to_path_buf()], &[]);
            let Value::RecordList(rows) = user.get(&path).unwrap().0 else {
                panic!("expected a handler list");
            };
            let ids: Vec<_> = rows.iter().filter_map(|row| row_str(row, "id")).collect();
            (result.is_ok(), ids.join(" "))
        };
        assert_eq!(run(0), (true, "before new".into()));
        assert_eq!(run(1), (true, "mine new".into()));
        assert_eq!(run(u32::MAX), (false, "mine".into()), "it gives up");
    }

    /// Mutation check: end the scan at one, take one for none, or do not say so.
    #[test]
    fn an_unreadable_value_is_left_alone_and_the_rest_is_scanned() {
        let dir = tempfile::tempdir().unwrap();
        let (apps, autostart) = (dir.path().join("apps"), dir.path().join("autostart"));
        let body = "[Desktop Entry]\nName=New\nExec=new\nMimeType=a/one;a/two;a/three;\n";
        write_desktop(&apps, "bad", body);
        write_desktop(&apps, "new", body);
        write_desktop(&autostart, "bad", body);
        write_desktop(&autostart, "new", body);
        let store = icedtea_registry::Store::in_memory(crate::schema()).expect("store");
        let wrong = mime_handlers_path("a/three");
        store.set(&wrong, &Value::Str("mine".into())).unwrap();
        // One of no known tag, an empty one, and one that is cut off.
        let broken: [(&str, &[u8]); 6] = [
            ("/apps/bad", &[0xEE, 1]),
            ("/apps/gone", &[]),
            ("/desktop/autostart/bad", &[]),
            ("/desktop/daemons/clipboard", &[0xEE]),
            (
                &mime_handlers_path("a/one"),
                &[Value::RecordList(vec![]).tag().as_u8()],
            ),
            (&mime_removed_path("a/two"), &[0xEE]),
        ];
        for (path, bytes) in broken {
            store.set_raw(path, bytes).unwrap();
        }
        let reg = Registry::direct(Arc::new(Mutex::new(store)));
        for unchanged in [false, true] {
            let dirs = [
                std::slice::from_ref(&apps),
                std::slice::from_ref(&autostart),
            ];
            let summary = ingest(&reg, dirs[0], dirs[1]).unwrap();
            assert_eq!(summary.unchanged, unchanged);
            for (path, _) in broken {
                let error = reg.get_stored(path).expect_err(path);
                assert!(matches!(error, RegistryError::Corrupt { .. }), "{error}");
                let clears = format!("`registry unset {path}` clears it");
                let said = summary.skipped.iter().filter(|line| line.contains(&clears));
                assert_eq!(said.count(), 1, "{path} in {:?}", summary.skipped);
            }
            assert_eq!(summary.skipped.len(), broken.len() + 1);
            // Clearing these two loses what the user chose, so say so or better.
            let said = |what: &str| summary.skipped.iter().any(|line| line.contains(what));
            assert!(said("what was removed there comes back"));
            assert!(said(&format!("`registry set {wrong}`")));
        }
        assert_eq!(reg.get(&wrong).unwrap().0, Value::Str("mine".into()));
        for path in [
            "/apps/new",
            "/desktop/autostart/new",
            "/desktop/daemons/session",
        ] {
            assert!(reg.get(path).is_ok(), "{path}");
        }
        let two = reg.get_stored(&mime_handlers_path("a/two")).unwrap();
        assert_eq!(two, None, "what was removed there is not known");
        // As the scan has it, once cleared.
        reg.unset(broken[4].0).unwrap();
        ingest(&reg, &[apps], &[autostart]).unwrap();
        let Value::RecordList(rows) = reg.get(broken[4].0).unwrap().0 else {
            panic!("expected a handler list");
        };
        assert_eq!(rows.len(), 2);
    }

    /// Mutation check: keep an id as it is in its path, or plan what the registry
    /// does not take.
    #[test]
    fn an_app_of_any_name_is_registered_or_left_out_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (apps, autostart) = (dir.path().join("apps"), dir.path().join("autostart"));
        let long = "x".repeat(200);
        let body = format!("[Desktop Entry]\nName=New\nExec=new\nMimeType=a/b;a/{long};\n");
        for dir in [&apps, &autostart] {
            for id in ["Notepad++", "My App", "\u{e9}", "50%", &long, "plain"] {
                write_desktop(dir, id, &body);
            }
        }
        // Half the size of what is read, but more than a value may have.
        let many = "a;".repeat(1 << 18);
        write_desktop(&apps, "many", &format!("{body}Categories={many}\n"));
        let reg = registry();
        let dirs = [
            std::slice::from_ref(&apps),
            std::slice::from_ref(&autostart),
        ];
        let first = ingest(&reg, dirs[0], dirs[1]).unwrap();
        assert_eq!((first.apps, first.autostart), (5, 5), "{:?}", first.skipped);
        assert_eq!(first.skipped.len(), 4, "{:?}", first.skipped);
        for path in [
            "/apps/plain",
            "/apps/Notepad%2B%2B",
            "/apps/My%20App",
            "/desktop/autostart/My%20App",
        ] {
            assert!(reg.get(path).is_ok(), "{path}");
        }
        let Value::RecordList(rows) = reg.get(&mime_handlers_path("a/b")).unwrap().0 else {
            panic!("expected a handler list");
        };
        let ids: Vec<_> = rows.iter().filter_map(|row| row_str(row, "id")).collect();
        assert_eq!(ids, ["50%", "My App", "Notepad++", "plain", "\u{e9}"]);
        assert!(ingest(&reg, dirs[0], dirs[1]).unwrap().unchanged);
        std::fs::remove_file(apps.join("My App.desktop")).unwrap();
        ingest(&reg, dirs[0], dirs[1]).unwrap();
        assert_eq!(reg.get_stored("/apps/My%20App").unwrap(), None);
    }

    #[test]
    fn autostart_entries_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let autostart = dir.path().join("autostart");
        write_desktop(
            &autostart,
            "foo",
            "[Desktop Entry]\nType=Application\nName=Foo\nExec=foo --start\n",
        );
        let reg = registry();
        ingest(&reg, &[], &[autostart]).unwrap();
        let (value, _) = reg.get("/desktop/autostart/foo").unwrap();
        let Value::Record(row) = value else {
            panic!("expected a record");
        };
        assert_eq!(row_str(&row, "name").as_deref(), Some("Foo"));
        assert_eq!(row_str_list(&row, "exec"), vec!["foo", "--start"]);
        assert_eq!(row.get("enabled"), Some(&Value::Bool(true)));
    }

    #[test]
    fn the_daemon_registry_is_seeded_without_overwriting() {
        let reg = registry();
        // A user edit first.
        reg.set(
            "/desktop/daemons/clipboard",
            &record(&[("bus_name", Value::Str("custom.Clip".into()))]),
        )
        .unwrap();
        ingest(&reg, &[], &[]).unwrap();
        let (value, _) = reg.get("/desktop/daemons/clipboard").unwrap();
        let Value::Record(row) = value else {
            panic!("expected a record");
        };
        assert_eq!(
            row_str(&row, "bus_name").as_deref(),
            Some("custom.Clip"),
            "a user edit is not overwritten"
        );
        assert!(reg.get("/desktop/daemons/registry").is_ok());
    }
}
