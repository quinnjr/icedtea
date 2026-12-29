//! The page called Themes: what programs that are not ours look like, and the icons and the
//! pointer of all. Each list has what is installed, after what there is without a choice.
//!
//! It says what a choice reaches, as that is not everything: see [`REACHES`].

use icedtea_registry_schema::ColorScheme;
use icedtea_registry_schema::themes::{CURSOR_SIZES, DEFAULT_CURSOR_SIZE, FONT_SIZES};
use icedtea_ui::css::value::Rgba;
use icedtea_ui::icons::installed::{Colours, GtkTheme, Named, OWN_THEME};
use icedtea_ui::layout::{Align, Rect};
use icedtea_ui::paint::fill_paint;
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{self as w, BoxExt, DrawingAreaExt, DropDownExt, SpinButtonExt};
use icedtea_ui::widgets::image::{ImageExt, image_named};
use icedtea_ui::widgets::picture::picture_sized;
use icedtea_ui::widgets::types::Orientation;

use crate::app::{Msg, SettingsModel};
use crate::pages::{body, column, group, row, text};
use crate::themes::{ICON_PX, Listed};

/// What a choice of the theme and the font reaches.
pub const REACHES: &str = "Programs made with GTK 3 or GTK 4 follow the theme. Those made with \
                           libadwaita, as most of GNOME's, have a look of their own and take only \
                           the font and the icons. Programs that run under X11 take none of this.";

/// What there is to say where no GTK theme is installed.
const NONE_INSTALLED: &str = "No others are installed. They go in ~/.local/share/themes, or come \
                              as packages of your distribution";

/// The same before it is known what there is.
const LOOKING: &str = "Looking for what is installed…";

/// The same if that is not known after a while. It may be yet.
const UNKNOWN: &str = "It isn't known what is installed: a folder may be on a disk that doesn't \
                       answer";

/// What there is to say of GTK's own theme.
const OWN: &str = "Light or dark as the mode is";

/// The same where none is chosen.
const NOT_CHOSEN: &str = "Adwaita, light or dark as the mode is, if no other program has set a \
                          theme for GNOME";

/// The same of the pointer.
pub const POINTER_REACHES: &str = "The pointer changes at once over the desktop and in programs \
                                   that leave it to the desktop. Others that run may need to be \
                                   started again. On a display that is scaled, some programs \
                                   keep the usual size.";

/// The sizes of the pointer that are listed.
const SIZES: [u32; 5] = [24, 32, 48, 64, 96];

/// The longest name in a list, and one with more after it, in digits: the smallest window has room
/// for no more, and a list is as wide as its longest line.
const LONGEST: f32 = 28.0;
const LONGEST_BEFORE: f32 = 16.0;

/// How large the picture of a GTK theme is, in px.
const PICTURE: (i32, i32) = (150, 56);

/// A change on this page. It has what was chosen, and not its place in a list, which may be
/// another by now.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    Gtk(Option<String>),
    Icons(Option<String>),
    Cursor(Option<String>),
    CursorSize(Option<u32>),
    Font(Option<String>),
    FontSize(f64),
}

/// Fold `edit` into the settings.
pub fn edit(m: &mut SettingsModel, edit: Edit) {
    let themes = &mut m.model.working.themes;
    match edit {
        Edit::Gtk(name) => themes.gtk = name,
        Edit::Icons(name) => themes.icons = name,
        Edit::Cursor(name) => themes.cursor = name,
        Edit::CursorSize(size) => {
            let (least, most) = CURSOR_SIZES.into_inner();
            themes.cursor_size = size.map(|size| size.clamp(least, most));
        }
        Edit::Font(name) => themes.font = name,
        Edit::FontSize(size) => {
            let (least, most) = FONT_SIZES.into_inner();
            // Not a number is the least, as a cast makes it 0.
            themes.font_size = (size.round() as u32).clamp(least, most);
        }
    }
}

/// `text`, cut to the room that `longest` digits take. How wide it is, is only guessed.
fn short(text: &str, longest: f32) -> String {
    let mut width = 0.0;
    let is_in = |c: &char| {
        width += match c {
            '@' | '%' | 'm' | 'w' | 'A'..='Z' => 1.7,
            ' '..='~' => 1.0,
            _ => 2.0,
        };
        width <= longest
    };
    let kept: String = text.chars().take_while(is_in).collect();
    match kept.len() == text.len() {
        true => kept,
        false => format!("{}…", kept.trim_end()),
    }
}

