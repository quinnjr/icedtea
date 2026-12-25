//! One table of apps and what their icon looks like, for everything that
//! draws app icons: the taskbar, the Start menu and the title bars each
//! include this file and draw every case, so they cannot disagree.

use std::path::{Path, PathBuf};

use icedtea_icons::IconTheme;
use icedtea_icons::desktop::AppIcons;

/// An app, and the icon it must have.
pub struct Case {
    /// The desktop id, and the window's app id.
    pub id: &'static str,
    /// The `Icon=` value; `FILES` stands for the dir of loose files.
    icon: &'static str,
    /// The colour in the middle; `None` for the text colour.
    pub middle: Option<[u8; 3]>,
    /// Whether the icon reaches the top edge, as a square one does.
    pub square: bool,
}

const THEMED: Option<[u8; 3]> = Some([0xc0, 0, 0]);
const GENERIC: Option<[u8; 3]> = Some([0, 0xa0, 0]);

const fn case(id: &'static str, icon: &'static str, middle: Option<[u8; 3]>) -> Case {
    Case {
        id,
        icon,
        middle,
        square: true,
    }
}

pub const CASES: &[Case] = &[
    case("named", "themed", THEMED),
    // Old entries name the file, not the icon.
    case("named-png", "themed.png", THEMED),
    case("named-svg", "themed.SVG", THEMED),
    // An absolute path is that file, in its own colours.
    case("path", "FILES/colour.svg", Some([0, 0, 0xc0])),
    // Only a symbolic file takes the text's.
    case("path-symbolic", "FILES/mono-symbolic.svg", None),
    Case {
        square: false,
        ..case("path-wide", "FILES/wide.png", Some([0xe0, 0x80, 0]))
    },
    // Nothing decodes an `.xpm`: it is no icon, nor does it hide one.
    case("xpm", "old", GENERIC),
    case("path-xpm", "FILES/old.xpm", GENERIC),
    case("xpm-and-png", "mixed", Some([0, 0x80, 0x80])),
    case("absent", "no-such-icon", GENERIC),
    case("path-gone", "FILES/no-such-file.png", GENERIC),
    case("path-broken", "FILES/broken.png", GENERIC),
    // The theme has an icon called like the app.
    case("by-id", "no-such-icon", Some([0x80, 0, 0x80])),
    // So it has when the names differ by case.
    case("By-ID", "no-such-icon", Some([0x80, 0, 0x80])),
    // Listed, but not to be drawn: a broken file, and one lookup never finds.
    case("broken", "themed-broken", GENERIC),
    case("upper", "upper", GENERIC),
    // The first of two values counts.
    case("twice", "themed\nIcon=old", THEMED),
    // The user's copy is without an icon: the system's does not stand in.
    case("user-copy", "", GENERIC),
];

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../icons/tests/fixtures/app-icons")
}

/// The table's icon theme.
pub fn theme() -> IconTheme {
    IconTheme::with_name_and_roots("hicolor", vec![fixtures().join("icons")])
}

/// The application dirs under `dir`, the user's first.
pub fn dirs(dir: &Path) -> Vec<PathBuf> {
    vec![dir.to_path_buf(), dir.join("system")]
}

/// Every app's desktop entry, written to `dir`.
pub fn write_entries(dir: &Path) {
    let files = fixtures().join("files");
    for case in CASES {
        let icon = case.icon.replace("FILES", &files.to_string_lossy());
        let text = format!(
            "[Desktop Entry]\nType=Application\nName={0}\nExec={0}\nIcon={icon}\n",
            case.id
        );
        std::fs::write(dir.join(format!("{}.desktop", case.id)), text).expect("write an entry");
    }
    let system = dir.join("system");
    std::fs::create_dir_all(&system).expect("the system's dir");
    std::fs::write(
        system.join("user-copy.desktop"),
        "[Desktop Entry]\nName=System\nExec=system\nIcon=themed\n",
    )
    .expect("write an entry");
}

/// The resolver over [`write_entries`]'s `dir` and [`theme`].
pub fn app_icons(dir: &Path) -> AppIcons {
    AppIcons::new(dirs(dir), theme())
}

/// Check one drawn case: `pixel(x, y)` is its RGBA at a place given in
/// fractions of the icon, and `text` the colour of the text around it.
pub fn check(case: &Case, text: [u8; 3], pixel: impl Fn(f32, f32) -> [u8; 4]) {
    let near = |got: [u8; 4], want: [u8; 3]| {
        got[3] > 250
            && got
                .iter()
                .zip(want)
                .all(|(got, want)| got.abs_diff(want) <= 3)
    };
    let (middle, want) = (pixel(0.5, 0.5), case.middle.unwrap_or(text));
    assert!(near(middle, want), "{}: {middle:?}, not {want:?}", case.id);
    let top = pixel(0.5, 0.05);
    assert_eq!(near(top, want), case.square, "{}: {top:?} on top", case.id);
}
