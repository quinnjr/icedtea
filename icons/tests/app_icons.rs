//! The shared table, drawn straight from the resolver.

#[path = "support/app_icon_cases.rs"]
mod cases;

use icedtea_icons::desktop::AppIcon;
use icedtea_icons::{Palette, Rgba, render};

// Mutation check: each case's comment in the table names its rule; drop the
// rule from `AppIcons::resolve` (or `resample`) and that case fails.
#[test]
fn every_app_has_the_icon_the_table_says() {
    let dir = tempfile::tempdir().expect("tempdir");
    cases::write_entries(dir.path());
    let mut icons = cases::app_icons(dir.path());
    let palette = Palette::for_color(Rgba {
        r: 1.0,
        g: 1.0,
        b: 0.0,
        a: 1.0,
    });
    for case in cases::CASES {
        let image = match icons.icon_for(case.id) {
            AppIcon::Named(name) => icons.theme().render(&name, 16, 1, false, &palette),
            AppIcon::Path(path) => icons.theme().render_path(path, 16, 1, false, &palette),
        };
        let pixels = render::premultiplied_rgba(&image.expect("drawn")).expect("pixels");
        cases::check(case, [255, 255, 0], |x, y| {
            let at = ((y * 16.0) as usize * 16 + (x * 16.0) as usize) * 4;
            pixels[at..at + 4].try_into().expect("a pixel")
        });
    }
}