/// A list with `usual`, which is no choice, and then `all`, each a value and what it is called.
/// What is chosen is listed though it is not there, after which it says so once that `is_known`.
fn list(
    id: &str,
    usual: &str,
    mut all: Vec<(String, String)>,
    chosen: Option<&str>,
    is_known: bool,
    edit: fn(Option<String>) -> Edit,
) -> View<Msg> {
    if let Some(chosen) = chosen.filter(|chosen| all.iter().all(|(value, _)| value != chosen)) {
        let name = match is_known {
            true => format!("{} (not installed)", short(chosen, LONGEST_BEFORE)),
            false => short(chosen, LONGEST),
        };
        all.push((chosen.to_string(), name));
    }
    let at = all.iter().position(|(value, _)| Some(&**value) == chosen);
    let (values, names): (Vec<_>, Vec<_>) = all.into_iter().unzip();
    let names: Vec<&str> = [usual]
        .into_iter()
        .chain(names.iter().map(|it| &**it))
        .collect();
    w::drop_down(&names)
        .selected(at.map_or(0, |at| at + 1))
        .id(id)
        .halign(Align::Start)
        .on_selected(move |index| {
            let value = index.checked_sub(1).and_then(|at| values.get(at));
            Msg::Themed(edit(value.cloned()))
        })
}

/// What the GTK themes are called. One with a dark one for the dark mode is both.
fn gtk_names(all: &[GtkTheme]) -> Vec<(String, String)> {
    let of = |theme: &GtkTheme| {
        let name = match theme.dark_one(all) {
            None if theme.name == OWN_THEME => format!("{OWN_THEME}, light and dark"),
            Some(_) => format!("{}, light and dark", short(&theme.name, LONGEST_BEFORE)),
            None => short(&theme.name, LONGEST),
        };
        (theme.name.clone(), name)
    };
    all.iter().map(of).collect()
}

/// What the others are called: by what they say, and by their dirs where two say the same.
fn names(all: &[Named]) -> Vec<(String, String)> {
    let of = |theme: &Named| {
        let is_same = |other: &&Named| other.title == theme.title;
        let title = match all.iter().filter(is_same).count() {
            0 | 1 => &theme.title,
            _ => &theme.name,
        };
        (theme.name.clone(), short(title, LONGEST))
    };
    all.iter().map(of).collect()
}

/// What there is to say of the GTK theme that is chosen.
fn gtk_note(m: &SettingsModel, listed: Option<&Listed>) -> String {
    let Some(listed) = listed else {
        let is_coming = m.awaits_themes();
        return if is_coming { LOOKING } else { UNKNOWN }.to_string();
    };
    let all = &listed.installed.gtk;
    let Some(chosen) = &m.model.working.themes.gtk else {
        return match all.iter().all(|theme| theme.name == OWN_THEME) {
            true => NONE_INSTALLED.to_string(),
            false => NOT_CHOSEN.to_string(),
        };
    };
    if chosen == OWN_THEME {
        return OWN.to_string();
    }
    let Some(theme) = all.iter().find(|theme| theme.name == *chosen) else {
        return format!("It is gone. {NOT_CHOSEN}");
    };
    let mode = match theme.dark_one(all) {
        Some(dark) => format!("{} in the dark mode", dark.name),
        None => "The same in both modes".to_string(),
    };
    let only = match (theme.three, theme.four) {
        (true, true) => "",
        (true, false) => ". Only for GTK 3: GTK 4 programs have their usual look",
        (false, _) => ". Only for GTK 4: GTK 3 programs have their usual look",
    };
    format!("{mode}{only}")
}

/// The colours of GTK's own theme.
fn own_colours(scheme: ColorScheme) -> Colours {
    match scheme {
        ColorScheme::Light => Colours {
            background: [0xf6, 0xf5, 0xf4],
            text: [0x2e, 0x34, 0x36],
            view: [0xff; 3],
            accent: [0x35, 0x84, 0xe4],
        },
        ColorScheme::Dark => Colours {
            background: [0x35, 0x35, 0x35],
            text: [0xee, 0xee, 0xec],
            view: [0x2d, 0x2d, 0x2d],
            accent: [0x15, 0x53, 0x9e],
        },
    }
}

