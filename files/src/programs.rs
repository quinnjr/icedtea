//! Which program opens a type of file: the user's choice first, in the registry or in the
//! `mimeapps.list` files that other programs write, then what is installed for it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use icedtea_desktop_entry::exec::{Exec, INTERPRETERS, Takes};
use icedtea_desktop_entry::{self as entry, DesktopEntry, SHOW_IN_ENV};
use icedtea_registry::{Registry, Value, mime_handlers_path, mime_removed_path};

/// Programs that run what they open, or install it, besides [`INTERPRETERS`].
const RUNNERS: &[&str] = &[
    "wine",
    "proton",
    "protontricks",
    "bottles",
    "mono",
    "dotnet",
    "java",
    "javaw",
    "javaws",
    "jexec",
    "pacman",
    "pamac",
    "octopi",
    "yay",
    "paru",
    "dpkg",
    "apt",
    "gdebi",
    "eddy",
    "rpm",
    "dnf",
    "zypper",
    "snap",
    "discover",
    "plasma-discover",
    "gnome-software",
    "appimagelauncher",
    "wineconsole",
    "msiexec",
    "umu-run",
    "lutris",
    "steam",
    "portproton",
    "cxrun",
    "love",
    // These have another program open it, which nobody was asked about.
    "xdg-open",
    "gio",
    "gvfs-open",
    "kde-open",
    "kioclient",
    "exo-open",
];

/// Terminals. One that is given the file itself runs it, or a shell in it.
const TERMINALS: &[&str] = &[
    "foot",
    "footclient",
    "konsole",
    "kitty",
    "alacritty",
    "xterm",
    "urxvt",
    "rxvt",
    "wezterm",
    "ghostty",
    "gnome-terminal",
    "xfce4-terminal",
    "mate-terminal",
    "ptyxis",
    "kgx",
    "tilix",
    "terminator",
    "terminology",
    "st",
];

/// A program that opens files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    /// Its entry's, by which the compositor starts it.
    pub id: String,
    pub name: String,
    /// It shows a script, and does not run it.
    pub is_editor: bool,
    /// It can run whatever it opens, or install it.
    pub is_runner: bool,
    pub takes: Takes,
}

/// What the registry has for a type.
#[derive(Debug, Default)]
struct Listed {
    /// In the order of the user, or in that of the scan.
    ids: Vec<String>,
    /// The user wants none of these for it.
    removed: Vec<String>,
}

/// The `mimeapps.list` files, the one that counts most first.
#[derive(Debug, Default)]
pub struct MimeApps(Vec<Associations>);

/// What one of them has for each type.
#[derive(Debug, Default)]
struct Associations {
    defaults: BTreeMap<String, Vec<String>>,
    added: BTreeMap<String, Vec<String>>,
    removed: BTreeMap<String, Vec<String>>,
}

impl MimeApps {
    /// Those of this user, with the programs in `app_dirs`.
    #[must_use]
    pub fn of_user(app_dirs: &[PathBuf]) -> Self {
        let system = std::env::var_os("XDG_CONFIG_DIRS").filter(|dirs| !dirs.is_empty());
        let system = system.unwrap_or_else(|| "/etc/xdg".into());
        let system = std::env::split_paths(&system).filter(|dir| dir.is_absolute());
        let dirs = icedtea_registry::config_home().into_iter().chain(system);
        let dirs: Vec<_> = dirs.chain(app_dirs.iter().cloned()).collect();
        Self::read(&dirs)
    }

    fn read(dirs: &[PathBuf]) -> Self {
        let names = [
            format!("{SHOW_IN_ENV}-mimeapps.list"),
            "mimeapps.list".to_owned(),
        ];
        let files = dirs
            .iter()
            .flat_map(|dir| names.iter().map(|name| dir.join(name)));
        let texts = files.filter_map(|path| crate::types::text_of(&path));
        Self(texts.map(|text| Associations::parse(&text)).collect())
    }
}

