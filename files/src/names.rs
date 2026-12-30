//! Names of files: how they are shown, and which comes first.

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

/// `name` as it is shown, wherever that is: it cannot look like another one. What cannot be seen,
/// or changes where the rest is, has a sign in its place, and so has what is no text.
#[must_use]
pub fn shown(name: &OsStr) -> String {
    let name = String::from_utf8_lossy(name.as_bytes());
    let sign = |c: char| match c {
        // The pictures that Unicode has of them.
        '\0'..='\x1f' => char::from_u32(0x2400 + u32::from(c)).unwrap_or('\u{fffd}'),
        '\x7f' => '\u{2421}',
        '\u{80}'..='\u{9f}' | '\u{2028}' | '\u{2029}' => '\u{fffd}',
        // Which way the text goes, and characters without a width.
        '\u{61c}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' => '\u{fffd}',
        '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{ad}' | '\u{180e}' => '\u{fffd}',
        c => c,
    };
    name.chars().map(sign).collect()
}

/// `name` for the program itself: every other name has another one, also if both are no text.
/// Letters without accents, digits and some signs are what they are.
#[must_use]
pub fn told_apart(name: &OsStr) -> String {
    let mut out = String::new();
    for byte in name.as_bytes() {
        match byte {
            b'/' | b'-' | b'.' | b'_' | b'~' => out.push(char::from(*byte)),
            byte if byte.is_ascii_alphanumeric() => out.push(char::from(*byte)),
            byte => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// What names are sorted by: letters without regard to their case, and numbers by their value.
/// Letters with accents come after all others; the order of the user's language comes with GLib.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key(Vec<Part>);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    /// How many digits it has without the zeros before it, and those: the longer one is greater.
    Number(usize, String),
    Text(String),
}

impl Key {
    #[must_use]
    pub fn of(name: &OsStr) -> Self {
        let name = String::from_utf8_lossy(name.as_bytes());
        let mut parts = Vec::new();
        let mut rest = &*name;
        while let Some(first) = rest.chars().next() {
            let is_number = first.is_ascii_digit();
            let end = rest.find(|c: char| c.is_ascii_digit() != is_number);
            let (part, after) = rest.split_at(end.unwrap_or(rest.len()));
            parts.push(match is_number {
                true => {
                    let digits = part.trim_start_matches('0');
                    Part::Number(digits.len(), digits.to_owned())
                }
                false => Part::Text(part.to_lowercase()),
            });
            rest = after;
        }
        Self(parts)
    }
}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mutation check: leave out any of the ranges.
    #[test]
    fn a_name_cannot_look_like_another() {
        let of = |name: &[u8]| shown(OsStr::from_bytes(name));
        assert_eq!(of("Größe 5 – a.txt".as_bytes()), "Größe 5 – a.txt");
        assert_eq!(of("a\u{202e}fdp.exe".as_bytes()), "a\u{fffd}fdp.exe");
        assert_eq!(of(b"a\nb\tc\x7f"), "a\u{240a}b\u{2409}c\u{2421}");
        assert_eq!(of(b"caf\xe9"), "caf\u{fffd}");
        for unseen in ["\u{200b}", "\u{2066}", "\u{85}", "\u{2028}", "\u{feff}"] {
            assert_eq!(of(unseen.as_bytes()), "\u{fffd}", "{unseen:?}");
        }
    }

    // Mutation check: take what is no text for the same sign.
    #[test]
    fn two_names_are_never_one() {
        let of = |name: &[u8]| told_apart(OsStr::from_bytes(name));
        assert_eq!(of(b"/a/B-1_2.txt~"), "/a/B-1_2.txt~");
        assert_ne!(of(b"H\xf6he"), of(b"H\xe4he"));
        assert_ne!(of(b"%41"), of(b"A"));
        assert_eq!(of("ö b".as_bytes()), "%C3%B6%20b");
    }

    // Mutation checks: compare the digits as text; mind the case.
    #[test]
    fn numbers_go_by_value_and_letters_without_their_case() {
        let mut names = [
            "b10",
            "B9",
            "a",
            "b010x",
            "Z",
            "10",
            "9",
            "b99999999999999999999999",
            "",
        ];
        names.sort_by_key(|name| Key::of(OsStr::new(name)));
        assert_eq!(
            names,
            [
                "",
                "9",
                "10",
                "a",
                "B9",
                "b10",
                "b010x",
                "b99999999999999999999999",
                "Z"
            ]
        );
    }
}
