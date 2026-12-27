//! The themes there are to choose from, for GTK programs, icons and the pointer.
//!
//! What is in these dirs was made by anybody. Only what a theme of its kind must have makes it
//! one, every file is read up to a limit and only if it is a file, and so many names are looked
//! at and no more. A mount that does not answer still holds up whoever asks: that is for a
//! thread that nobody waits for.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read as _, SeekFrom};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf};

use crate::resource::MAX_PATH;
use crate::theme::{IconEnv, IconTheme, ThemeIndex};

/// The most names looked at in one dir, and the most themes of a kind.
const MAX_NAMES: usize = 4096;
const MAX_THEMES: usize = 256;

/// The longest name of a theme: more than any file system has.
const MAX_NAME: usize = 255;

/// The largest text file read: the sheets of the largest themes are about half of it.
pub(crate) const MAX_TEXT: u64 = 2 << 20;

/// The largest file with a theme's resources that is read: those there are have some 1 MiB.
const MAX_RESOURCE: u64 = 8 << 20;

/// The most sheets that one is made of, as far as its colours are looked for.
const MAX_SHEETS: usize = 16;

/// GTK's own theme, which it has in itself.
pub const OWN_THEME: &str = "Adwaita";
/// What that is called in the dark mode.
const OWN_DARK: &str = "Adwaita-dark";

/// The newest minor version of GTK 3 and 4 that a theme may have a sheet for.
const MAX_MINOR: u32 = 30;

/// What a theme shows of itself in [`Installed::icons`]'s row.
const SAMPLES: [&str; 5] = [
    "folder",
    "user-home",
    "text-x-generic",
    "user-trash",
    "image-x-generic",
];

/// A theme for GTK, by the name of its dir, which is what programs are told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GtkTheme {
    pub name: String,
    /// Whether it is for GTK 3, and for GTK 4.
    pub three: bool,
    pub four: bool,
}

/// A theme for icons or the pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    /// That of its dir.
    pub name: String,
    /// What it calls itself.
    pub title: String,
}

/// All that is installed, each kind by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Installed {
    pub gtk: Vec<GtkTheme>,
    pub icons: Vec<Named>,
    pub cursors: Vec<Named>,
}

/// Where the themes are, best first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThemeDirs {
    pub gtk: Vec<PathBuf>,
    pub icons: Vec<PathBuf>,
    /// Where programs look for the pointer, which are more.
    pub pointers: Vec<PathBuf>,
}

impl ThemeDirs {
    #[must_use]
    pub fn from_env() -> ThemeDirs {
        Self::of(&IconEnv::from_env())
    }

    fn of(env: &IconEnv) -> ThemeDirs {
        let icons = env.roots();
        let gtk = icons.iter().map(|root| match root.file_name() {
            Some(name) if name == ".icons" => root.with_file_name(".themes"),
            _ => root.with_file_name("themes"),
        });
        ThemeDirs {
            gtk: gtk.collect(),
            icons,
            pointers: env.pointer_dirs(),
        }
    }

    /// Everything that is installed.
    #[must_use]
    pub fn scan(&self) -> Installed {
        let mut found = Installed::default();
        for name in names(&self.gtk) {
            // GTK's own is added once below, whether or not there are files of it.
            if name != OWN_THEME
                && found.gtk.len() < MAX_THEMES
                && let Some(theme) = self.gtk_theme(&name)
            {
                found.gtk.push(theme);
            }
        }
        if let Some(own) = self.gtk_theme(OWN_THEME) {
            let is_before = |theme: &GtkTheme| theme.name.to_lowercase() < own.name.to_lowercase();
            let at = found.gtk.partition_point(is_before);
            found.gtk.insert(at, own);
        }
        for name in names(&self.icons) {
            if found.icons.len() < MAX_THEMES
                && let Some(title) = self.icon_theme(&name)
            {
                found.icons.push(Named { name, title });
            }
        }
        for name in names(&self.pointers) {
            if found.cursors.len() < MAX_THEMES
                && let Some(title) = self.cursor_theme(&name)
            {
                found.cursors.push(Named { name, title });
            }
        }
        found
    }

    /// The GTK theme called `name`. GTK's own is there without a file, and goes with the mode: GTK 4
    /// would not have it any other way.
    #[must_use]
    pub fn gtk_theme(&self, name: &str) -> Option<GtkTheme> {
        if name == OWN_THEME {
            let name = name.to_owned();
            let (three, four) = (true, true);
            return Some(GtkTheme { name, three, four });
        }
        if !is_theme_name(name) || name == OWN_DARK {
            return None;
        }
        let theme = GtkTheme {
            name: name.to_owned(),
            three: self.sheet(name, 3).is_some(),
            four: self.sheet(name, 4).is_some(),
        };
        (theme.three || theme.four).then_some(theme)
    }

    /// The sheet that GTK `major` takes for the theme `name`: of the newest version there is one
    /// for.
    fn sheet(&self, name: &str, major: u32) -> Option<PathBuf> {
        let dirs = self.gtk.iter().map(|root| root.join(name));
        dirs.filter(|dir| dir.is_dir()).find_map(|dir| {
            let mut minors = (0..=MAX_MINOR).rev();
            minors.find_map(|minor| {
                let sheet = dir.join(format!("gtk-{major}.{minor}/gtk.css"));
                sheet.is_file().then_some(sheet)
            })
        })
    }

