//! What a file is, as far as its name says. Its content is not looked at.

use std::ffi::OsStr;
use std::path::Path;

/// What there is to say of a file by its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kind {
    /// What it is called in the table.
    pub name: &'static str,
    /// Its icon in the theme.
    pub icon: &'static str,
}

const fn kind(name: &'static str, icon: &'static str) -> Kind {
    Kind { name, icon }
}

pub const FOLDER: Kind = kind("Folder", "folder");
/// A pipe, a socket or a device: nothing to look into.
pub const SPECIAL: Kind = kind("Special file", "text-x-generic");
/// A link to nothing.
pub const BROKEN: Kind = kind("Broken link", "text-x-generic");
/// One that leads to something not known, or not yet.
pub const LINK: Kind = kind("Link", "text-x-generic");
pub const UNKNOWN: Kind = kind("File", "text-x-generic");
pub const PICTURE: Kind = kind("Picture", "image-x-generic");
const TEXT: Kind = kind("Text", "text-x-generic");
const SOURCE: Kind = kind("Source code", "text-x-script");
const PAGE: Kind = kind("Web page", "text-html");
const DOCUMENT: Kind = kind("Text document", "x-office-document");
const PDF: Kind = kind("PDF", "x-office-document");
const BOOK: Kind = kind("Book", "x-office-document");
const TABLE: Kind = kind("Spreadsheet", "x-office-spreadsheet");
const SLIDES: Kind = kind("Presentation", "x-office-presentation");
const DRAWING: Kind = kind("Drawing", "x-office-drawing");
const MUSIC: Kind = kind("Music", "audio-x-generic");
const VIDEO: Kind = kind("Video", "video-x-generic");
const ARCHIVE: Kind = kind("Archive", "package-x-generic");
const DISC: Kind = kind("Disc image", "package-x-generic");
const PROGRAM: Kind = kind("Program", "application-x-executable");
const SHORTCUT: Kind = kind("Program shortcut", "application-x-executable");
const FONT: Kind = kind("Font", "font-x-generic");

/// By the ending, in small letters.
const ENDINGS: &[(Kind, &[&str])] = &[
    (
        PICTURE,
        &[
            "avif", "bmp", "gif", "heic", "ico", "jpeg", "jpg", "jxl", "png", "svg", "tif", "tiff",
            "webp",
        ],
    ),
    (TEXT, &["cfg", "conf", "csv", "ini", "log", "md", "txt"]),
    (
        SOURCE,
        &[
            "c", "cpp", "cs", "css", "go", "h", "hpp", "java", "js", "json", "kt", "lua", "php",
            "pl", "py", "rb", "rs", "sh", "sql", "swift", "toml", "ts", "xml", "yaml", "yml",
        ],
    ),
    (PAGE, &["htm", "html", "xhtml"]),
    (DOCUMENT, &["doc", "docx", "odt", "rtf", "tex"]),
    (PDF, &["pdf"]),
    (BOOK, &["azw3", "epub", "mobi"]),
    (TABLE, &["ods", "xls", "xlsx"]),
    (SLIDES, &["odp", "ppt", "pptx"]),
    (DRAWING, &["odg", "xcf"]),
    (
        MUSIC,
        &[
            "aac", "flac", "m4a", "mid", "mp3", "oga", "ogg", "opus", "wav", "wma",
        ],
    ),
    (
        VIDEO,
        &[
            "avi", "m4v", "mkv", "mov", "mp4", "mpeg", "mpg", "ogv", "webm", "wmv",
        ],
    ),
    (
        ARCHIVE,
        &["7z", "bz2", "gz", "rar", "tar", "tgz", "xz", "zip", "zst"],
    ),
    (DISC, &["img", "iso"]),
    (
        PROGRAM,
        &["appimage", "bat", "deb", "exe", "jar", "msi", "rpm", "run"],
    ),
    (SHORTCUT, &["desktop"]),
    (FONT, &["otf", "ttc", "ttf", "woff", "woff2"]),
];

/// What a file of this name is.
#[must_use]
pub fn of(name: &OsStr) -> Kind {
    let ending = Path::new(name).extension().and_then(OsStr::to_str);
    let Some(ending) = ending.map(str::to_ascii_lowercase) else {
        return UNKNOWN;
    };
    let mut all = ENDINGS.iter();
    let found = all.find(|(_, endings)| endings.contains(&&*ending));
    found.map_or(UNKNOWN, |(kind, _)| *kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mutation check: mind the case of the ending.
    #[test]
    fn the_ending_says_what_it_is() {
        let of = |name: &str| of(OsStr::new(name)).name;
        assert_eq!(of("beach.JPG"), "Picture");
        assert_eq!(of("a.tar.gz"), "Archive");
        assert_eq!(of("Makefile"), "File");
        assert_eq!(of(".png"), "File");
        assert_eq!(of("holiday.pdf.exe"), "Program");
    }

    /// None is in two of the lists.
    #[test]
    fn each_ending_is_there_once() {
        let mut all: Vec<_> = ENDINGS.iter().flat_map(|(_, all)| all.iter()).collect();
        let count = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), count);
    }
}
