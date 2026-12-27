//! What there is to choose from on the Themes page, and what the chosen ones look like. It is
//! looked for on a thread of its own: it may be on a disk that does not answer.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use icedtea_contract::Pixels;
use icedtea_registry_schema::themes::DEFAULT_CURSOR_SIZE;
use icedtea_registry_schema::{ColorScheme, Themes};
use icedtea_ui::icons::installed::{Colours, Installed, OWN_THEME, ThemeDirs, is_theme_name};
use icedtea_ui::widgets::picture::DecodedPicture;

/// How large the icons in the picture of an icon theme are, in px.
pub const ICON_PX: u32 = 24;

/// The most font families that are listed.
const MAX_FONTS: usize = 2048;

/// What was looked for, which is what the answer is good for.
#[derive(Clone, Debug, PartialEq)]
pub struct Wanted {
    pub themes: Themes,
    pub scheme: ColorScheme,
    /// How often the page was opened: something may have been installed since.
    pub visit: u64,
}

/// What there is to choose from.
#[derive(Clone, Debug, Default)]
pub struct Listed {
    pub installed: Installed,
    pub fonts: Vec<String>,
}

/// What there is to show and say of what is chosen.
#[derive(Clone, Debug, Default)]
pub struct Pictures {
    /// Of the GTK theme that is chosen, in the mode that is.
    pub colours: Option<Colours>,
    /// Files with some icons of the icon theme.
    pub icons: Vec<PathBuf>,
    pub pointer: Option<DecodedPicture>,
    /// The GTK theme that programs are told of, if there are Flatpak programs, for which it is not
    /// there. In the dark mode it may be another than the chosen one.
    pub missing_in_flatpak: Option<String>,
}

/// The answer to a [`Wanted`], after what is [`Listed`].
#[derive(Clone, Debug)]
pub struct Answer {
    pub wanted: Wanted,
    pub pictures: Arc<Pictures>,
}

/// Look for what is installed.
#[must_use]
pub fn list() -> Listed {
    let mut fonts = icedtea_ui::text::font_families();
    fonts.retain(|font| is_theme_name(font));
    fonts.truncate(MAX_FONTS);
    Listed {
        installed: ThemeDirs::from_env().scan(),
        fonts,
    }
}

/// Look at what is chosen.
#[must_use]
pub fn look(wanted: &Wanted) -> Pictures {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let own = home.map(|home| home.join(".local/share/flatpak"));
    let flatpak: Vec<PathBuf> = own.into_iter().chain(["/var/lib/flatpak".into()]).collect();
    look_in(&ThemeDirs::from_env(), &flatpak, wanted)
}

fn look_in(dirs: &ThemeDirs, flatpak: &[PathBuf], wanted: &Wanted) -> Pictures {
    let Themes {
        gtk,
        icons,
        cursor,
        cursor_size,
        ..
    } = &wanted.themes;
    let is_dark = wanted.scheme == ColorScheme::Dark;
    let gtk = gtk.as_deref().and_then(|gtk| dirs.in_mode(gtk, is_dark));
    let icons = icons
        .as_deref()
        .map(|icons| dirs.icon_samples(icons, ICON_PX, 1));
    let size = cursor_size.unwrap_or(DEFAULT_CURSOR_SIZE);
    // Without a choice it is what the distribution has under that name, or a link to it.
    let of = |name: &str| dirs.pointer_picture(name, size);
    let pointer = match cursor {
        Some(cursor) => of(cursor),
        None => of("default").or_else(|| of("Adwaita")),
    };
    let pointer = pointer.and_then(|it| {
        let side = it.width.max(it.height);
        DecodedPicture::from_pixels(Pixels::new(it.width, it.height, it.rgba)?, side)
    });
    Pictures {
        colours: gtk.as_deref().and_then(|gtk| dirs.colours(gtk)),
        icons: icons.unwrap_or_default(),
        pointer,
        // GTK has its own wherever it is.
        missing_in_flatpak: gtk
            .filter(|_| wanted.themes.gtk.as_deref() != Some(OWN_THEME))
            .filter(|gtk| is_missing_in(flatpak, gtk)),
    }
}

/// Whether there are programs in any of these installations of Flatpak, and `theme` in none.
fn is_missing_in(installations: &[PathBuf], theme: &str) -> bool {
    let has_any = |dir: &Path| std::fs::read_dir(dir).is_ok_and(|mut all| all.next().is_some());
    let extension = format!("runtime/org.gtk.Gtk3theme.{theme}");
    let mut all = installations.iter();
    all.clone().any(|at| has_any(&at.join("app"))) && !all.any(|at| at.join(&extension).is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: PathBuf, text: &str) {
        std::fs::create_dir_all(path.parent().expect("in a dir")).expect("its dir");
        std::fs::write(path, text).expect("a file");
    }

    fn wanted(gtk: Option<&str>, scheme: ColorScheme) -> Wanted {
        let themes = Themes {
            gtk: gtk.map(str::to_owned),
            ..Themes::default()
        };
        Wanted {
            themes,
            scheme,
            visit: 1,
        }
    }

    /// The picture is of what programs get, and so of the dark theme in the dark mode.
    // Mutation checks: show that of the chosen one in both; say that Flatpak lacks that one.
    #[test]
    fn the_colours_are_those_of_the_mode() {
        let dir = tempfile::tempdir().expect("a directory");
        for (name, colour) in [("Arc", "white"), ("Arc-Dark", "black")] {
            let names = ["bg", "fg", "base", "selected_bg"];
            let sheet = names.map(|it| format!("@define-color theme_{it}_color {colour};"));
            let path = dir.path().join(name).join("gtk-3.0/gtk.css");
            write(path, &sheet.concat());
        }
        let dirs = ThemeDirs {
            gtk: vec![dir.path().to_owned()],
            ..ThemeDirs::default()
        };
        let of = |gtk, scheme| look_in(&dirs, &[], &wanted(gtk, scheme)).colours;
        let light = of(Some("Arc"), ColorScheme::Light).expect("colours");
        let dark = of(Some("Arc"), ColorScheme::Dark).expect("colours");
        assert_eq!((light.background, dark.background), ([255; 3], [0; 3]));
        assert_eq!(of(None, ColorScheme::Dark), None);
        let flatpak = [dir.path().join("flatpak")];
        write(flatpak[0].join("app/org.example.App/current"), "");
        for (scheme, name) in [(ColorScheme::Light, "Arc"), (ColorScheme::Dark, "Arc-Dark")] {
            let found = look_in(&dirs, &flatpak, &wanted(Some("Arc"), scheme));
            assert_eq!(found.missing_in_flatpak.as_deref(), Some(name));
        }
        assert_eq!(of(Some("Gone"), ColorScheme::Dark), None);
    }

    // Mutation checks: say so where there are no such programs, or where one of the two has it.
    #[test]
    fn flatpak_is_spoken_of_only_where_it_lacks_the_theme() {
        let dir = tempfile::tempdir().expect("a directory");
        let all = ["user", "system"].map(|name| dir.path().join(name));
        assert!(!is_missing_in(&all, "Arc"));
        std::fs::create_dir_all(all[1].join("app")).expect("a dir");
        assert!(!is_missing_in(&all, "Arc"), "there is no program");
        std::fs::create_dir_all(all[1].join("app/org.example.App")).expect("a dir");
        assert!(is_missing_in(&all, "Arc"));
        let extension = all[0].join("runtime/org.gtk.Gtk3theme.Arc");
        std::fs::create_dir_all(extension).expect("a dir");
        assert!(!is_missing_in(&all, "Arc"));
    }
}