impl Associations {
    fn parse(text: &str) -> Self {
        let mut all = Self::default();
        let mut section = "";
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                section = line;
                continue;
            }
            let list = match section {
                "[Default Applications]" => &mut all.defaults,
                "[Added Associations]" => &mut all.added,
                "[Removed Associations]" => &mut all.removed,
                _ => continue,
            };
            let Some((of, ids)) = line.split_once('=').filter(|_| !line.starts_with('#')) else {
                continue;
            };
            let ids = ids.split(';');
            let ids = ids.filter_map(|id| id.trim().strip_suffix(".desktop"));
            let list = list.entry(of.trim().to_ascii_lowercase()).or_default();
            list.extend(ids.map(str::to_owned));
        }
        all
    }
}

/// The one that a file of these types opens with, the nearest type first. Nobody scans for the
/// registry so far, so what is installed is looked at here too.
#[must_use]
pub fn default_for(
    types: &[String],
    registry: Option<&Registry>,
    lists: &MimeApps,
    dirs: &[PathBuf],
) -> Option<Program> {
    let mut installed = None;
    types.iter().find_map(|of| {
        let listed = registry.map(|it| listed(it, of)).unwrap_or_default();
        let mut removed = listed.removed;
        let first_of = |ids: &[String], removed: &[String]| {
            let mut ids = ids.iter().filter(|id| !removed.contains(id));
            ids.find_map(|id| program(&entry::find(id, dirs)?.1))
        };
        let has = |list: &BTreeMap<String, Vec<String>>| list.get(of).cloned().unwrap_or_default();
        let chosen = first_of(&listed.ids, &removed).or_else(|| {
            let mut defaults = lists.0.iter().map(|list| has(&list.defaults));
            defaults.find_map(|ids| first_of(&ids, &removed))
        });
        if chosen.is_some() {
            return chosen;
        }
        for list in &lists.0 {
            let added = first_of(&has(&list.added), &removed);
            if added.is_some() {
                return added;
            }
            removed.extend(has(&list.removed));
        }
        let installed = installed.get_or_insert_with(|| claims(dirs));
        let claimed = installed.get(of).into_iter().flatten();
        let mut claimed = claimed.filter(|entry| !removed.contains(&entry.id));
        claimed.find_map(program)
    })
}

