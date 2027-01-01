//! The places in the sidebar.

use std::path::{Path, PathBuf};

use icedtea_desktop_entry::user_dirs::{UserDir, UserDirs};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub name: String,
    pub icon: &'static str,
    pub path: PathBuf,
    /// The user has added it.
    pub is_own: bool,
}

/// A folder that the user has added.
#[must_use]
pub fn own(path: &Path) -> Place {
    Place {
        name: crate::names::shown(path.file_name().unwrap_or(path.as_os_str())),
        icon: "folder-symbolic",
        path: path.to_path_buf(),
        is_own: true,
    }
}

/// What `/` is called.
pub const COMPUTER: &str = "This computer";

/// The user's home and the folders of it that have a use of their own, in the order of the
/// design. They are shown whether they are there or not: to ask could take forever.
#[must_use]
pub fn of_user(home: &Path, dirs: &UserDirs) -> Vec<Place> {
    let place = |name: String, icon, path: &Path| Place {
        name,
        icon,
        path: path.to_path_buf(),
        is_own: false,
    };
    let mut places = Vec::new();
    if has_home(home) {
        places.push(place("Home".to_owned(), "user-home-symbolic", home));
    }
    for (dir, path) in dirs.iter() {
        let is_there = places.iter().any(|place| place.path == path);
        if let Some(name) = path.file_name()
            && dir != UserDir::Desktop
            && !is_there
        {
            places.push(place(crate::names::shown(name), dir.icon(), path));
        }
    }
    places
}

/// The folders that lead to `path`, each with what it is called: from the user's home, or from the
/// top.
#[must_use]
pub fn way_to(path: &Path, home: &Path) -> Vec<(String, PathBuf)> {
    let (first, start) = match has_home(home) && path.starts_with(home) {
        true => ("Home", home),
        false => (COMPUTER, Path::new("/")),
    };
    let mut way = vec![(first.to_owned(), start.to_path_buf())];
    let mut so_far = start.to_path_buf();
    for part in path.strip_prefix(start).into_iter().flat_map(Path::iter) {
        so_far.push(part);
        way.push((crate::names::shown(part), so_far.clone()));
    }
    way
}

/// Without a home of the user its place is taken by the top, which is not called so.
fn has_home(home: &Path) -> bool {
    home != Path::new("/")
}

/// `$HOME` and `$XDG_CONFIG_HOME`, or what is taken for them if they are not set.
#[must_use]
pub fn home_and_config() -> (PathBuf, PathBuf) {
    let of = |name| std::env::var_os(name).map(PathBuf::from);
    let home = of("HOME").filter(|home| home.is_absolute());
    let home = home.unwrap_or_else(|| PathBuf::from("/"));
    let config = of("XDG_CONFIG_HOME").filter(|config| config.is_absolute());
    let config = config.unwrap_or_else(|| home.join(".config"));
    (home, config)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mutation checks: leave out the home's own name; go by the text of the path, so that
    // "/home/me2" is in "/home/me".
    #[test]
    fn the_way_starts_at_the_home_or_at_the_top() {
        let of = |path: &str| {
            let way = way_to(Path::new(path), Path::new("/home/me"));
            let last = way.last().expect("one").1.clone();
            assert_eq!(last, Path::new(path));
            let names: Vec<_> = way.into_iter().map(|(name, _)| name).collect();
            names.join(" > ")
        };
        assert_eq!(of("/home/me"), "Home");
        assert_eq!(of("/home/me/Pictures/a\nb"), "Home > Pictures > a\u{240a}b");
        assert_eq!(of("/home/me2"), "This computer > home > me2");
        assert_eq!(of("/"), "This computer");
    }

    // Mutation check: take the top for a home.
    #[test]
    fn the_top_is_never_called_home() {
        let top = Path::new("/");
        let way = way_to(Path::new("/tmp"), top);
        let names: Vec<_> = way.iter().map(|(name, _)| &**name).collect();
        assert_eq!(names, [COMPUTER, "tmp"]);
        assert_eq!(way_to(top, top)[0].0, COMPUTER);
        assert!(of_user(top, &UserDirs::parse(b"", top)).is_empty());
    }

    // Mutation check: leave the desktop's folder in, or one that is there twice.
    #[test]
    fn each_place_is_there_once() {
        let text = b"XDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/Dl\"\n\
            XDG_MUSIC_DIR=\"$HOME/Media\"\nXDG_VIDEOS_DIR=\"$HOME/Media\"";
        let home = Path::new("/home/me");
        let places = of_user(home, &UserDirs::parse(text, home));
        let names: Vec<_> = places.iter().map(|place| &*place.name).collect();
        assert_eq!(names, ["Home", "Dl", "Media"]);
    }
}
