//! Names of files: how they are shown, and which comes first.

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

/// `name` as it is shown, wherever that is: it cannot look like another one. What cannot be seen,
/// or changes where the rest is, has a sign in its place, and so has what is no text.
#[must_use]
pub fn shown(name: &OsStr) -> String {
    let name = String::from_utf8_lossy(name.as_bytes());
    let mut out = String::with_capacity(name.len());
    let mut before = None;
    let mut rest = name.chars().peekable();
    while let Some(c) = rest.next() {
        out.push(sign(before, c, rest.peek().copied()));
        before = Some(c);
    }
    out
}

/// [`shown`], for a sentence: a long one is without its middle, as its ending says what it is.
#[must_use]
pub fn short(name: &OsStr) -> String {
    const START: usize = 28;
    const END: usize = 18;
    let name = shown(name);
    let count = name.chars().count();
    if count <= START + END + 1 {
        return name;
    }
    let start: String = name.chars().take(START).collect();
    let end: String = name.chars().skip(count - END).collect();
    // These were part of what is not there any more.
    let end = end.trim_start_matches(['\u{200c}', '\u{200d}', '\u{fe0e}', '\u{fe0f}']);
    format!("{start}…{end}")
}

/// What is shown for `c` between these two.
fn sign(before: Option<char>, c: char, after: Option<char>) -> char {
    const NO_SIGN: char = '\u{fffd}';
    /// The open box, for room that is more than one usual space.
    const ROOM: char = '\u{2423}';
    match c {
        // Many of them would push the ending of a name out of sight.
        ' ' if matches!(before, None | Some(' ')) || matches!(after, None | Some(' ')) => ROOM,
        '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => {
            ROOM
        }
        // Letters that are blank.
        '\u{115f}' | '\u{1160}' | '\u{3164}' | '\u{ffa0}' | '\u{2800}' => ROOM,
        // The pictures that Unicode has of them.
        '\0'..='\x1f' => char::from_u32(0x2400 + u32::from(c)).unwrap_or(NO_SIGN),
        '\x7f' => '\u{2421}',
        '\u{80}'..='\u{9f}' | '\u{2028}' | '\u{2029}' => NO_SIGN,
        // Words of some languages, and some small pictures, are spelt with these.
        '\u{200c}' | '\u{200d}' => {
            let is_spelt = before.is_some_and(joins) && after.is_some_and(joins);
            let ends_letter = before.is_some_and(is_virama);
            if is_spelt || ends_letter { c } else { NO_SIGN }
        }
        // A digit has another form only as a key.
        '\u{fe0f}' if before.is_some_and(is_key) && after == Some('\u{20e3}') => c,
        // Which form of what is before it is meant.
        '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}' if before.is_some_and(has_forms) => c,
        '\u{180b}'..='\u{180d}' | '\u{180f}' if before.is_some_and(is_mongolian) => c,
        // Which way the text goes, and what else has no width.
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{17b4}' | '\u{17b5}' => NO_SIGN,
        '\u{180b}'..='\u{180f}' | '\u{200b}' | '\u{200e}' | '\u{200f}' => NO_SIGN,
        '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' => NO_SIGN,
        '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{fff0}'..='\u{fffb}' => NO_SIGN,
        '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' => NO_SIGN,
        // Tags, which are a whole alphabet that cannot be seen, and more forms.
        '\u{e0000}'..='\u{e0fff}' => NO_SIGN,
        c => c,
    }
}

/// Is `c` of a script, or one of the small pictures, that has joiners in what it spells?
fn joins(c: char) -> bool {
    let is_mark = matches!(c, '\u{61c}' | '\u{180e}');
    let is_letter = matches!(
        c,
        '\u{600}'..='\u{8ff}'
            | '\u{900}'..='\u{dff}'
            | '\u{f00}'..='\u{109f}'
            | '\u{1780}'..='\u{18af}'
            | '\u{fb50}'..='\u{fdff}'
            | '\u{fe70}'..='\u{fefc}'
    );
    (is_letter && !is_mark) || is_small_picture(c) || c == '\u{fe0f}'
}

/// Has it no vowel after it? A joiner at the end of a word makes another letter of such a one.
fn is_virama(c: char) -> bool {
    let c = u32::from(c);
    c == 0x0dca || (0x0900..0x0d80).contains(&c) && c % 0x80 == 0x4d
}

fn is_small_picture(c: char) -> bool {
    matches!(c, '\u{2190}'..='\u{27ff}' | '\u{2900}'..='\u{2bff}' | '\u{1f000}'..='\u{1faff}')
}