/// A small window in `colours`: a title bar, a list with one row chosen, and a button.
fn gtk_picture(colours: Colours) -> View<Msg> {
    let Colours {
        background,
        text,
        view,
        accent,
    } = colours;
    let paint = |colour: [u8; 3]| {
        let [r, g, b] = colour.map(|channel| f32::from(channel) / 255.0);
        fill_paint(Rgba { r, g, b, a: 1.0 })
    };
    let (width, height) = PICTURE;
    // In px from the top left corner of the frame, and the last three in the list.
    let parts = [
        ((54.0, 6.0, 42.0, 4.0), text),
        ((8.0, 16.0, 84.0, 33.0), view),
        ((8.0, 16.0, 84.0, 11.0), accent),
        ((14.0, 32.0, 50.0, 3.0), text),
        ((14.0, 41.0, 36.0, 3.0), text),
        ((102.0, 36.0, 40.0, 13.0), accent),
    ];
    w::drawing_area(move |canvas, rect, _cx| {
        let whole = Rect::new(rect.x, rect.y, width as f32, height as f32);
        let (edge, fill) = (paint(text), paint(background));
        icedtea_ui::scale::draw_framed(canvas, &whole, 1.0, &edge, &fill);
        for ((x, y, width, height), colour) in parts {
            let part = Rect::new(rect.x + x, rect.y + y, width, height);
            // The lines of text are as thick as each other.
            let draw = match height < 5.0 {
                true => icedtea_ui::scale::draw_line,
                false => icedtea_ui::scale::draw_rect,
            };
            draw(canvas, &part, &paint(colour));
        }
    })
    .content_width(width)
    .content_height(height)
    .halign(Align::Start)
    .id("themes_gtk_picture")
}

/// The room for a picture that is still to come, or the page would move under the pointer.
fn room_for_picture(height: i32) -> View<Msg> {
    let room = w::drawing_area(|_, _, _| {});
    room.content_width(1).content_height(height)
}

/// `control` over the picture of what is chosen in it, if there is one.
fn pictured(name: &str, control: View<Msg>, picture: Option<View<Msg>>) -> View<Msg> {
    let control = control.accessible_name(name);
    column([control].into_iter().chain(picture)).spacing(8)
}

/// The page called Themes. While another is shown there is nothing in it: the lists may be long.
#[must_use]
pub fn view(m: &SettingsModel) -> View<Msg> {
    let page = body(
        "Themes",
        match m.page {
            crate::pages::PageId::Themes => groups(m),
            _ => Vec::new(),
        },
    );
    page.id("themes")
}