fn listed(registry: &Registry, of: &str) -> Listed {
    let get = |path: &str| {
        let value = registry.get_stored(path).inspect_err(|err| {
            tracing::warn!(%err, of, "cannot read which programs the user has for this type");
        });
        value.ok().flatten()
    };
    let ids = match get(&mime_handlers_path(of)) {
        Some(Value::RecordList(rows)) => rows
            .into_iter()
            .filter_map(|mut row| match row.remove("id") {
                Some(Value::Str(id)) => Some(id),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let removed = match get(&mime_removed_path(of)) {
        Some(Value::StrList(ids)) => ids,
        _ => Vec::new(),
    };
    Listed { ids, removed }
}

/// What is installed for each type, by id, as the registry's scan has it.
fn claims(dirs: &[PathBuf]) -> BTreeMap<String, Vec<DesktopEntry>> {
    let mut all = entry::scan(dirs);
    all.sort_by(|a, b| a.id.cmp(&b.id));
    let mut claims = BTreeMap::<_, Vec<_>>::new();
    for entry in all {
        for of in &entry.mime_types {
            let claimed = claims.entry(of.trim().to_ascii_lowercase()).or_default();
            claimed.push(entry.clone());
        }
    }
    claims
}

/// `entry` as one to open files with, if the compositor will start it.
fn program(entry: &DesktopEntry) -> Option<Program> {
    if !entry.opens_files() {
        return None;
    }
    let has = |wanted: &[&str]| {
        let mut categories = entry.categories.iter();
        categories.any(|category| wanted.contains(&&**category))
    };
    Some(Program {
        id: entry.id.clone(),
        name: crate::names::short(entry.name.as_ref()),
        is_editor: has(&["TextEditor", "IDE"]),
        is_runner: has(&["PackageManager"]) || runs(&Exec::parse(&entry.exec)?),
        takes: entry.takes()?,
    })
}

/// Whether one of the programs in `exec` runs what it is given, or may do so. It need not be the first: `env
/// WINEPREFIX=… wine start /unix %f`.
fn runs(exec: &Exec) -> bool {
    let names = exec.names();
    let is_there = |name: &str| names.iter().any(|known| known == name);
    if exec.may_be_program() || (is_there("flatpak") && !is_there("run")) {
        return true;
    }
    let mut known = RUNNERS.iter().chain(INTERPRETERS);
    let has_it = exec.given_to();
    let is_terminal = has_it.iter().any(|name| TERMINALS.contains(&&**name));
    is_terminal || known.any(|name| is_there(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Folders stay with the user's file manager until ours can do all that one does. An entry that
    /// claims them takes them wherever no list of ours says otherwise.
    // Mutation check: have the entry claim `inode/directory`.
    #[test]
    fn our_own_entry_claims_no_files() {
        let entry = include_str!("../data/org.icedtea.Files.desktop");
        assert!(entry.contains("Exec=icedtea-files %U\n"));
        assert!(!entry.contains("MimeType"), "{entry}");
    }

    fn apps() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("a directory");
        for (id, rest) in [
            (
                "a-hidden",
                "Exec=true %f\nNoDisplay=true\nMimeType=image/gif;",
            ),
            ("b-view", "Exec=true %U\nMimeType=image/png;image/jpeg;"),
            ("c-paint", "Exec=true %F\nMimeType=image/png;"),
            ("d-none", "Exec=true\nMimeType=image/bmp;"),
            (
                "e-gone",
                "Exec=true %f\nTryExec=/no/such/program\nMimeType=image/bmp;",
            ),
            (
                "f-edit",
                "Exec=true %f\nCategories=Utility;TextEditor;\nMimeType=text/plain;",
            ),
            ("g-unsafe", "Exec=sh -c \"view %f\"\nMimeType=image/bmp;"),
        ] {
            let text = format!("[Desktop Entry]\nType=Application\nName={id}\n{rest}\n");
            std::fs::write(dir.path().join(format!("{id}.desktop")), text).expect("written");
        }
        dir
    }

    fn registry() -> Registry {
        let store = icedtea_registry::Store::in_memory(icedtea_registry_schema::schema());
        Registry::direct(Arc::new(Mutex::new(store.expect("a store"))))
    }

    fn row(id: &str) -> BTreeMap<String, Value> {
        BTreeMap::from([("id".to_owned(), Value::Str(id.to_owned()))])
    }

    /// The user's own choice comes first, and what was taken away does not come back. One that
    /// cannot be started, or takes no files, is passed over.
    // Mutation checks: go by what is installed alone; leave out `removed`; take the first of all.
    #[test]
    fn the_users_choice_comes_first() {
        let (dir, registry) = (apps(), registry());
        let dirs = [dir.path().to_path_buf()];
        let none = MimeApps::default();
        let of = |types: &[&str]| {
            let types: Vec<_> = types.iter().map(|of| (*of).to_owned()).collect();
            default_for(&types, Some(&registry), &none, &dirs).map(|program| program.id)
        };
        let is = |id: &str| Some(id.to_owned());
        assert_eq!(of(&["image/png"]), is("b-view"));
        assert_eq!(of(&["image/gif"]), is("a-hidden"));
        assert_eq!(of(&["image/bmp"]), None);
        assert_eq!(of(&["image/x-new", "text/plain"]), is("f-edit"));
        let rows = ["not-there", "d-none", "c-paint", "b-view"].map(row);
        let set = |path: String, value| registry.set(&path, &value).expect("set");
        set(
            mime_handlers_path("image/png"),
            Value::RecordList(rows.into()),
        );
        assert_eq!(of(&["image/png"]), is("c-paint"));
        assert_eq!(of(&["image/jpeg", "image/png"]), is("b-view"));
        let both = ["b-view", "c-paint"].map(str::to_owned);
        set(mime_removed_path("image/png"), Value::StrList(both.into()));
        assert_eq!(of(&["image/png"]), None);

        let types = ["text/plain".to_owned()];
        let editor = default_for(&types, None, &none, &dirs).expect("one");
        assert!(editor.is_editor && !editor.is_runner);
        assert_eq!(editor.takes, Takes::One);
    }

    /// The lists that other programs write count after the registry and before what is installed,
    /// each before those that come after it.
    // Mutation checks: read them the other way round; leave out what they remove, or have that
    // count for what comes before it; let them count more than the registry.
    #[test]
    fn the_lists_of_other_programs_count_in_their_order() {
        let (apps, registry) = (apps(), registry());
        let dirs = [apps.path().to_path_buf()];
        let user = tempfile::tempdir().expect("a directory");
        let system = tempfile::tempdir().expect("a directory");
        let write = |dir: &tempfile::TempDir, name: &str, text: &str| {
            std::fs::write(dir.path().join(name), text).expect("written");
        };
        let of = |of: &str| {
            let both = [user.path().to_path_buf(), system.path().to_path_buf()];
            let lists = MimeApps::read(&both);
            default_for(&[of.to_owned()], Some(&registry), &lists, &dirs).map(|it| it.id)
        };
        let is = |id: &str| Some(id.to_owned());
        write(
            &system,
            "mimeapps.list",
            "# text\n[Default Applications]\nimage/png=no-such.desktop;c-paint.desktop;\n\
             [Added Associations]\nimage/tiff=c-paint.desktop\nimage/x-a=c-paint.desktop\n\
             [Other]\nimage/gif=c-paint.desktop\n",
        );
        assert_eq!(of("image/png"), is("c-paint"));
        assert_eq!(of("image/gif"), is("a-hidden"));
        assert_eq!(of("image/tiff"), is("c-paint"));
        write(
            &user,
            "mimeapps.list",
            "[Default Applications]\nimage/png=f-edit.desktop\n\
             [Added Associations]\nimage/x-a=f-edit.desktop\n\
             [Removed Associations]\nimage/tiff=c-paint.desktop;\nimage/jpeg=b-view.desktop\n\
             image/x-a=c-paint.desktop;f-edit.desktop\n",
        );
        assert_eq!(of("image/png"), is("f-edit"));
        assert_eq!(of("image/tiff"), None);
        assert_eq!(of("image/jpeg"), None);
        assert_eq!(of("image/x-a"), is("f-edit"));
        let ours = "[Default Applications]\nimage/png=c-paint.desktop\n";
        write(&user, "icedtea-mimeapps.list", ours);
        assert_eq!(of("image/png"), is("c-paint"));
        let rows = Value::RecordList(vec![row("b-view")]);
        let path = mime_handlers_path("image/png");
        registry.set(&path, &rows).expect("set");
        assert_eq!(of("image/png"), is("b-view"));
    }

    // Mutation checks: look at the first word only; mind the number of a version.
    #[test]
    fn a_program_that_runs_what_it_opens_is_known() {
        let of = |exec: &str| runs(&Exec::parse(exec).expect("a line"));
        for runner in [
            "wine %f",
            "env WINEPREFIX=\"/home/me/.wine\" wine64 start /unix %f",
            "wine-stable %f",
            "/usr/lib/jvm/java-21/bin/java -jar %f",
            "python3.14 %f",
            "sh -c 'exec \"$1\"' _ %f",
            "env -S \"sh -c\" %f",
            "tool --with 'wine start' %f",
            "msiexec /i %f",
            "xdg-open %u",
            "kioclient5 exec %u",
            "foot %f",
            "konsole --workdir %f",
            "flatpak run --command=bash org.x.App %f",
            "flatpak run org.winehq.Wine %f",
            "flatpak run com.usebottles.bottles %u",
            "flatpak install %f",
            "pamac-manager %F",
            "gnome-software --local-filename=%f",
            "sudo -u me %f",
        ] {
            assert!(of(runner), "{runner}");
        }
        for other in [
            "gimp-3.0 %U",
            "flatpak run --branch=stable org.gimp.GIMP @@u %U @@",
            "/usr/bin/code --new-window %F",
            "eog %U",
            "/opt/idea/bin/idea.sh %f",
            "foot -e vim %f",
            "kitty nvim %F",
            "env A=1 eog %U",
            "shotwell %U",
        ] {
            assert!(!of(other), "{other}");
        }
    }
}