/// Is `c` one that Unicode has more than one form of?
fn has_forms(c: char) -> bool {
    let is_ideograph = matches!(
        c,
        '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{3ffff}'
    );
    let is_sign = matches!(
        c,
        '©' | '®' | '‼' | '⁉' | '™' | 'ℹ' | '〰' | '〽' | '㊗' | '㊙'
    );
    is_ideograph || is_sign || is_small_picture(c)
}

fn is_key(c: char) -> bool {
    matches!(c, '#' | '*' | '0'..='9')
}

fn is_mongolian(c: char) -> bool {
    matches!(c, '\u{1820}'..='\u{18aa}')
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

    // Mutation checks: cut the end; count bytes.
    #[test]
    fn a_long_name_keeps_its_ending() {
        let of = |name: &str| short(OsStr::new(name));
        assert_eq!(of("a.txt"), "a.txt");
        let full = "ü".repeat(47);
        assert_eq!(of(&full), full);
        let long = of(&format!("{}.tar.gz.exe", "ü".repeat(240)));
        assert!(
            long.starts_with("üü") && long.ends_with("ü.tar.gz.exe"),
            "{long}"
        );
        assert_eq!(long.chars().count(), 47);
    }

    // Mutation check: leave out any of the ranges.
    #[test]
    fn a_name_cannot_look_like_another() {
        let of = |name: &[u8]| shown(OsStr::from_bytes(name));
        assert_eq!(of("Größe 5 – a.txt".as_bytes()), "Größe 5 – a.txt");
        assert_eq!(of("a\u{202e}fdp.exe".as_bytes()), "a\u{fffd}fdp.exe");
        assert_eq!(of(b"a\nb\tc\x7f"), "a\u{240a}b\u{2409}c\u{2421}");
        assert_eq!(of(b"caf\xe9"), "caf\u{fffd}");
        for unseen in [
            '\u{ad}',
            '\u{34f}',
            '\u{61c}',
            '\u{85}',
            '\u{17b4}',
            '\u{180b}',
            '\u{180e}',
            '\u{200b}',
            '\u{200c}',
            '\u{200d}',
            '\u{2028}',
            '\u{2066}',
            '\u{fe0f}',
            '\u{feff}',
            '\u{fff9}',
            '\u{1d173}',
            '\u{e0001}',
            '\u{e0041}',
            '\u{e007f}',
            '\u{e0100}',
        ] {
            let name = format!("a{unseen}b");
            assert_eq!(of(name.as_bytes()), "a\u{fffd}b", "{unseen:?}");
        }
        let blanks = "\u{a0}\u{1680}\u{2003}\u{202f}\u{205f}\u{3000}\u{115f}\u{1160}\u{3164}\u{ffa0}\u{2800}";
        for blank in blanks.chars() {
            let name = format!("photo.jpg{blank}.exe");
            assert_eq!(of(name.as_bytes()), "photo.jpg␣.exe", "{blank:?}");
        }
        assert_eq!(of(b"photo.jpg   .exe "), "photo.jpg␣␣␣.exe␣");
    }

    /// Languages and small pictures that are spelt with what cannot be seen are left as they are,
    /// but nothing is hidden after them.
    // Mutation checks: have a sign for every joiner; for none beside such a letter; leave any form
    // of a digit.
    #[test]
    fn words_are_spelt_as_they_are() {
        let of = |name: &str| shown(OsStr::new(name));
        for name in [
            "می\u{200c}خواهم.txt",
            "क्\u{200d}ष",
            "അവന്\u{200d}.txt",
            "👩\u{200d}💻.png",
            "❤\u{fe0f}\u{200d}🔥",
            "1\u{fe0f}\u{20e3}",
            "葛\u{e0100}",
            "two words",
        ] {
            assert_eq!(of(name), name);
        }
        assert_eq!(of("م\u{200d}"), "م\u{fffd}");
        assert_eq!(of("a1\u{fe0e}.pdf"), "a1\u{fffd}.pdf");
        assert_eq!(of("a1\u{fe0f}.pdf"), "a1\u{fffd}.pdf");
        assert_eq!(of("1\u{fe0e}\u{20e3}"), "1\u{fffd}\u{20e3}");
        assert_eq!(of("م\u{200d}\u{200d}م"), "م\u{fffd}\u{fffd}م");
        assert_eq!(of("م\u{61c}\u{200c}م"), "م\u{fffd}\u{fffd}م");
        assert_eq!(of("😀\u{fe0f}\u{fe0f}"), "😀\u{fe0f}\u{fffd}");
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
