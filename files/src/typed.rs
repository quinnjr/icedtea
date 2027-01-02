//! The way to a folder as text, to be typed or pasted.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::names::shown;
use crate::single::{address_of, folder_of, without_dots};

/// `path` as the field has it at first: as it is, or as its address if that would not show what it
/// is, or not lead back to it.
#[must_use]
pub fn text_of(path: &Path) -> String {
    let is_plain = |text: &&str| {
        let names = path
            .iter()
            .all(|name| shown(name) == name.to_string_lossy());
        names && path_of(text, Path::new("/"), Path::new("/")).as_deref() == Some(path)
    };
    let text = path.to_str().filter(is_plain);
    text.map_or_else(|| address_of(path), str::to_owned)
}

/// What `text` leads to from `folder`, or `None` if it is nowhere on this computer. `~` is `home`.
/// Every sign counts, also a space at the end: names have those.
#[must_use]
pub fn path_of(text: &str, folder: &Path, home: &Path) -> Option<PathBuf> {
    // What was pasted often has some before it, and no path that starts at the top has.
    let start = text.trim_start();
    if is_address(start) {
        return folder_of(start);
    }
    let path = match start.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ if start.starts_with('/') => PathBuf::from(start),
        _ if text.trim().is_empty() => return None,
        _ => folder.join(OsStr::new(text)),
    };
    let is_path = !path.as_os_str().as_encoded_bytes().contains(&0);
    is_path.then(|| without_dots(&path))
}

/// Whether it starts as `file://`, `smb://` and the like do. In a path there is no use for the
/// second slash.
fn is_address(text: &str) -> bool {
    text.split_once("://").is_some_and(|(scheme, _)| {
        let is_sign = |c: char| c.is_ascii_alphanumeric() || "+-.".contains(c);
        scheme.starts_with(|c: char| c.is_ascii_alphabetic()) && scheme.chars().all(is_sign)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt as _;

    // Mutation checks: take `~a` for a home; cut the spaces off; take an address for a name; leave
    // the dots.
    #[test]
    fn a_typed_path_leads_where_it_says() {
        let of = |text| {
            let path = path_of(text, Path::new("/home/me/a"), Path::new("/home/me"));
            path.map(|path| path.to_str().expect("text").to_owned())
        };
        for (text, path) in [
            ("/etc", "/etc"),
            ("  /etc/", "/etc"),
            ("~", "/home/me"),
            ("~/", "/home/me"),
            ("~//b", "/home/me/b"),
            ("~b", "/home/me/a/~b"),
            ("b", "/home/me/a/b"),
            (" b ", "/home/me/a/ b "),
            ("..", "/home/me"),
            ("../../../../..", "/"),
            ("./b/../c d", "/home/me/a/c d"),
            ("/a%20b", "/a%20b"),
            ("file:///a%20b", "/a b"),
            ("file:///a/../%62", "/b"),
            ("a:b", "/home/me/a/a:b"),
            ("$HOME", "/home/me/a/$HOME"),
        ] {
            assert_eq!(of(text).as_deref(), Some(path), "{text:?}");
        }
        for nowhere in [
            "",
            "  ",
            "smb://host/a",
            "file://host/a",
            "file:///%00",
            "/a\0b",
        ] {
            assert_eq!(of(nowhere), None, "{nowhere:?}");
        }
    }

    /// Whatever a folder is called, its text leads to it, and shows it as what it is.
    // Mutation checks: show all of them as they are; lose what is no text.
    #[test]
    fn the_text_of_a_folder_leads_to_it() {
        for (path, text) in [
            (&b"/home/me/a b"[..], "/home/me/a b"),
            ("/home/me/Bücher".as_bytes(), "/home/me/Bücher"),
            (b"/", "/"),
            (b"/a%20b", "/a%20b"),
            (b"/a\nb", "file:///a%0Ab"),
            (b"/a\xff", "file:///a%FF"),
            ("/a\u{202e}b".as_bytes(), "file:///a%E2%80%AEb"),
            (b"/a ", "file:///a%20"),
        ] {
            let path = Path::new(OsStr::from_bytes(path));
            assert_eq!(text_of(path), text);
            let other = Path::new("/other");
            assert_eq!(path_of(text, other, other).as_deref(), Some(path));
        }
    }
}
