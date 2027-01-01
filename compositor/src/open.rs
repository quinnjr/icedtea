//! Which addresses `OpenWith` takes. It goes by their text alone: the compositor never looks at,
//! opens or resolves a file, as one dead mount would stop the whole desktop.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;

use icedtea_contract::{OPEN_WITH_MOST, OPEN_WITH_MOST_BYTES};
use icedtea_icons::entry::exec::Opened;

/// What GVfs has places for, besides files.
const SCHEMES: [&str; 13] = [
    "afc", "afp", "dav", "davs", "ftp", "ftps", "gphoto2", "mtp", "nfs", "recent", "sftp", "smb",
    "trash",
];

/// Something to open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    /// Written by us, from what the caller's says.
    text: String,
    /// Of a file on this computer.
    path: Option<OsString>,
}

impl Address {
    #[must_use]
    pub fn opened(&self) -> Opened<'_> {
        Opened {
            address: &self.text,
            path: self.path.as_deref(),
        }
    }
}

/// `addresses`, if a program can have all of them. If not, why.
pub fn checked(addresses: &[String]) -> Result<Vec<Address>, &'static str> {
    if addresses.is_empty() {
        return Err("there is nothing to open");
    }
    let bytes: usize = addresses.iter().map(String::len).sum();
    if addresses.len() > OPEN_WITH_MOST || bytes > OPEN_WITH_MOST_BYTES {
        return Err("that is too much at once");
    }
    addresses.iter().map(|text| address(text)).collect()
}

fn address(text: &str) -> Result<Address, &'static str> {
    // All else is written with a percent sign. What comes after a "?" or a "#" is no part of a
    // path, and each program would make something else of it.
    let is_plain = |byte: u8| byte.is_ascii_graphic() && !b"\"<>\\^`{|}?#".contains(&byte);
    if !text.bytes().all(is_plain) {
        return Err("an address has characters that none can have");
    }
    let (scheme, rest) = text.split_once("://").ok_or("an address has no scheme")?;
    let at = rest.find('/').ok_or("an address has no path")?;
    let (host, path) = rest.split_at(at);
    let is_file = scheme == "file";
    if is_file && !host.is_empty() {
        return Err("a file is not on this computer");
    }
    if !is_file && !SCHEMES.contains(&scheme) {
        return Err("an address is of a kind that is not opened");
    }
    check_host(host)?;
    let mut decoded_path = Vec::with_capacity(path.len());
    let mut out = format!("{scheme}://{host}");
    for name in path[1..].split('/') {
        let name = decoded(name).ok_or("an address is written wrongly")?;
        // A program could see another file in it than the user did.
        if name == b"." || name == b".." || name.contains(&b'/') {
            return Err("an address has a way in it that is no name");
        }
        decoded_path.push(b'/');
        decoded_path.extend(&name);
        out.push('/');
        for byte in name {
            match byte {
                b'-' | b'.' | b'_' | b'~' => out.push(char::from(byte)),
                byte if byte.is_ascii_alphanumeric() => out.push(char::from(byte)),
                byte => out.push_str(&format!("%{byte:02X}")),
            }
        }
    }
    Ok(Address {
        text: out,
        path: is_file.then(|| OsString::from_vec(decoded_path)),
    })
}

/// What a program is started with can be read by every user of this computer, so no password is
/// in it.
fn check_host(host: &str) -> Result<(), &'static str> {
    let host = decoded(host).ok_or("an address is written wrongly")?;
    if host
        .iter()
        .any(|byte| byte.is_ascii_control() || *byte == b'/')
    {
        return Err("an address has a host that none can be");
    }
    let user = host.iter().rposition(|byte| *byte == b'@');
    match user.is_some_and(|end| host[..end].contains(&b':')) {
        true => Err("an address has a password"),
        false => Ok(()),
    }
}

