//! Where the icons of the notification area are: in the bar, or behind its arrow.

use std::collections::HashSet;

use icedtea_registry::{KeySpec, Registry, RegistryError, Tag, Value};

use crate::{as_str_list, fixed, spec};

/// What all of these are under.
pub const ROOT: &str = "/org/icedtea/tray";
pub const BAR: &str = "/org/icedtea/tray/bar";
pub const BEHIND: &str = "/org/icedtea/tray/behind";

/// The icons of our own that are in the bar at first, in this order.
pub const IN_BAR: [&str; 3] = ["network", "sound", "battery"];
/// And those that are behind the arrow.
pub const BEHIND_ARROW: [&str; 1] = ["bluetooth"];

/// The most icons that a place is kept for. Other programs name theirs as they like.
pub const MOST: usize = 64;
/// The longest name of one, in bytes.
pub const LONGEST: usize = 128;

pub fn specs() -> Vec<KeySpec> {
    let list = |names: &[&str]| Value::StrList(names.iter().map(ToString::to_string).collect());
    vec![
        spec(
            BAR,
            Tag::StrList,
            list(&IN_BAR),
            "Icons of the notification area that are in the bar, in their order: network, sound, \
             battery, bluetooth, or app: and the id of one of another program.",
        ),
        spec(
            BEHIND,
            Tag::StrList,
            list(&BEHIND_ARROW),
            "Icons of the notification area that are behind the arrow, in their order. One that is \
             in the bar as well is in the bar.",
        ),
    ]
}

/// The place of each icon, whether or not there is one by that name now. No name is there twice,
/// and ours are all there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Places {
    pub bar: Vec<String>,
    pub behind: Vec<String>,
}

impl Default for Places {
    fn default() -> Self {
        Places::from_lists(Vec::new(), Vec::new())
    }
}

impl Places {
    /// The lists as they are stored, put in order. An icon of ours that is in neither is where it
    /// is at first.
    #[must_use]
    pub fn from_lists(bar: Vec<String>, behind: Vec<String>) -> Places {
        // Ours have room, however many others there are.
        let mut others = MOST - IN_BAR.len() - BEHIND_ARROW.len();
        let mut seen = HashSet::new();
        let mut in_order = |names: Vec<String>| {
            let keep = |name: &String| {
                if !is_name(name) || seen.contains(name) {
                    return false;
                }
                if !is_ours(name) {
                    if others == 0 {
                        return false;
                    }
                    others -= 1;
                }
                seen.insert(name.clone())
            };
            names.into_iter().filter(keep).collect::<Vec<_>>()
        };
        let (mut bar, mut behind) = (in_order(bar), in_order(behind));
        let missing = |ours: &[&str]| {
            let names = ours.iter().filter(|name| !seen.contains(**name));
            names.map(ToString::to_string).collect::<Vec<_>>()
        };
        bar.extend(missing(&IN_BAR));
        behind.extend(missing(&BEHIND_ARROW));
        Places { bar, behind }
    }

    pub fn load(reg: &Registry) -> Result<Places, RegistryError> {
        Ok(Places::from_lists(
            fixed(reg, BAR, as_str_list)?,
            fixed(reg, BEHIND, as_str_list)?,
        ))
    }

    /// Both lists at once: an icon is never in both, or in none.
    pub fn save(&self, reg: &Registry) -> Result<(), RegistryError> {
        let entries = vec![
            (BAR.to_string(), Value::StrList(self.bar.clone())),
            (BEHIND.to_string(), Value::StrList(self.behind.clone())),
        ];
        crate::write(reg, &[], entries).map(drop)
    }
}

/// Whether an icon can have this name.
#[must_use]
pub fn is_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= LONGEST && !name.chars().any(char::is_control)
}

/// Whether it is one of the desktop's own icons.
#[must_use]
pub fn is_ours(name: &str) -> bool {
    IN_BAR.contains(&name) || BEHIND_ARROW.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(ToString::to_string).collect()
    }

    /// What is stored is what is loaded, and a store that knows none of it has the usual places.
    // Mutation checks: save one list only; swap the lists.
    #[test]
    fn places_are_kept() {
        let store = icedtea_registry::Store::in_memory(crate::schema()).expect("a store");
        let reg = Registry::direct(std::sync::Arc::new(std::sync::Mutex::new(store)));
        let usual = Places::load(&reg).expect("load");
        assert_eq!(usual, Places::default());
        assert_eq!(usual.bar, names(&IN_BAR));
        assert_eq!(usual.behind, names(&BEHIND_ARROW));
        let chosen = Places {
            bar: names(&["bluetooth", "app:mail", "sound"]),
            behind: names(&["battery", "network"]),
        };
        chosen.save(&reg).expect("saved");
        assert_eq!(Places::load(&reg).expect("load"), chosen);
    }

    /// Whatever is stored, each icon has one place, ours all have one, and there is an end to it.
    // Mutation checks: let a name be there twice; leave out ours that are missing; have no limit.
    #[test]
    fn what_is_stored_is_put_in_order() {
        let long = "x".repeat(LONGEST + 1);
        let bar = names(&["sound", "sound", "", "a\nb", &long, "app:a"]);
        let behind = names(&["app:a", "sound", "app:b"]);
        let places = Places::from_lists(bar, behind);
        assert_eq!(places.bar, names(&["sound", "app:a", "network", "battery"]));
        assert_eq!(places.behind, names(&["app:b", "bluetooth"]));

        let many: Vec<_> = (0..500).map(|n| format!("app:{n}")).collect();
        let places = Places::from_lists(many, names(&["network", "app:x"]));
        assert_eq!(places.bar.len() + places.behind.len(), MOST);
        assert_eq!(places.behind, names(&["network", "bluetooth"]));
        assert_eq!(places.bar[..2], names(&["app:0", "app:1"]));
    }
}
