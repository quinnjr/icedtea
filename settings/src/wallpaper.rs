//! The small pictures of the wallpapers on the Appearance page. They are made on a thread of their
//! own: a photo takes a while to decode, and hundreds of megabytes for as long.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::Path;

use icedtea_registry_schema::{ColorScheme, WallpaperSet};
use icedtea_ui::widgets::picture::DecodedPicture;

/// How large that of the user's own picture is on the page. Those of the sets are smaller, in the
/// same shape.
pub const PREVIEW_W: i32 = 144;
pub const PREVIEW_H: i32 = 81;

/// The paths of the wallpapers that come with the desktop, those that are there.
pub type Installed = HashMap<(WallpaperSet, ColorScheme), String>;

/// All of them, where they are looked for.
#[must_use]
pub fn installed() -> Installed {
    let all = WallpaperSet::ALL.into_iter();
    let all = all.flat_map(|set| ColorScheme::ALL.map(|scheme| (set, scheme)));
    all.filter_map(|(set, scheme)| Some(((set, scheme), set.picture(scheme)?)))
        .collect()
}

/// The longest file that is read for it.
const FILE_MAX: u64 = 256 * 1024 * 1024;

/// What there is to say of a wallpaper that is not there any more.
pub const MISSING: &str = "This picture is no longer there";

/// The same of one that is, and that is none.
pub const BROKEN: &str = "This picture can't be shown: it is damaged, or far too large";

/// The picture of the wallpaper at `path`, with enough pixels for a scale of 2, or what is wrong
/// with it.
///
/// # Errors
///
/// [`MISSING`] or [`BROKEN`].
pub fn preview(path: &Path) -> Result<DecodedPicture, String> {
    // Not to wait at a pipe.
    let is_file = std::fs::metadata(path).is_ok_and(|meta| meta.is_file());
    let file = is_file.then(|| std::fs::File::open(path).ok()).flatten();
    let file = file.ok_or(MISSING)?;
    let mut bytes = Vec::new();
    let read = file.take(FILE_MAX + 1).read_to_end(&mut bytes);
    if read.is_err() || bytes.len() as u64 > FILE_MAX {
        return Err(BROKEN.to_string());
    }
    let (width, height) = (PREVIEW_W.unsigned_abs() * 2, PREVIEW_H.unsigned_abs() * 2);
    DecodedPicture::covering(&bytes, width, height).ok_or_else(|| BROKEN.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mutation checks: open what is no file; take what is no image for one that is not there.
    #[test]
    fn a_wallpaper_that_cannot_be_shown_says_why() {
        let dir = tempfile::tempdir().expect("a directory");
        let at = |name: &str| dir.path().join(name);
        let err = |name: &str| preview(&at(name)).err();
        std::fs::write(at("text.png"), "no picture").expect("written");
        let mut mkfifo = std::process::Command::new("mkfifo");
        let made = mkfifo.arg(at("pipe.png")).status().expect("mkfifo runs");
        assert!(made.success());
        assert_eq!(err("gone.png").as_deref(), Some(MISSING));
        assert_eq!(err("pipe.png").as_deref(), Some(MISSING));
        assert_eq!(err("text.png").as_deref(), Some(BROKEN));
        let whole = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../ui/tests/fixtures/images/red-2x2.png"
        );
        let picture = preview(Path::new(whole)).expect("a picture");
        assert_eq!((picture.width(), picture.height()), (2, 1));
    }
}