/// `text` without its percent signs. No path has a zero in it.
fn decoded(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let mut digit = || char::from(bytes.next()?).to_digit(16);
        let byte = digit()? * 16 + digit()?;
        out.push(u8::try_from(byte).ok().filter(|byte| *byte != 0)?);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(texts: &[&str]) -> Result<Vec<Address>, &'static str> {
        let texts: Vec<_> = texts.iter().map(|text| (*text).to_owned()).collect();
        checked(&texts)
    }

    // Mutation checks: leave out any of the conditions.
    #[test]
    fn only_plain_addresses_are_taken() {
        for good in [
            "file:///home/me/a.txt",
            "file:///home/me/a%20b%0Ac%E9",
            "file:///home/me/...",
            "smb://nas/share/a.txt",
            "smb://me@nas:445/share/a.txt",
            "mtp://[usb:001,005]/a",
            "trash:///a",
        ] {
            assert!(all(&[good]).is_ok(), "{good}");
        }
        for bad in [
            "",
            "/home/me/a.txt",
            "a.txt",
            "--help",
            "file:a.txt",
            "file://a.txt",
            "file://",
            "file://nas/a.txt",
            "file://localhost/a.txt",
            "FILE:///a",
            "file:///a b",
            "file:///a\nb",
            "file:///a\u{7f}",
            "file:///ä",
            "file:///a%00b",
            "file:///a%4",
            "file:///a%zz",
            "file:///a%+1",
            "file:///a?b",
            "file:///a#b",
            "file:///a/../b",
            "file:///a/%2E%2e/b",
            "file:///a/./b",
            "file:///a%2Fb",
            "http://example.org/",
            "javascript://a/",
            "smb:nas",
            "smb://nas",
            "smb://me:secret@nas/a",
            "smb://me%3Asecret@nas/a",
            "smb://me:se@cret@nas/a",
            "smb://n%0Aas/a",
        ] {
            assert!(all(&[bad]).is_err(), "{bad:?}");
            assert!(
                all(&["file:///good", bad]).is_err(),
                "{bad:?} after a good one"
            );
        }
        assert!(all(&[]).is_err());
        assert!(all(&["file:///a"; OPEN_WITH_MOST]).is_ok());
        assert!(all(&["file:///a"; OPEN_WITH_MOST + 1]).is_err());
        let long = format!("file:///{}", "a".repeat(OPEN_WITH_MOST_BYTES / 2 - 8));
        assert!(all(&[&long, &long]).is_ok());
        assert!(all(&[&long, &long, "file:///a"]).is_err());
    }

    // Mutation check: hand on what the caller wrote.
    #[test]
    fn an_address_is_written_anew() {
        let of = |text: &str| {
            let address = all(&[text]).expect("good").remove(0);
            (address.text, address.path)
        };
        assert_eq!(
            of("file:///%61%20'b';%e9"),
            (
                "file:///a%20%27b%27%3B%E9".to_owned(),
                Some(OsString::from_vec(b"/a 'b';\xe9".to_vec()))
            )
        );
        assert_eq!(of("smb://nas/%61"), ("smb://nas/a".to_owned(), None));
    }

    /// What opens files is split as what opens none is.
    // Mutation check: have a backslash count in single quotes too.
    #[test]
    fn both_readers_split_a_line_alike() {
        use icedtea_icons::entry::exec::Exec;
        use icedtea_registry_schema::behavior::parse_spawn_argv;
        for line in [
            "a b  c",
            "a \"b c\" 'd \\ e' f\\ g",
            "a \"b\\\"c\" \"\" ''",
            "a\\",
            "a \"b\\",
            "a 'b",
            "'a b'c\"d\"",
            "",
            "\"\" a",
            "  ",
        ] {
            let ours = Exec::parse(line).map(|exec| exec.words().collect::<Vec<_>>());
            let theirs = parse_spawn_argv(line);
            let theirs = theirs.map(|(program, args)| [vec![program], args].concat());
            assert_eq!(ours, theirs, "{line:?}");
        }
    }
}