    /// What `name` calls itself, if it is a theme with icons.
    #[must_use]
    pub fn icon_theme(&self, name: &str) -> Option<String> {
        if !is_theme_name(name) || matches!(name, "hicolor" | "default") {
            return None;
        }
        // Whoever draws icons goes by the first there is, be it a theme or not.
        let index = index_in(&self.icons, name)?;
        let index = ThemeIndex::parse(name, &index);
        // GNOME's hides itself, as it is the usual one there. Here it may not be.
        let is_shown = !index.hidden || name == "Adwaita";
        (!index.dirs.is_empty() && is_shown).then(|| title(&index.name, name))
    }

    /// What `name` calls itself, if it is a theme with a pointer.
    #[must_use]
    pub fn cursor_theme(&self, name: &str) -> Option<String> {
        // `default` is what there is without a choice.
        if name == "default" || self.pointer(name).is_none() {
            return None;
        }
        let index = index_in(&self.pointers, name).unwrap_or_default();
        // One of the author's own may call the whole set something else.
        Some(title(&ThemeIndex::parse(name, &index).name, name))
    }

    /// The file with the plain pointer of the theme `name`.
    fn pointer(&self, name: &str) -> Option<PathBuf> {
        if !is_theme_name(name) {
            return None;
        }
        let dirs = self.pointers.iter();
        let dirs = dirs.map(|root| root.join(name).join("cursors"));
        dirs.filter(|dir| dir.is_dir()).find_map(|dir| {
            let mut files = ["left_ptr", "default"]
                .map(|file| dir.join(file))
                .into_iter();
            files.find(|file| file.is_file())
        })
    }

    /// Whether there is a pointer in the theme `name`, and all that would be opened for that can be
    /// read without a wait, in the themes it goes on to as well. libXcursor and wlroots open
    /// everything there is, so a link to a pipe would hold up whoever asks them.
    #[must_use]
    pub fn can_load_pointer(&self, name: &str) -> bool {
        const MAX_PARENTS: usize = 16;
        if self.pointer(name).is_none() {
            return false;
        }
        let mut themes = vec![name.to_owned()];
        let mut at = 0;
        while let Some(theme) = themes.get(at).cloned() {
            at += 1;
            if at > MAX_PARENTS {
                return false;
            }
            for root in &self.pointers {
                let theme = root.join(&theme);
                if !is_ready(&theme.join("index.theme")) || !are_ready(&theme.join("cursors")) {
                    return false;
                }
            }
            let index = index_in(&self.pointers, &theme).unwrap_or_default();
            for parent in ThemeIndex::parse(&theme, &index).inherits {
                if !themes.iter().any(|theme| **theme == *parent) {
                    themes.push(parent.to_string());
                }
            }
        }
        true
    }

    /// The name to tell GTK of for `chosen`: that of its dark one in the dark mode, if there is
    /// one, or `None` if it is not installed.
    #[must_use]
    pub fn in_mode(&self, chosen: &str, dark: bool) -> Option<String> {
        if chosen == OWN_THEME {
            return Some(if dark { OWN_DARK } else { OWN_THEME }.to_owned());
        }
        let theme = self.gtk_theme(chosen)?;
        if dark && is_plain(chosen) {
            let others = names(&self.gtk).into_iter();
            let others = others.filter(|name| is_dark_of(name, chosen));
            let mut others = others.filter_map(|name| self.gtk_theme(&name));
            if let Some(other) = others.find(|other| other.stands_in_for(&theme)) {
                return Some(other.name);
            }
        }
        Some(theme.name)
    }

    /// The colours that the GTK theme `name` is made of, if its sheets say so.
    #[must_use]
    pub fn colours(&self, name: &str) -> Option<Colours> {
        self.gtk_theme(name)?;
        let sheets = [4, 3]
            .into_iter()
            .filter_map(|major| self.sheet(name, major));
        sheets
            .map(|sheet| Sheets::read(&sheet))
            .find_map(|text| Colours::of(&text))
    }

    /// Files with some usual icons of the theme `name`, for one of `size` a side.
    #[must_use]
    pub fn icon_samples(&self, name: &str, size: u32, scale: u32) -> Vec<PathBuf> {
        if self.icon_theme(name).is_none() {
            return Vec::new();
        }
        let mut theme = IconTheme::with_name_and_roots(name, self.icons.clone());
        let files = SAMPLES
            .iter()
            .filter_map(|icon| theme.file_of(icon, size, scale));
        files.collect()
    }

    /// The plain pointer of the theme `name`, in its picture that is nearest to `size`.
    #[must_use]
    pub fn pointer_picture(&self, name: &str, size: u32) -> Option<PointerPicture> {
        PointerPicture::read(&mut open(&self.pointer(name)?)?, size)
    }
}

/// The first `index.theme` there is for `name` in `roots`.
fn index_in(roots: &[PathBuf], name: &str) -> Option<String> {
    let mut files = roots.iter().map(|root| root.join(name).join("index.theme"));
    read_text(&files.find(|file| file.is_file())?)
}

