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
//! Hostile input: `Exec` is parsed, never shell-evaluated, and the only MIME
//! source read is the line-based `globs2` text index — there is no XML parser
//! here, so entity-expansion/XXE surface simply does not exist. Every file is
//! size-capped and every malformed entry is skipped with a warning.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

pub use icedtea_desktop_entry::app_dirs;
use icedtea_desktop_entry::{self as entry, DesktopEntry, SHOW_IN_ENV};
use icedtea_registry::{Registry, RegistryError, Value, mime_path, scheme_path};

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScanSummary {
    pub apps: usize,
    pub handler_lists_changed: usize,
    pub autostart: usize,
    /// True when the run wrote nothing at all.
    pub unchanged: bool,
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

/// The value at `path`, if there is one. One that cannot be read is an error, and
/// not none: what is then written would replace it.
fn stored(reg: &Registry, path: &str) -> Result<Option<Value>, RegistryError> {
    match reg.get(path) {
        Ok((value, _)) => Ok(Some(value)),
        Err(RegistryError::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Ingest `.desktop`, autostart, and `globs2` inputs into `reg`. Idempotent: a
/// second run over unchanged inputs writes nothing. It ends at the first thing it
/// cannot read, which stays as it is.
pub fn ingest(
    reg: &Registry,
    app_dirs: &[PathBuf],
    autostart_dirs: &[PathBuf],
) -> Result<ScanSummary, RegistryError> {
    let mut summary = ScanSummary::default();
    let apps = scan_applications(app_dirs);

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
    let mut writes: Vec<(String, Value)> = Vec::new();
    for app in &apps {
        let path = icedtea_registry::app_path(&app.id);
        let desired = app_record(app);
        if stored(reg, &path)?.as_ref() != Some(&desired) {
            writes.push((path, desired));
        }
        for claim in &app.mime_types {
            if let Some(target) = handler_target(claim) {
                claims
                    .entry(target_path(&target))
                    .or_default()
                    .push(app.id.clone());
            }
        }
    }
    // Remove vendor app records whose `.desktop` is gone.
    let present: HashSet<&str> = apps.iter().map(|a| a.id.as_str()).collect();
    for (path, _) in reg.list("/apps", false)? {
        let Some(id) = path.strip_prefix("/apps/") else {
            continue;
        };
        if present.contains(id) {
            continue;
        }
        if let Some(Value::Record(row)) = reg.get_stored(&path)?
            && row_str(&row, "source").as_deref() == Some("vendor")
        {
            writes.push((path, Value::Null));
        }
    }

    // The mime-type index from globs2 (informational; not a handler list).
    let mut glob_writes: Vec<(String, Value)> = Vec::new();
    for (mime, globs) in scan_globs() {
        let path = format!("{}/globs", mime_path(&mime));
        let desired = str_list(&globs);
        if stored(reg, &path)?.as_ref() != Some(&desired) {
            glob_writes.push((path, desired));
        }
    }

    // Handler lists: merge, preserving order and the `removed` suppression.
    for (target, mut claimed) in claims {
        claimed.sort();
        claimed.dedup();
        if merge_handler_list(reg, &target, &claimed)? {
            summary.handler_lists_changed += 1;
        }
    }

    // Autostart.
    let autostart = scan_autostart(autostart_dirs);
    for entry in &autostart {
        let path = format!("/desktop/autostart/{}", entry.id);
        let desired = autostart_record(entry);
        if stored(reg, &path)?.as_ref() != Some(&desired) {
            writes.push((path, desired));
        }
    }
    let present: HashSet<&str> = autostart.iter().map(|a| a.id.as_str()).collect();
    for (path, _) in reg.list("/desktop/autostart", false)? {
        let Some(id) = path.strip_prefix("/desktop/autostart/") else {
            continue;
        };
        if present.contains(id) {
            continue;
        }
        if let Some(Value::Record(row)) = reg.get_stored(&path)?
            && row_str(&row, "source").as_deref() == Some("vendor")
        {
            writes.push((path, Value::Null));
        }
    }

    seed_daemons(reg)?;

    let unchanged =
        writes.is_empty() && glob_writes.is_empty() && summary.handler_lists_changed == 0;
    apply_writes(reg, writes)?;
    apply_writes(reg, glob_writes)?;

    summary.apps = apps.len();
    summary.autostart = autostart.len();
    summary.unchanged = unchanged;
    Ok(summary)
}

/// Write a batch, where a `Value::Null` means "unset this path".
fn apply_writes(reg: &Registry, writes: Vec<(String, Value)>) -> Result<(), RegistryError> {
    let mut sets = Vec::new();
    let mut unsets = Vec::new();
    for (path, value) in writes {
        match value {
            Value::Null => unsets.push(path),
            value => sets.push((path, value)),
        }
    }
    if !sets.is_empty() {
        reg.set_many(&sets)?;
    }
    if !unsets.is_empty() {
        reg.unset_many(&unsets)?;
    }
    Ok(())
}

/// Merge vendor claims into one handler list. Existing entries keep their
/// position and source; a vendor entry no longer claimed (or now `removed`) is
/// dropped; newly claimed ids are appended. Returns whether anything changed.
fn merge_handler_list(
    reg: &Registry,
    target: &str,
    claimed: &[String],
) -> Result<bool, RegistryError> {
    let path = format!("{target}/handlers");
    let removed = match stored(reg, &format!("{target}/removed"))? {
        Some(Value::StrList(list)) => list,
        _ => Vec::new(),
    };
    let existing = match stored(reg, &path)? {
        Some(Value::RecordList(rows)) => rows,
        _ => Vec::new(),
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
        source != "vendor" || (claimed.contains(id) && !removed.contains(id))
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
    let current = Value::RecordList(existing);
    if desired == current {
        return Ok(false);
    }
    reg.set(&path, &desired)?;
    Ok(true)
}

/// Seed the DE's own service registry if a name is absent (never overwrites a
/// user edit).
fn seed_daemons(reg: &Registry) -> Result<(), RegistryError> {
    const DAEMONS: [(&str, &str); 4] = [
        ("clipboard", "org.icedtea.Clipboard"),
        ("notifications", "org.icedtea.Notifications"),
        ("session", "org.icedtea.Session"),
        ("registry", "org.icedtea.Registry"),
    ];
    let mut writes = Vec::new();
    for (name, bus_name) in DAEMONS {
        let path = format!("/desktop/daemons/{name}");
        if reg.get_stored(&path)?.is_none() {
            writes.push((
                path,
                record(&[
                    ("bus_name", Value::Str(bus_name.to_string())),
                    ("enabled", Value::Bool(true)),
                ]),
            ));
        }
    }
    if !writes.is_empty() {
        reg.set_many(&writes)?;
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

    /// Mutation check: take any value that cannot be read for none.
    #[test]
    fn what_cannot_be_read_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (apps, autostart) = (dir.path().join("apps"), dir.path().join("autostart"));
        let body = "[Desktop Entry]\nName=New\nExec=new\nMimeType=text/html;\n";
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
        for failing in own.iter().map(|(path, _)| path.as_str()).chain([
            "/apps",
            "/apps/new",
            "/desktop/mime",
            "/desktop/autostart",
            "/desktop/autostart/new",
        ]) {
            let error = run(failing).expect_err(failing);
            assert!(matches!(error, RegistryError::Unavailable(_)), "{error}");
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
