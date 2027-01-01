//! What icedtea Files keeps: the user's own places, and how folders are shown.

use std::collections::BTreeMap;

use icedtea_registry::{KeySpec, Registry, RegistryError, Tag, Value};

use crate::{as_bool, as_str_list, fixed, spec};

/// What all of these are under.
pub const ROOT: &str = "/org/icedtea/files";
pub const PLACES: &str = "/org/icedtea/files/places";
pub const SHOW_HIDDEN: &str = "/org/icedtea/files/show_hidden";
pub const DETAILS_PANEL: &str = "/org/icedtea/files/details_panel";
pub const FOLDERS: &str = "/org/icedtea/files/folders";

/// The most places that a user can add.
pub const MOST_PLACES: usize = 100;
/// The most folders that are kept. The one that was set the longest ago makes room.
pub const MOST_FOLDERS: usize = 500;
/// The longest address that is kept, in bytes.
pub const LONGEST: usize = 16 * 1024;
/// How long all places may be together, and all folders: the registry takes twice as much as one
/// value, and nothing at all of what is longer.
pub const MOST_BYTES: usize = 512 * 1024;

pub fn specs() -> Vec<KeySpec> {
    vec![
        spec(
            PLACES,
            Tag::StrList,
            Value::StrList(Vec::new()),
            "Folders that the user has added to the sidebar of the file manager, as file:// \
             addresses, in their order.",
        ),
        spec(
            SHOW_HIDDEN,
            Tag::Bool,
            Value::Bool(false),
            "Show files and folders whose names begin with a dot in the file manager.",
        ),
        spec(
            DETAILS_PANEL,
            Tag::Bool,
            Value::Bool(true),
            "Show the details of the selected file beside the others in the file manager.",
        ),
        spec(
            FOLDERS,
            Tag::RecordList,
            Value::RecordList(Vec::new()),
            "How the file manager shows folders, the one that was set last at the end: folder (its \
             file:// address), layout (icons or details), sort (name, changed, type or size) and \
             reversed. One that is not here is shown as the nearest one above it.",
        ),
    ]
}

/// How a folder is shown, in the words that are stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderView {
    pub folder: String,
    pub layout: String,
    pub sort: String,
    pub is_reversed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    pub places: Vec<String>,
    pub show_hidden: bool,
    pub details_panel: bool,
    pub folders: Vec<FolderView>,
}

impl Default for Files {
    fn default() -> Self {
        Self {
            places: Vec::new(),
            show_hidden: false,
            details_panel: true,
            folders: Vec::new(),
        }
    }
}

impl Files {
    /// What of it cannot be read is left out.
    pub fn load(reg: &Registry) -> Result<Files, RegistryError> {
        let fits = |address: &String| address.len() <= LONGEST;
        let places = fixed(reg, PLACES, as_str_list)?.into_iter();
        let folders = fixed(reg, FOLDERS, crate::as_record_list)?;
        let folders = folders.iter().rev().filter_map(folder_of);
        let mut folders: Vec<_> = folders
            .filter(|view| fits(&view.folder))
            .take(MOST_FOLDERS)
            .collect();
        folders.reverse();
        Ok(Files {
            places: places.filter(fits).take(MOST_PLACES).collect(),
            show_hidden: fixed(reg, SHOW_HIDDEN, as_bool)?,
            details_panel: fixed(reg, DETAILS_PANEL, as_bool)?,
            folders,
        })
    }

    fn entries(&self) -> Vec<(String, Value)> {
        let folders = self.folders.iter().map(record_of).collect();
        vec![
            (PLACES.to_owned(), Value::StrList(self.places.clone())),
            (SHOW_HIDDEN.to_owned(), Value::Bool(self.show_hidden)),
            (DETAILS_PANEL.to_owned(), Value::Bool(self.details_panel)),
            (FOLDERS.to_owned(), Value::RecordList(folders)),
        ]
    }

    /// Store what is not the same in `before`, and leave the rest as it is.
    pub fn save_changes(&self, before: &Files, reg: &Registry) -> Result<(), RegistryError> {
        let before = before.entries();
        let mut changed = self.entries();
        changed.retain(|entry| !before.contains(entry));
        if changed.is_empty() {
            return Ok(());
        }
        crate::write(reg, &[], changed).map(drop)
    }
}

fn folder_of(row: &BTreeMap<String, Value>) -> Option<FolderView> {
    let text = |name: &str| match row.get(name) {
        Some(Value::Str(text)) => Some(text.clone()),
        _ => None,
    };
    Some(FolderView {
        folder: text("folder")?,
        layout: text("layout")?,
        sort: text("sort")?,
        is_reversed: row.get("reversed") == Some(&Value::Bool(true)),
    })
}

fn record_of(view: &FolderView) -> BTreeMap<String, Value> {
    let text = |name: &str, text: &String| (name.to_owned(), Value::Str(text.clone()));
    BTreeMap::from([
        text("folder", &view.folder),
        text("layout", &view.layout),
        text("sort", &view.sort),
        ("reversed".to_owned(), Value::Bool(view.is_reversed)),
    ])
}