impl GtkTheme {
    /// Whether it is for all the programs that `other` is for.
    fn stands_in_for(&self, other: &GtkTheme) -> bool {
        (self.three || !other.three) && (self.four || !other.four)
    }

    /// The dark one of `themes` that goes with this one, which is not dark itself.
    #[must_use]
    pub fn dark_one<'a>(&self, themes: &'a [GtkTheme]) -> Option<&'a GtkTheme> {
        let mut others = themes.iter();
        let is_it =
            |other: &&GtkTheme| is_dark_of(&other.name, &self.name) && other.stands_in_for(self);
        is_plain(&self.name).then(|| others.find(is_it))?
    }
}

/// The parts of `name` without `mode`, and whether that was one.
fn without<'a>(name: &'a str, mode: &str) -> (Vec<&'a str>, bool) {
    let parts: Vec<&str> = name.split('-').collect();
    let rest = parts.iter().copied();
    let rest: Vec<_> = rest
        .filter(|part| !part.eq_ignore_ascii_case(mode))
        .collect();
    let was = rest.len() < parts.len();
    (rest, was)
}

/// Whether `name` does not say that it is dark.
fn is_plain(name: &str) -> bool {
    !without(name, "dark").1
}

/// Whether `name` is what `light` is called for the dark mode: `Arc-Dark` for `Arc`,
/// `Orchis-Dark-Compact` for `Orchis-Light-Compact`.
fn is_dark_of(name: &str, light: &str) -> bool {
    let (dark, is_dark) = without(name, "dark");
    let (light, _) = without(light, "light");
    is_dark
        && dark.len() == light.len()
        && dark
            .iter()
            .zip(&light)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// Whether `name` can be that of a theme's dir, and be shown.
#[must_use]
pub fn is_theme_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && !name.starts_with('.')
        && !name.contains(['/', '\\'])
        && !name.contains(char::is_control)
}

/// Whether to open `path` takes no wait. What is not there does not.
fn is_ready(path: &Path) -> bool {
    std::fs::metadata(path).map_or(true, |meta| meta.is_file() || meta.is_dir())
}

/// Whether that is so for all that is in `dir`, which is not too much either.
fn are_ready(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return true;
    };
    let mut count = 0;
    entries.flatten().all(|entry| {
        count += 1;
        count <= MAX_NAMES && is_ready(&entry.path())
    })
}

/// The names of what is in any of `dirs`, in the order they are shown in.
fn names(dirs: &[PathBuf]) -> Vec<String> {
    let mut names = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.take(MAX_NAMES).flatten() {
            if let Ok(name) = entry.file_name().into_string()
                && is_theme_name(&name)
            {
                names.insert((name.to_lowercase(), name.clone()), name);
            }
        }
    }
    names.into_values().collect()
}

/// `text`, which a theme says it is called, as one short line, or else `name`.
fn title(text: &str, name: &str) -> String {
    const MAX_TITLE: usize = 60;
    let text = text.chars().map(|c| if c.is_control() { ' ' } else { c });
    let text: String = text.take(MAX_TITLE).collect();
    let text = text.trim();
    if text.is_empty() { name } else { text }.to_owned()
}

/// The file at `path`, if it is one: to open a pipe would wait for whoever writes to it.
fn open(path: &Path) -> Option<File> {
    let mut options = OpenOptions::new();
    options.read(true).custom_flags(libc::O_NONBLOCK);
    let file = options.open(path).ok()?;
    file.metadata()
        .is_ok_and(|meta| meta.is_file())
        .then_some(file)
}

