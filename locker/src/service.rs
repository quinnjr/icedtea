//! Whether a service of PAM is all there.
//!
//! libpam does not say so: it starts with a file that has an error or includes one that is not
//! there, and then says no to everyone, and without any file it goes by the service `other`, which
//! does the same.

use std::io;
use std::path::{Path, PathBuf};

/// How deep one file may include another, as for libpam.
const DEEPEST: usize = 16;

/// An error says what is wrong. Not all is found: whether a module is there does not show before it
/// is used.
pub fn check(directories: &[PathBuf], name: &str) -> io::Result<()> {
    match has_auth(directories, name, 0)? {
        true => Ok(()),
        false => Err(io::Error::other(format!("{name} has nothing for auth"))),
    }
}

/// Whether this one says how to tell who someone is.
fn has_auth(directories: &[PathBuf], name: &str, depth: usize) -> io::Result<bool> {
    let wrong = |what: &str| Err(io::Error::other(format!("{name}: {what}")));
    if depth > DEEPEST {
        return wrong("it includes itself");
    }
    let text = read(directories, name)?.replace("\\\n", " ");
    let mut has = false;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default();
        let mut words = line.split_whitespace();
        let Some(first) = words.next() else {
            continue;
        };
        if first == "@include" {
            let Some(included) = words.next() else {
                return wrong("@include what?");
            };
            has |= has_auth(directories, included, depth + 1)?;
            continue;
        }
        // A `-` is for a module that may be missing.
        let kind = first.trim_start_matches('-').to_ascii_lowercase();
        match kind.as_str() {
            "auth" => {}
            "account" | "password" | "session" => continue,
            _ => return wrong(&format!("what is {first}?")),
        }
        let Some(control) = words.next() else {
            return wrong("auth without a control");
        };
        let is_long = control.starts_with('[');
        if is_long && !control.ends_with(']') && !words.any(|word| word.ends_with(']')) {
            return wrong("a [ without its ]");
        }
        let Some(module) = words.next() else {
            return wrong("auth without a module");
        };
        match control.to_ascii_lowercase().as_str() {
            "include" | "substack" => has |= has_auth(directories, module, depth + 1)?,
            "required" | "requisite" | "sufficient" | "optional" | "binding" => has = true,
            _ if is_long => has = true,
            _ => return wrong(&format!("what is {control}?")),
        }
    }
    Ok(has)
}

fn read(directories: &[PathBuf], name: &str) -> io::Result<String> {
    // An absolute path stays as it is.
    let mut files = directories.iter().map(|directory| directory.join(name));
    let read = files.find_map(|file| match std::fs::read(&file) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        read => Some(read.map_err(|err| failed(&file, &err))),
    });
    let text = read.unwrap_or_else(|| {
        let file = directories.first().map(|directory| directory.join(name));
        let err = io::ErrorKind::NotFound.into();
        Err(failed(&file.unwrap_or_default(), &err))
    })?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

fn failed(file: &Path, err: &io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("{}: {err}", file.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The files that are for the packages, with what each distribution has.
    #[test]
    fn those_that_are_shipped_are_whole() {
        for (text, included) in [
            (include_str!("../pam/arch"), &["system-auth"][..]),
            (
                include_str!("../pam/debian"),
                &["common-auth", "common-account"],
            ),
            (include_str!("../pam/fedora"), &["password-auth"]),
        ] {
            let directory = tempfile::tempdir().expect("a directory");
            let directories = [directory.path().to_owned()];
            std::fs::write(directory.path().join("us"), text).expect("write");
            for name in included {
                assert!(check(&directories, "us").is_err(), "{name} is missing");
                let kind = name.strip_prefix("common-").unwrap_or("auth");
                let line = format!("{kind} required pam_unix.so\n");
                std::fs::write(directory.path().join(name), line).expect("write");
            }
            check(&directories, "us").expect("whole");
            assert!(text.contains("account"));
        }
    }

    #[test]
    fn a_service_that_would_let_nobody_in_is_found() {
        let first = tempfile::tempdir().expect("a directory");
        let second = tempfile::tempdir().expect("a directory");
        let directories = [first.path().to_owned(), second.path().to_owned()];
        let is_whole = |text: &str| {
            std::fs::write(first.path().join("us"), text).expect("write");
            check(&directories, "us").is_ok()
        };
        assert!(check(&directories, "us").is_err(), "there is none");
        std::fs::write(second.path().join("common"), "auth required pam_unix.so\n").expect("write");
        std::fs::write(second.path().join("other"), "account required x.so\n").expect("write");
        for text in [
            "auth include common\naccount include common",
            "@include common\n@include other",
            "# a comment\n\n-auth\toptional pam_x.so\nauth substack common # and more",
            "AUTH [success=1 default=ignore] pam_unix.so nullok",
            "auth [success=done \\\n default=die] pam_unix.so",
            "auth sufficient pam_unix.so\nsession nonsense",
        ] {
            assert!(is_whole(text), "{text}");
        }
        for text in [
            "",
            "account include common",
            "auth include nowhere",
            "auth required pam_unix.so\n@include nowhere",
            "@include",
            "auth",
            "auth required",
            "auth nonsense pam_unix.so",
            "auth [success=1 pam_unix.so",
            "nonsense required pam_unix.so",
            "auth include us",
            "auth include other",
        ] {
            assert!(!is_whole(text), "{text}");
        }
    }

    /// The files that there are for each distribution, and that any system has.
    #[test]
    fn those_of_this_system_are_whole() {
        let directories = icedtea_registry_schema::power::PAM_DIRECTORIES.map(PathBuf::from);
        for name in ["login", "sudo", "su"] {
            if directories[0].join(name).exists() {
                let checked = check(&directories, name);
                assert!(checked.is_ok(), "{checked:?}");
            }
        }
    }
}