fn groups(m: &SettingsModel) -> Vec<View<Msg>> {
    let themes = &m.model.working.themes;
    let answer = m.themes_found();
    let listed = m.themes_listed();
    let is_known = listed.is_some();
    // Not before the lists are whole: they would change under the pointer.
    let is_ready = !m.awaits_themes();
    let is_coming = m.awaits_pictures();
    let room = |height| is_coming.then(|| room_for_picture(height));
    // Each picture stays while it is of what is chosen, or the page would jump at every look.
    let scheme = m.model.working.appearance.color_scheme;
    let of_gtk = answer.filter(|it| it.wanted.themes.gtk == themes.gtk);
    let of_gtk = of_gtk.filter(|it| it.wanted.scheme == scheme);
    let of_icons = answer.filter(|it| it.wanted.themes.icons == themes.icons);
    let of_cursor = answer.filter(|it| it.wanted.themes.cursor == themes.cursor);
    let of = |all: fn(&Listed) -> Vec<(String, String)>| listed.map(all).unwrap_or_default();

    let gtk = list(
        "themes_gtk",
        "Default",
        of(|listed| gtk_names(&listed.installed.gtk)),
        themes.gtk.as_deref(),
        is_known,
        Edit::Gtk,
    );
    let picture = match themes.gtk.as_deref() {
        None | Some(OWN_THEME) => Some(gtk_picture(own_colours(scheme))),
        Some(name) => match of_gtk {
            None => room(PICTURE.1),
            Some(it) => {
                let is_it = |theme: &GtkTheme| theme.name == name;
                let is_there = listed.is_some_and(|it| it.installed.gtk.iter().any(is_it));
                // Of one that is gone there is enough said.
                let none = || text("No preview").class("note").id("themes_gtk_no_picture");
                let picture = it.pictures.colours.map(gtk_picture);
                picture.or_else(|| is_there.then(none))
            }
        },
    };
    let gtk = pictured("GTK theme", gtk.sensitive(is_ready), picture);
    let font = list(
        "themes_font",
        "Default",
        of(|listed| {
            listed
                .fonts
                .iter()
                .map(|font| (font.clone(), short(font, LONGEST)))
                .collect()
        }),
        themes.font.as_deref(),
        is_known,
        Edit::Font,
    )
    .sensitive(is_ready);
    let (least, most) = FONT_SIZES.into_inner();
    let font_size = w::spin_button(f64::from(themes.font_size), least.into(), most.into())
        .step(1.0)
        .id("themes_font_size")
        .sensitive(is_ready && themes.font.is_some())
        .on_value_changed(|size| Msg::Themed(Edit::FontSize(size)));
    let mut reaches = vec![REACHES.to_string()];
    if let Some(gtk) = of_gtk.and_then(|it| it.pictures.missing_in_flatpak.as_ref()) {
        reaches.push(format!(
            "Flatpak programs can't see it. They need it as a Flatpak too: \
             org.gtk.Gtk3theme.{}, if there is one.",
            short(gtk, LONGEST)
        ));
    }
    let reaches = text(&reaches.join(" ")).class("note").id("themes_reaches");
    let programs = group(
        "GTK programs",
        [
            row(m.is_narrow, "GTK theme", &gtk_note(m, listed), gtk),
            row(m.is_narrow, "Font", "", font),
            row(
                m.is_narrow,
                "Font size",
                "In points, of a font chosen here",
                font_size,
            ),
            reaches.key("reaches"),
        ],
    );

    let icons = list(
        "themes_icons",
        "Default",
        of(|listed| names(&listed.installed.icons)),
        themes.icons.as_deref(),
        is_known,
        Edit::Icons,
    );
    let samples = of_icons
        .filter(|it| !it.pictures.icons.is_empty())
        .map(|it| {
            let icons = it.pictures.icons.iter().enumerate().map(|(index, file)| {
                let icon = image_named("image-missing").file(file);
                icon.pixel_size(ICON_PX as i32).key(index)
            });
            let icons = w::box_(Orientation::Horizontal, icons).spacing(10);
            icons.halign(Align::Start).id("themes_icons_picture")
        });
    let is_icons_coming = of_icons.is_none() && themes.icons.is_some();
    let samples = samples.or_else(|| room(ICON_PX as i32).filter(|_| is_icons_coming));
    let icons = pictured("Icon theme", icons.sensitive(is_ready), samples);
    let icons = row(
        m.is_narrow,
        "Icon theme",
        "Of the desktop and of programs",
        icons,
    );

    let cursor = list(
        "themes_cursor",
        "Default",
        of(|listed| names(&listed.installed.cursors)),
        themes.cursor.as_deref(),
        is_known,
        Edit::Cursor,
    );
    let size = themes.cursor_size.unwrap_or(DEFAULT_CURSOR_SIZE);
    let picture = of_cursor
        .and_then(|it| it.pictures.pointer.as_ref())
        .map(|pointer| {
            // It is no larger than it was drawn, as it would not be on the screen.
            let side = i32::try_from(size.max(DEFAULT_CURSOR_SIZE)).unwrap_or(i32::MAX);
            let picture = picture_sized(pointer, side, side);
            picture.halign(Align::Start).id("themes_cursor_picture")
        });
    let is_pointer_coming = of_cursor.is_none();
    let picture = picture.or_else(|| {
        let side = i32::try_from(size.max(DEFAULT_CURSOR_SIZE)).unwrap_or(i32::MAX);
        room(side).filter(|_| is_pointer_coming)
    });
    let cursor = pictured("Pointer theme", cursor.sensitive(is_ready), picture);
    let pointer_note = text(POINTER_REACHES)
        .class("note")
        .id("themes_pointer_reaches");
    let pointer = group(
        "Pointer",
        [
            row(m.is_narrow, "Pointer theme", "", cursor),
            row(
                m.is_narrow,
                "Pointer size",
                "In pixels",
                sizes(themes.cursor_size).sensitive(is_ready),
            ),
            pointer_note.key("reaches"),
        ],
    );
    vec![programs, group("Icons", [icons]), pointer]
}