/// The text of the file at `path`, unless it is larger than [`MAX_TEXT`].
pub(crate) fn read_text(path: &Path) -> Option<String> {
    let bytes = read(path, MAX_TEXT)?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The file at `path`, unless it is larger than `most`.
fn read(path: &Path, most: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let file = open(path)?;
    file.take(most + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= most).then_some(bytes)
}

/// A sheet, by where it is.
#[derive(Clone, PartialEq)]
enum Sheet {
    File(PathBuf),
    /// In the theme's `gtk.gresource`.
    Resource(PathBuf),
}

/// A sheet with all that it imports, as many themes are nothing else than an import.
struct Sheets {
    /// The file that GTK has the theme's resources from.
    resource: PathBuf,
    /// That, once it was asked for.
    bytes: Option<Vec<u8>>,
    /// How many more are read, and how much more text.
    left: usize,
    room: usize,
}

impl Sheets {
    fn read(sheet: &Path) -> String {
        let mut sheets = Sheets {
            resource: sheet.with_file_name("gtk.gresource"),
            bytes: None,
            left: MAX_SHEETS,
            room: MAX_TEXT as usize,
        };
        let mut text = String::new();
        sheets.add(&Sheet::File(sheet.to_owned()), &mut text);
        text
    }

    /// Add `sheet` to `text`, after what it imports: what is said last holds.
    fn add(&mut self, sheet: &Sheet, text: &mut String) {
        let Some(left) = self.left.checked_sub(1) else {
            return;
        };
        self.left = left;
        let Some(own) = self.text(sheet) else {
            return;
        };
        self.room -= own.len().min(self.room);
        for import in own.split("@import").skip(1) {
            if self.left == 0 {
                break;
            }
            let import = import.split(';').next().unwrap_or_default();
            if let Some(import) = sheet.import(import) {
                self.add(&import, text);
            }
        }
        text.push_str(&own);
    }

    fn text(&mut self, sheet: &Sheet) -> Option<String> {
        let bytes = match sheet {
            Sheet::File(path) => read(path, self.room as u64)?,
            Sheet::Resource(path) => {
                let resource = &self.resource;
                let bytes = self.bytes.get_or_insert_with(|| {
                    // Without one there is nothing in it.
                    read(resource, MAX_RESOURCE).unwrap_or_default()
                });
                crate::resource::file(bytes, path.to_str()?, self.room)?
            }
        };
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }
}

impl Sheet {
    /// What `import` means in this one: `url("…")` or `"…"`. No path is longer than [`MAX_PATH`].
    fn import(&self, import: &str) -> Option<Sheet> {
        let import = import.trim();
        let url = import.strip_prefix("url(");
        let url = url.map_or(Some(import), |url| url.strip_suffix(')'))?;
        let url = url.trim().trim_matches(['"', '\'']);
        if url.len() > MAX_PATH {
            return None;
        }
        if let Some(path) = url.strip_prefix("resource://") {
            return Some(Sheet::Resource(path.into()));
        }
        if url.is_empty() || url.contains(':') || url.starts_with('/') {
            return None;
        }
        match self {
            Sheet::File(path) => Some(Sheet::File(path.with_file_name(url))),
            Sheet::Resource(path) => {
                // There are no such parts in the names there.
                let mut whole = PathBuf::new();
                for part in path.with_file_name(url).components() {
                    match part {
                        Component::ParentDir => {
                            whole.pop();
                        }
                        Component::CurDir => {}
                        part => whole.push(part),
                    }
                }
                Some(Sheet::Resource(whole))
            }
        }
    }
}

/// The colours of a GTK theme that a small picture of it needs, in red, green and blue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Colours {
    pub background: [u8; 3],
    pub text: [u8; 3],
    pub view: [u8; 3],
    pub accent: [u8; 3],
}

impl Colours {
    /// What `sheet` calls them, as every theme does that goes by Adwaita.
    fn of(sheet: &str) -> Option<Colours> {
        let mut named: BTreeMap<&str, &str> = BTreeMap::new();
        for definition in sheet.split("@define-color").skip(1) {
            let line = definition.split(';').next().unwrap_or_default().trim();
            if let Some((name, value)) = line.split_once(char::is_whitespace) {
                named.insert(name, value.trim());
            }
        }
        let first = |names: &[&str]| {
            names
                .iter()
                .find_map(|name| colour(&named, named.get(name)?, 0))
        };
        Some(Colours {
            background: first(&["theme_bg_color", "window_bg_color"])?,
            text: first(&["theme_fg_color", "window_fg_color"])?,
            view: first(&["theme_base_color", "view_bg_color"])?,
            accent: first(&["theme_selected_bg_color", "accent_bg_color"])?,
        })
    }
}

/// `value`, a colour or the name of another of `named`.
fn colour(named: &BTreeMap<&str, &str>, value: &str, depth: usize) -> Option<[u8; 3]> {
    const MAX_DEPTH: usize = 8;
    if let Some(name) = value.strip_prefix('@') {
        let value = named.get(name).filter(|_| depth < MAX_DEPTH)?;
        return colour(named, value, depth + 1);
    }
    if let Some(hex) = value.strip_prefix('#') {
        let digits = hex.chars().map(|digit| digit.to_digit(16));
        let digits = digits.collect::<Option<Vec<u32>>>()?;
        let pairs: Vec<u32> = match digits.len() {
            3 => digits.iter().map(|digit| digit * 17).collect(),
            6 => digits
                .chunks(2)
                .map(|pair| pair[0] * 16 + pair[1])
                .collect(),
            _ => return None,
        };
        let pairs: Vec<u8> = pairs
            .into_iter()
            .filter_map(|n| n.try_into().ok())
            .collect();
        return pairs.try_into().ok();
    }
    match value {
        "white" => return Some([255; 3]),
        "black" => return Some([0; 3]),
        _ => {}
    }
    let numbers = value.strip_prefix("rgb")?.trim_start_matches('a');
    let numbers = numbers.strip_prefix('(')?.strip_suffix(')')?;
    let mut parts = numbers.split(',').map(|part| part.trim().parse::<u8>());
    let mut next = || parts.next()?.ok();
    Some([next()?, next()?, next()?])
}

/// A pointer: rows of red, green, blue and alpha, not premultiplied.
#[derive(Clone, PartialEq, Eq)]
pub struct PointerPicture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for PointerPicture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PointerPicture({}x{})", self.width, self.height)
    }
}