/// The list of the pointer's sizes, with the one that is set though it be another.
fn sizes(chosen: Option<u32>) -> View<Msg> {
    let mut sizes: Vec<u32> = SIZES.into_iter().chain(chosen).collect();
    sizes.sort_unstable();
    sizes.dedup();
    let names: Vec<String> = sizes.iter().map(u32::to_string).collect();
    let names: Vec<&str> = ["Default"]
        .into_iter()
        .chain(names.iter().map(|it| &**it))
        .collect();
    let at = sizes.iter().position(|size| Some(*size) == chosen);
    w::drop_down(&names)
        .selected(at.map_or(0, |at| at + 1))
        .id("themes_cursor_size")
        .on_selected(move |index| {
            let size = index.checked_sub(1).and_then(|at| sizes.get(at));
            Msg::Themed(Edit::CursorSize(size.copied()))
        })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use icedtea_registry_schema::Themes;
    use icedtea_ui::icons::installed::Installed;
    use icedtea_ui::view::{EventKind, Prop, PropName};

    use super::*;
    use crate::app::tests::{TestWorkers, test_model};
    use crate::app::update;
    use crate::ipc::fs::FsRequest;
    use crate::pages::{PageId, find};
    use crate::themes::{Answer, Pictures, Wanted};

    fn named(name: &str, title: &str) -> Named {
        Named {
            name: name.into(),
            title: title.into(),
        }
    }

    fn installed() -> Listed {
        let gtk = |name: &str, three, four| GtkTheme {
            name: name.into(),
            three,
            four,
        };
        Listed {
            installed: Installed {
                gtk: vec![
                    gtk("Adwaita", true, true),
                    gtk("Arc", true, true),
                    gtk("Arc-Dark", true, true),
                    gtk("Old", true, false),
                ],
                icons: vec![
                    named("Papirus", "Papirus"),
                    named("a", "Same"),
                    named("b", "Same"),
                ],
                cursors: vec![named("Bibata", "Bibata Modern")],
            },
            fonts: vec!["Inter".into()],
        }
    }

    /// The page once what is asked for is answered with `listed` and nothing to show.
    fn page(listed: Listed) -> (SettingsModel, TestWorkers) {
        page_with(listed, Pictures::default())
    }

    fn page_with(listed: Listed, pictures: Pictures) -> (SettingsModel, TestWorkers) {
        let (mut m, workers) = test_model();
        go(&mut m, Msg::PageSelected(PageId::Themes.index()));
        answer_with(&mut m, &workers, listed, pictures);
        (m, workers)
    }

    fn go(m: &mut SettingsModel, msg: Msg) {
        crate::app::tests::run_tasks(&update(m, msg));
    }

    /// Everything that is asked for now.
    fn asked(workers: &TestWorkers) -> Vec<Wanted> {
        let all = workers.fs.try_iter().filter_map(|request| match request {
            FsRequest::FindThemes { wanted } => Some(wanted),
            _ => None,
        });
        all.collect()
    }

    fn answer(m: &mut SettingsModel, workers: &TestWorkers, listed: Listed) {
        answer_with(m, workers, listed, Pictures::default());
    }

    fn answer_with(
        m: &mut SettingsModel,
        workers: &TestWorkers,
        listed: Listed,
        pictures: Pictures,
    ) {
        let wanted = asked(workers).pop().expect("it is looked for");
        go(m, Msg::ThemesListed(Arc::new(listed)));
        let pictures = Arc::new(pictures);
        go(m, Msg::ThemesFound(Answer { wanted, pictures }));
    }

    fn choose(m: &mut SettingsModel, id: &str, index: usize) {
        let page = view(m);
        let list = find::by_id(&page, id).expect("the list");
        let msg = list.handlers.fire_index(EventKind::Selected, index);
        go(m, msg.expect("a message"));
    }

    fn rows(m: &SettingsModel, id: &str) -> (Vec<String>, i64) {
        let page = view(m);
        let list = find::by_id(&page, id).expect("the list");
        let Some(Prop::Items(rows)) = list.props.get(PropName::Model) else {
            panic!("{id} has no rows");
        };
        let rows = rows.iter().map(|row| row.text.to_string()).collect();
        (rows, list.props.int(PropName::Selected, -1))
    }

    fn text_of(m: &SettingsModel) -> String {
        find::texts(&view(m)).join("\n")
    }

    // Mutation check: have the frame among the other parts again.
    #[test]
    fn the_picture_of_a_theme_has_an_even_frame() {
        let picture = super::gtk_picture(super::own_colours(super::ColorScheme::Dark));
        crate::pages::appearance::tests::has_an_even_frame(&picture, 3.0);
    }

    // Mutation checks: be one off in either direction; have one list set what another is for;
    // leave out the title that two have; leave out what is chosen and gone.
    #[test]
    fn each_list_has_what_is_installed_and_sets_it() {
        let (mut m, _workers) = page(installed());
        assert_eq!(m.model.working.themes, Themes::default());
        for (id, listed) in [
            (
                "themes_gtk",
                &[
                    "Default",
                    "Adwaita, light and dark",
                    "Arc, light and dark",
                    "Arc-Dark",
                    "Old",
                ][..],
            ),
            ("themes_icons", &["Default", "Papirus", "a", "b"]),
            ("themes_cursor", &["Default", "Bibata Modern"]),
            (
                "themes_cursor_size",
                &["Default", "24", "32", "48", "64", "96"],
            ),
            ("themes_font", &["Default", "Inter"]),
        ] {
            let (rows, at) = rows(&m, id);
            assert_eq!((&rows[..], at), (&listed.map_to_strings()[..], 0), "{id}");
            choose(&mut m, id, listed.len() - 1);
            assert!(m.is_dirty(), "{id}");
        }
        let chosen = Themes {
            gtk: Some("Old".into()),
            icons: Some("b".into()),
            cursor: Some("Bibata".into()),
            cursor_size: Some(96),
            font: Some("Inter".into()),
            ..Themes::default()
        };
        assert_eq!(m.model.working.themes, chosen);
        for id in [
            "themes_gtk",
            "themes_icons",
            "themes_cursor",
            "themes_cursor_size",
            "themes_font",
        ] {
            let (rows, at) = rows(&m, id);
            assert_eq!(at as usize, rows.len() - 1, "{id}");
            choose(&mut m, id, 0);
        }
        assert_eq!(m.model.working.themes, Themes::default());
        // What a list has no row for is no choice.
        choose(&mut m, "themes_gtk", 99);
        assert_eq!(m.model.working.themes, Themes::default());
    }

    trait Strings {
        fn map_to_strings(&self) -> Vec<String>;
    }

    impl Strings for [&str] {
        fn map_to_strings(&self) -> Vec<String> {
            self.iter().map(ToString::to_string).collect()
        }
    }

    /// What was chosen and is gone stays chosen, and is said to be gone; not so before it is
    /// known what there is, and until then nothing can be chosen.
    // Mutation checks: say so at once; have any of the controls on; choose what there is instead.
    #[test]
    fn a_theme_that_is_gone_is_listed_as_such() {
        let (mut m, workers) = test_model();
        m.model.working.themes.gtk = Some("Gone".into());
        m.model.working.themes.cursor_size = Some(40);
        go(&mut m, Msg::PageSelected(PageId::Themes.index()));
        assert_eq!(rows(&m, "themes_gtk").0, ["Default", "Gone"]);
        assert!(text_of(&m).contains(LOOKING));
        let controls = [
            "themes_gtk",
            "themes_font",
            "themes_font_size",
            "themes_icons",
            "themes_cursor",
            "themes_cursor_size",
        ];
        for id in controls {
            assert!(!is_on(&m, id), "{id} is on before its list is whole");
        }
        answer(&mut m, &workers, installed());
        assert!(!text_of(&m).contains(LOOKING));
        let off = controls.iter().filter(|id| !is_on(&m, id));
        // There is no font to be larger.
        assert_eq!(off.collect::<Vec<_>>(), [&"themes_font_size"]);
        let (names, at) = rows(&m, "themes_gtk");
        assert_eq!((&*names[5], at), ("Gone (not installed)", 5));
        assert!(text_of(&m).contains("It is gone"));
        let (sizes, at) = rows(&m, "themes_cursor_size");
        assert_eq!((&*sizes[3], at), ("40", 3));
        assert_eq!(m.model.working.themes.gtk.as_deref(), Some("Gone"));
    }

    // Mutation checks: leave out for which GTK it is, or what the other mode has.
    #[test]
    fn the_page_says_what_a_theme_is_for() {
        let (mut m, _workers) = page(installed());
        assert!(text_of(&m).contains(REACHES) && text_of(&m).contains("Adwaita"));
        choose(&mut m, "themes_gtk", 1);
        assert!(text_of(&m).contains(OWN));
        assert_eq!(m.model.working.themes.gtk.as_deref(), Some(OWN_THEME));
        choose(&mut m, "themes_gtk", 2);
        assert!(text_of(&m).contains("Arc-Dark in the dark mode"));
        choose(&mut m, "themes_gtk", 4);
        let text = text_of(&m);
        assert!(
            text.contains("The same in both modes. Only for GTK 3"),
            "{text}"
        );
        let (m, _workers) = page(Listed::default());
        assert!(text_of(&m).contains(NONE_INSTALLED));
    }

    /// One look at a time, each time that the page is opened and for each other choice, and no
    /// picture of what is not chosen any more.
    // Mutation checks: ask with one under way, or not after it; look with another page open; not
    // again when it is opened again; show the picture of the last theme with the next.
    #[test]
    fn it_is_looked_for_again_when_there_is_reason_to() {
        let colours = own_colours(ColorScheme::Light);
        let (mut m, workers) = test_model();
        go(&mut m, Msg::Narrowed(false));
        assert!(asked(&workers).is_empty(), "on another page");
        go(&mut m, Msg::PageSelected(PageId::Themes.index()));
        go(&mut m, Msg::Themed(Edit::Gtk(Some("Arc".into()))));
        go(&mut m, Msg::Themed(Edit::Gtk(Some("Old".into()))));
        let first = asked(&workers);
        assert_eq!((first.len(), &first[0].themes.gtk), (1, &None));
        let answer = |m: &mut SettingsModel, wanted: Wanted| {
            let pictures = Arc::new(Pictures {
                colours: Some(colours),
                ..Pictures::default()
            });
            go(m, Msg::ThemesFound(Answer { wanted, pictures }));
        };
        let has_picture = |m: &SettingsModel| find::by_id(&view(m), "themes_gtk_picture").is_some();
        answer(&mut m, first[0].clone());
        assert!(!has_picture(&m), "that was of another");
        let next = asked(&workers);
        assert_eq!(next[0].themes.gtk.as_deref(), Some("Old"));
        answer(&mut m, next[0].clone());
        assert!(has_picture(&m) && asked(&workers).is_empty());
        go(&mut m, Msg::Themed(Edit::FontSize(20.0)));
        assert!(asked(&workers).is_empty(), "it shows in no picture");
        go(&mut m, Msg::PageSelected(PageId::Displays.index()));
        assert!(find::by_id(&view(&m), "themes_gtk").is_none());
        go(&mut m, Msg::PageSelected(PageId::Themes.index()));
        assert_eq!(asked(&workers).len(), 1, "something may be installed since");
    }

    fn is_on(m: &SettingsModel, id: &str) -> bool {
        let page = view(m);
        let control = find::by_id(&page, id).expect("it is there");
        control.props.bool(PropName::Sensitive, true)
    }

    /// The lists are on before there are pictures, which have their room by then.
    // Mutation checks: wait for the pictures; leave out the room of any.
    #[test]
    fn the_lists_do_not_wait_for_the_pictures() {
        let (mut m, workers) = test_model();
        m.model.working.themes.gtk = Some("Old".into());
        m.model.working.themes.icons = Some("a".into());
        go(&mut m, Msg::PageSelected(PageId::Themes.index()));
        let height = |m: &SettingsModel| {
            let mut all = vec![view(m)];
            let mut height = 0;
            while let Some(view) = all.pop() {
                if view.kind == icedtea_ui::view::Kind::DrawingArea {
                    height += view.props.int(PropName::HeightRequest, 0);
                }
                all.extend(view.children);
            }
            height
        };
        let rooms = PICTURE.1 + (ICON_PX + DEFAULT_CURSOR_SIZE) as i32;
        assert_eq!(height(&m), i64::from(rooms));
        go(&mut m, Msg::ThemesListed(Arc::new(installed())));
        assert!(is_on(&m, "themes_gtk") && is_on(&m, "themes_cursor_size"));
        assert_eq!(rows(&m, "themes_gtk").0.len(), 5);
        assert_eq!(height(&m), i64::from(rooms));
        assert!(!text_of(&m).contains("No preview"));
        let wanted = asked(&workers).pop().expect("it is looked for");
        let pictures = Arc::default();
        go(&mut m, Msg::ThemesFound(Answer { wanted, pictures }));
        assert_eq!(height(&m), 0, "there are none");
    }

    /// If what is installed does not come, or fails, what is chosen can still be taken back.
    // Mutation checks: do not ask to be woken; leave the page off after that, or after a failure;
    // say that what is chosen is gone; ask again for ever.
    #[test]
    fn the_page_is_not_off_for_good() {
        for fails in [false, true] {
            let (mut m, workers) = test_model();
            m.model.working.themes.gtk = Some("Arc".into());
            let cmd = update(&mut m, Msg::PageSelected(PageId::Themes.index()));
            crate::app::tests::run_tasks(&cmd);
            assert!(!is_on(&m, "themes_gtk") && text_of(&m).contains(LOOKING));
            let wanted = asked(&workers).pop().expect("it is looked for");
            if fails {
                let pictures = Arc::default();
                go(&mut m, Msg::ThemesFound(Answer { wanted, pictures }));
            } else {
                let late = timer(&cmd).expect("it does not wait for ever");
                assert!(matches!(late, Msg::ThemesLate));
                go(&mut m, late);
            }
            assert!(asked(&workers).is_empty(), "once is enough");
            assert!(text_of(&m).contains(UNKNOWN));
            assert_eq!(
                rows(&m, "themes_gtk"),
                (vec!["Default".into(), "Arc".into()], 1)
            );
            for id in ["themes_icons", "themes_cursor", "themes_cursor_size"] {
                assert!(is_on(&m, id), "{id}");
            }
            choose(&mut m, "themes_gtk", 0);
            assert_eq!(m.model.working.themes.gtk, None);
            // It may come after all.
            go(&mut m, Msg::ThemesListed(Arc::new(installed())));
            assert_eq!(rows(&m, "themes_gtk").0.len(), 5);
            assert!(!text_of(&m).contains(UNKNOWN));
        }
    }

    /// What `cmd` is to say after a while.
    fn timer(cmd: &icedtea_ui::view::Cmd<Msg>) -> Option<Msg> {
        match cmd {
            icedtea_ui::view::Cmd::After(_, msg) => Some(msg()),
            icedtea_ui::view::Cmd::Batch(all) => all.iter().find_map(timer),
            _ => None,
        }
    }

    /// Not each sheet says what its colours are.
    // Mutation checks: show nothing; say it of what is gone, or before it is looked for.
    #[test]
    fn it_says_so_where_there_is_no_picture() {
        let says = |m: &SettingsModel| text_of(m).contains("No preview");
        for (name, wanted) in [("Old", true), ("Gone", false), (OWN_THEME, false)] {
            let (mut m, workers) = page(installed());
            go(&mut m, Msg::Themed(Edit::Gtk(Some(name.into()))));
            assert!(!says(&m), "{name} is not looked for yet");
            answer(&mut m, &workers, installed());
            assert_eq!(says(&m), wanted, "{name}");
        }
    }

    /// Another size of the pointer, or another visit, leaves the page as high as it was: what is
    /// further down would else be somewhere else by the time that it is clicked.
    // Mutation checks: show a picture only once all is looked for again; show that of another.
    #[test]
    fn a_picture_stays_while_it_is_of_what_is_chosen() {
        let pixels = icedtea_contract::Pixels::new(1, 1, vec![255; 4]).expect("a pixel");
        let pictures = Pictures {
            pointer: icedtea_ui::widgets::picture::DecodedPicture::from_pixels(pixels, 1),
            icons: vec!["folder.png".into()],
            ..Pictures::default()
        };
        let (mut m, workers) = page_with(installed(), pictures);
        let shows = |m: &SettingsModel| {
            ["themes_icons_picture", "themes_cursor_picture"]
                .map(|id| find::by_id(&view(m), id).is_some())
        };
        go(&mut m, Msg::Themed(Edit::CursorSize(Some(48))));
        assert_eq!(asked(&workers).len(), 1);
        assert_eq!(shows(&m), [true; 2]);
        go(&mut m, Msg::PageSelected(PageId::Displays.index()));
        go(&mut m, Msg::PageSelected(PageId::Themes.index()));
        assert_eq!(shows(&m), [true; 2]);
        go(&mut m, Msg::Themed(Edit::Cursor(Some("Bibata".into()))));
        assert_eq!(shows(&m), [true, false]);
    }

    #[test]
    fn a_font_size_is_one_that_can_be_saved() {
        let (mut m, _workers) = page(installed());
        for (asked, is) in [(0.0, 6), (12.6, 13), (1e9, 32), (f64::NAN, 6)] {
            edit(&mut m, Edit::FontSize(asked));
            assert_eq!(m.model.working.themes.font_size, is);
        }
    }

    /// No name of a theme makes the page wider than the smallest window has room for.
    // Mutation check: do not cut the names.
    #[test]
    fn a_long_name_fits_in_the_smallest_window() {
        let long = "W".repeat(255);
        let mut found = installed();
        found.installed.gtk[0].name = long.clone();
        found.installed.icons[0].title = long.clone();
        found.fonts.push(long.clone());
        let (mut m, _workers) = page(found);
        m.is_narrow = true;
        m.model.working.themes.gtk = Some(long.clone());
        m.model.working.themes.icons = Some("x".repeat(255));
        m.model.working.themes.font = Some(long);
        let probe = crate::app::tests::probe_in(m, crate::app::MIN_SIZE);
        let mut seen = 0;
        for node in probe.root().descendants() {
            let Some(id) = node.id() else { continue };
            if id.as_str().starts_with("themes_") {
                let at = probe.allocation(&node).expect("it is laid out").border_box;
                seen += 1;
                let end = crate::app::MIN_SIZE.0 as f32;
                assert!(at.right() <= end, "{}: {at:?}", id.as_str());
            }
        }
        assert!(seen > 6, "{seen}");
    }
}