impl PointerPicture {
    /// The first picture of those that are nearest to `size` in an Xcursor file.
    fn read(file: &mut (impl std::io::Read + std::io::Seek), size: u32) -> Option<PointerPicture> {
        const PICTURE: u32 = 0xfffd_0002;
        /// Of the pictures in a file. Those that move have a few dozen for each size.
        const MAX_ENTRIES: u32 = 4096;
        const MAX_SIDE: u32 = 512;
        let mut bytes = |at: u64, len: usize| {
            let mut read = vec![0; len];
            file.seek(SeekFrom::Start(at)).ok()?;
            file.read_exact(&mut read).ok()?;
            Some(read)
        };
        let words = |bytes: &[u8]| -> Vec<u32> {
            let (words, _) = bytes.as_chunks::<4>();
            words.iter().map(|word| u32::from_le_bytes(*word)).collect()
        };
        let head = bytes(0, 16)?;
        let [_, head_len, _, entries] = words(&head)[..] else {
            return None;
        };
        if !head.starts_with(b"Xcur") || entries > MAX_ENTRIES {
            return None;
        }
        let entries = words(&bytes(head_len.into(), entries as usize * 12)?);
        let (entries, _) = entries.as_chunks::<3>();
        let pictures = entries.iter().filter(|[kind, ..]| *kind == PICTURE);
        let [_, _, at] = pictures.min_by_key(|[_, nominal, _]| nominal.abs_diff(size))?;
        let head = words(&bytes((*at).into(), 24)?);
        let [head_len, kind, _, _, width, height] = head[..] else {
            return None;
        };
        let is_sane = |side: u32| (1..=MAX_SIDE).contains(&side);
        if kind != PICTURE || !is_sane(width) || !is_sane(height) {
            return None;
        }
        let pixels = bytes(
            u64::from(*at) + u64::from(head_len),
            (width * height * 4) as usize,
        )?;
        let straight = |[blue, green, red, alpha]: &[u8; 4]| {
            let of = |channel: u8| {
                let full = u32::from(channel) * 255 / u32::from(*alpha).max(1);
                u8::try_from(full).unwrap_or(u8::MAX)
            };
            [of(*red), of(*green), of(*blue), *alpha]
        };
        Some(PointerPicture {
            width,
            height,
            rgba: pixels
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(straight)
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = "[Icon Theme]\nName=Pretty\nDirectories=16x16/places\n\
                         [16x16/places]\nSize=16\nType=Fixed\n";

    struct Home(tempfile::TempDir);

    impl Home {
        fn new() -> Home {
            Home(tempfile::tempdir().expect("a dir"))
        }

        fn write(&self, path: &str, text: impl AsRef<[u8]>) {
            let path = self.0.path().join(path);
            std::fs::create_dir_all(path.parent().expect("in a dir")).expect("its dir");
            std::fs::write(path, text).expect("a file");
        }

        fn dirs(&self) -> ThemeDirs {
            let at = |dir: &str| self.0.path().join(dir).display().to_string();
            let mut dirs = ThemeDirs::of(&IconEnv {
                home: Some(at("")),
                xdg_data_dirs: Some(format!("{}:{}", at("usr"), at("gone"))),
                ..IconEnv::default()
            });
            // Not those of whoever runs the tests.
            dirs.pointers.retain(|dir| dir.starts_with(self.0.path()));
            dirs
        }
    }

    fn gtk(name: &str, three: bool, four: bool) -> GtkTheme {
        let name = name.to_owned();
        GtkTheme { name, three, four }
    }

    /// The pointers that are listed are those that programs find, which go by the same path.
    // Mutation checks: list those of the icons' roots alone; leave out what the session set; keep
    // a dir with a colon in it; take `~` as it is.
    #[test]
    fn a_pointer_is_one_where_programs_look_for_it() {
        let home = Home::new();
        home.write("usr/icons/Shared/cursors/left_ptr", "");
        home.write(".cursors/Old/cursors/left_ptr", "");
        home.write("a:b/icons/Colon/cursors/left_ptr", "");
        home.write("own/Mine/cursors/left_ptr", "");
        let at = |dir: &str| home.0.path().join(dir).display().to_string();
        let of = |xcursor_path: Option<&str>| {
            let env = IconEnv {
                home: Some(at("")),
                xdg_data_home: Some(at("a:b")),
                xdg_data_dirs: Some(at("usr")),
                xcursor_path: xcursor_path.map(str::to_owned),
                ..IconEnv::default()
            };
            let dirs = ThemeDirs::of(&env);
            assert!(dirs.gtk_theme("Colon").is_none());
            let there = ["Shared", "Old", "Colon", "Mine"];
            let there = there.map(|name| dirs.cursor_theme(name).is_some());
            (env.pointer_path(), there)
        };
        let (path, there) = of(None);
        assert_eq!(there, [true, true, false, false]);
        assert_eq!(path.matches("/usr/share/icons").count(), 1);
        assert!(path.starts_with(&at(".icons")), "{path}");
        let (path, there) = of(Some("~/own"));
        assert_eq!((&*path, there), ("~/own", [false, false, false, true]));
    }

    // Mutation checks: count a dir with no sheet, or one for its keys alone; take GTK 3 for 4;
    // leave out one of the roots; list a theme once for each root it is in; list Adwaita.
    #[test]
    fn only_what_is_a_gtk_theme_is_one() {
        let home = Home::new();
        home.write("usr/themes/Both/gtk-3.0/gtk.css", "");
        home.write(".themes/Both/gtk-4.0/gtk.css", "");
        home.write(".local/share/themes/old/gtk-3.20/gtk.css", "");
        home.write("usr/themes/New/gtk-4.0/gtk.css", "");
        home.write("usr/themes/Emacs/gtk-3.0/gtk-keys.css", "");
        home.write("usr/themes/Metacity/metacity-1/theme.xml", "");
        home.write("usr/themes/Adwaita/gtk-3.0/gtk.css", "");
        home.write("usr/themes/Adwaita-dark/gtk-3.0/gtk.css", "");
        home.write("usr/themes/Two/gtk-2.0/gtkrc", "");
        home.write("usr/themes/file", "");
        std::fs::create_dir_all(home.0.path().join("usr/themes/Dir/gtk-3.0/gtk.css")).expect("dir");
        let found = home.dirs().scan().gtk;
        // GTK's own is there without a file.
        let wanted = [
            gtk("Adwaita", true, true),
            gtk("Both", true, true),
            gtk("New", false, true),
            gtk("old", true, false),
        ];
        assert_eq!(found, wanted);
    }

    // Mutation checks: take the first dir for the pointer's; count a theme that is hidden, has
    // no dirs, or no index; go by the title for the name.
    #[test]
    fn only_what_has_icons_or_a_pointer_is_such_a_theme() {
        let home = Home::new();
        home.write("usr/icons/pretty/index.theme", INDEX);
        home.write(
            "usr/icons/hidden/index.theme",
            INDEX.replace("Name=", "Hidden=true\nName="),
        );
        // As GNOME has it.
        let own = INDEX.replace("Name=Pretty", "Hidden=true\nName=Adwaita");
        home.write("usr/icons/Adwaita/index.theme", own);
        home.write("usr/icons/Adwaita/cursors/left_ptr", "");
        home.write("usr/icons/hicolor/index.theme", INDEX);
        home.write("usr/icons/none/folder.png", "");
        home.write(
            "usr/icons/arrows/index.theme",
            "[Icon Theme]\nName=A\u{7}rrows\n",
        );
        home.write("usr/icons/arrows/cursors/left_ptr", "");
        home.write(".icons/arrows/readme", "");
        home.write(".icons/bare/cursors/default", "");
        home.write(".icons/default/cursors/left_ptr", "");
        let found = home.dirs().scan();
        let of = |themes: &[Named]| -> Vec<(String, String)> {
            let themes = themes.iter().cloned();
            themes.map(|theme| (theme.name, theme.title)).collect()
        };
        let named = |name: &str, title: &str| (name.to_owned(), title.to_owned());
        let own = named("Adwaita", "Adwaita");
        assert_eq!(of(&found.icons), [own.clone(), named("pretty", "Pretty")]);
        let wanted = [own, named("arrows", "A rrows"), named("bare", "bare")];
        assert_eq!(of(&found.cursors), wanted);
    }

    // Mutation checks: take a dark theme that is not there for all that the light one is for;
    // go on from a dark one; take `Arc-Darker` for dark; compare the letters' cases.
    #[test]
    fn a_theme_has_its_dark_one_in_the_dark_mode() {
        let home = Home::new();
        for name in [
            "Arc",
            "Arc-Dark",
            "Arc-Darker",
            "Orchis-Light-Compact",
            "orchis-dark-compact",
            "Lone",
            "Half",
        ] {
            home.write(&format!(".themes/{name}/gtk-3.0/gtk.css"), "");
        }
        home.write(".themes/Half-dark/gtk-4.0/gtk.css", "");
        let dirs = home.dirs();
        for (chosen, dark) in [
            ("Arc", "Arc-Dark"),
            ("Arc-Dark", "Arc-Dark"),
            ("Arc-Darker", "Arc-Darker"),
            ("Orchis-Light-Compact", "orchis-dark-compact"),
            ("Lone", "Lone"),
            ("Half", "Half"),
            ("Adwaita", "Adwaita-dark"),
        ] {
            assert_eq!(dirs.in_mode(chosen, false).as_deref(), Some(chosen));
            assert_eq!(
                dirs.in_mode(chosen, true).as_deref(),
                Some(dark),
                "{chosen}"
            );
            let all = dirs.scan().gtk;
            let of = all
                .iter()
                .find(|theme| theme.name == chosen)
                .expect("it is there");
            if chosen != OWN_THEME {
                let other = of.dark_one(&all).map_or(chosen, |other| &other.name);
                assert_eq!(other, dark, "{chosen}");
            }
        }
        assert_eq!(dirs.in_mode("Gone", true), None);
    }

    /// Nothing that a dir can have in it hangs this, takes long, or gets a name out that is not
    /// one of a theme.
    // Mutation checks: open a pipe as any file; read a file of any size; let a name with a
    // slash or a dot in front through; leave out either limit.
    #[test]
    fn hostile_dirs_do_no_harm() {
        let home = Home::new();
        let root = home.0.path();
        home.write("outside/gtk-3.0/gtk.css", "");
        home.write("outside/index.theme", INDEX);
        home.write("usr/themes/.hidden/gtk-3.0/gtk.css", "");
        home.write("usr/themes/new\nline/gtk-3.0/gtk.css", "");
        home.write("usr/themes/-r/gtk-3.0/gtk.css", "");
        std::os::unix::fs::symlink("Loop", root.join("usr/themes/Loop")).expect("a link");
        std::os::unix::fs::symlink("/dev/zero", root.join("usr/themes/Zero")).expect("a link");
        home.write("usr/icons/pipe/folder.png", "");
        let pipe = std::ffi::CString::new(
            root.join("usr/icons/pipe/index.theme")
                .display()
                .to_string(),
        );
        // SAFETY: the path is a string that ends, and outlives the call.
        assert_eq!(
            unsafe { libc::mkfifo(pipe.expect("no nul").as_ptr(), 0o600) },
            0
        );
        home.write("usr/icons/huge/index.theme", INDEX);
        let huge = OpenOptions::new()
            .write(true)
            .open(root.join("usr/icons/huge/index.theme"));
        huge.expect("a file")
            .set_len(1 << 40)
            .expect("it is sparse");
        home.write(
            "usr/icons/broken/index.theme",
            [0xff, b'[', 0, b'\n', b'=', b']'],
        );
        for i in 0..MAX_THEMES + 20 {
            home.write(&format!(".icons/many{i}/index.theme"), INDEX);
        }
        let dirs = home.dirs();
        let found = dirs.scan();
        assert_eq!(
            found.gtk,
            [gtk("-r", true, false), gtk("Adwaita", true, true)]
        );
        assert_eq!(found.icons.len(), MAX_THEMES);
        assert!(
            found
                .icons
                .iter()
                .all(|theme| theme.name.starts_with("many"))
        );
        assert_eq!(
            open(&root.join("usr/icons/pipe/index.theme")).map(drop),
            None
        );
        assert_eq!(read_text(&root.join("usr/icons/huge/index.theme")), None);
        for name in [
            "../../outside",
            "",
            ".",
            "..",
            "/etc",
            "-r/../-r",
            "a\0b",
            &"x".repeat(300),
        ] {
            assert_eq!(dirs.gtk_theme(name), None, "{name:?}");
            assert_eq!(dirs.icon_theme(name), None, "{name:?}");
            assert_eq!(dirs.pointer(name), None, "{name:?}");
        }
    }

    // Mutation checks: follow a name for ever; take any other notation for black.
    #[test]
    fn the_colours_are_those_of_the_sheet() {
        let sheet = "@define-color theme_fg_color rgba(1, 2, 3, 0.9);\n\
                     @define-color theme_bg_color @base;\n@define-color base #f0a;\n\
                     @define-color theme_base_color white;\n\
                     @define-color accent_bg_color #102030;";
        let colours = Colours::of(sheet).expect("all are there");
        assert_eq!(colours.background, [255, 0, 170]);
        assert_eq!(colours.text, [1, 2, 3]);
        assert_eq!(colours.view, [255; 3]);
        assert_eq!(colours.accent, [16, 32, 48]);
        assert_eq!(Colours::of(&sheet.replace("#f0a", "@base")), None);
        assert_eq!(Colours::of(&sheet.replace("#f0a", "mix(red, blue)")), None);
        assert_eq!(Colours::of("@define-color"), None);
    }

    /// Many a theme's sheet is only an import, from beside it or from its resources.
    // Mutation checks: follow no import, or only those of files; let what is imported have the last
    // word; have no end.
    #[test]
    fn the_colours_may_be_in_what_a_sheet_imports() {
        let home = Home::new();
        let resource: &[u8] = include_bytes!("../tests/fixtures/gtk.gresource");
        let of = |name| home.dirs().colours(name).map(|colours| colours.background);
        let import = |url: &str| format!("@import url({url});\n");
        let names_all = |colour: &str| {
            let names = ["bg", "fg", "base", "selected_bg"];
            let all = names.map(|it| format!("@define-color theme_{it}_color {colour};"));
            all.concat()
        };

        home.write(".themes/Packed/gtk-3.0/gtk.gresource", resource);
        let sheet = import("\"resource:///org/example/theme/gtk.css\"");
        home.write(".themes/Packed/gtk-3.0/gtk.css", &sheet);
        assert_eq!(of("Packed"), Some([16, 32, 48]));
        let sheet = format!("{sheet}@define-color theme_bg_color #010203;");
        home.write(".themes/Packed/gtk-3.0/gtk.css", sheet);
        assert_eq!(of("Packed"), Some([1, 2, 3]));

        home.write(".themes/Files/gtk-3.0/gtk.gresource", resource);
        home.write(".themes/Files/gtk-3.0/gtk.css", "@import 'a/b.css';");
        let sheet = import("../../../Packed/gtk-3.0/gtk.css");
        home.write(".themes/Files/gtk-3.0/a/b.css", sheet);
        assert_eq!(of("Files"), Some([1, 2, 3]));

        let around = import("gtk.css").repeat(100);
        home.write(".themes/Around/gtk-3.0/gtk.css", around);
        assert_eq!(of("Around"), None);
        // One that is there, by a way that is too long.
        home.write(".themes/Long/gtk-3.0/a.css", names_all("#010101"));
        let at = |dots: usize| import(&format!("{}a.css", "./".repeat(dots)));
        home.write(".themes/Long/gtk-3.0/gtk.css", at(10));
        assert_eq!(of("Long"), Some([1; 3]));
        home.write(".themes/Long/gtk-3.0/gtk.css", at(MAX_PATH / 2));
        assert_eq!(of("Long"), None);
        // No more than so many sheets are read, and what comes after is not looked at either.
        let many = import("gone.css").repeat(MAX_SHEETS - 2);
        home.write(".themes/Long/gtk-3.0/gtk.css", format!("{many}{}", at(0)));
        assert_eq!(of("Long"), Some([1; 3]));
        let many = import("gone.css").repeat(MAX_SHEETS - 1);
        home.write(".themes/Long/gtk-3.0/gtk.css", format!("{many}{}", at(0)));
        assert_eq!(of("Long"), None);
        for url in ["", "http://example.org/gtk.css", "resource://", "gone.css"] {
            home.write(".themes/None/gtk-3.0/gtk.css", import(url));
            assert_eq!(of("None"), None, "{url}");
        }
    }

    fn cursor_file(pictures: &[(u32, u32)]) -> Vec<u8> {
        let words = |words: &[u32]| -> Vec<u8> {
            words.iter().flat_map(|word| word.to_le_bytes()).collect()
        };
        let mut file = b"Xcur".to_vec();
        file.extend(words(&[16, 1, pictures.len() as u32]));
        let mut at = 16 + 12 * pictures.len() as u32;
        for (nominal, side) in pictures {
            file.extend(words(&[0xfffd_0002, *nominal, at]));
            at += 36 + side * side * 4;
        }
        for (nominal, side) in pictures {
            file.extend(words(&[
                36,
                0xfffd_0002,
                *nominal,
                1,
                *side,
                *side,
                0,
                0,
                0,
            ]));
            let pixel = words(&[0x8040_2000]);
            file.extend(pixel.repeat((side * side) as usize));
        }
        file
    }

    // Mutation checks: take the first picture there is; leave the colours premultiplied, or red
    // and blue the other way round; believe the file how large it is.
    #[test]
    fn a_pointer_is_read_in_the_size_that_is_nearest() {
        let home = Home::new();
        let file = cursor_file(&[(24, 2), (48, 4), (96, 6)]);
        home.write(".icons/a/cursors/left_ptr", &file);
        let of = |size| home.dirs().pointer_picture("a", size);
        let picture = of(40).expect("a picture");
        assert_eq!((picture.width, picture.height), (4, 4));
        assert_eq!(picture.rgba[..4], [127, 63, 0, 128]);
        assert_eq!(of(24).expect("a picture").width, 2);
        for len in 0..file.len() {
            let mut cut = std::io::Cursor::new(&file[..len]);
            assert!(PointerPicture::read(&mut cut, 96).is_none(), "{len}");
        }
        for word in 0..file.len() / 4 {
            let mut bad = file.clone();
            bad[word * 4..][..4].fill(0xff);
            // Whatever comes of it, it is whole.
            if let Some(read) = PointerPicture::read(&mut std::io::Cursor::new(bad), 24) {
                assert_eq!(read.rgba.len() as u32, read.width * read.height * 4);
            }
        }
    }

    // Mutation check: look for the icons in Adwaita too.
    #[test]
    fn the_samples_are_the_themes_own() {
        let home = Home::new();
        home.write("usr/icons/pretty/index.theme", INDEX);
        home.write("usr/icons/pretty/16x16/places/folder.png", "");
        home.write("usr/icons/Adwaita/index.theme", INDEX);
        home.write("usr/icons/Adwaita/16x16/places/user-home.png", "");
        let of = |name| home.dirs().icon_samples(name, 16, 1);
        let folder = home
            .0
            .path()
            .join("usr/icons/pretty/16x16/places/folder.png");
        assert_eq!(of("pretty"), [folder]);
        assert!(of("gone").is_empty());
    }

    /// A pointer is only for whoever opens all of its theme if nothing in that holds them up.
    // Mutation checks: look at the theme alone, or not at its index; count a pipe as a file; count
    // a dangling link as no good; go around in circles.
    #[test]
    fn a_pointer_with_a_pipe_is_not_loaded() {
        let home = Home::new();
        for theme in ["Good", "Child", "Pipe", "Index", "Loop"] {
            home.write(&format!(".icons/{theme}/cursors/left_ptr"), "");
        }
        let icons = home.0.path().join(".icons");
        std::os::unix::fs::symlink("nowhere", icons.join("Good/cursors/text")).expect("a link");
        home.write(".icons/Child/index.theme", "[Icon Theme]\nInherits=Pipe\n");
        home.write(".icons/Loop/index.theme", "[Icon Theme]\nInherits=Loop\n");
        for pipe in ["Pipe/cursors/text", "Index/index.theme"] {
            let made = std::process::Command::new("mkfifo")
                .arg(icons.join(pipe))
                .status();
            assert!(made.is_ok_and(|status| status.success()));
        }
        let dirs = home.dirs();
        let can = |name: &str| dirs.can_load_pointer(name);
        assert!(can("Good") && can("Loop"));
        for name in ["Pipe", "Child", "Index", "Gone", "../Good"] {
            assert!(!can(name), "{name}");
        }
    }
}
