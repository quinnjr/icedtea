//! App icons for the bar and the Start menu: which icon each app has, and
//! the view that shows it.
//!
//! `view` is a pure function of the model, and resolving an app reads the
//! application dirs, so `update` resolves the apps on the bar when they
//! change and `view` only looks them up.

use std::collections::{HashMap, HashSet};

use icedtea_ui::icons::desktop::{AppIcon, AppIcons, GENERIC_APP_ICON};
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{ImageExt, image_named};

/// The Start logo's icon name (`shell/data/icons/`).
pub const START_ICON: &str = "icedtea-start-symbolic";

/// `icon` at `px`: the generic app icon until it is resolved.
#[must_use]
pub fn app_image<Msg: Clone + 'static>(icon: Option<&AppIcon>, px: i32) -> View<Msg> {
    match icon {
        Some(AppIcon::Named(name)) => image_named(name),
        Some(AppIcon::Path(path)) => image_named(GENERIC_APP_ICON).file(path),
        None => image_named(GENERIC_APP_ICON),
    }
    .pixel_size(px)
}

/// The icon of every app on the bar, by app id.
#[derive(Default)]
pub struct BarIcons {
    icons: Option<AppIcons>,
    resolved: HashMap<String, AppIcon>,
    /// The windows and pins there were at the last `sync`.
    windows: HashSet<u32>,
    pins: HashSet<String>,
    logo: bool,
}

impl BarIcons {
    #[must_use]
    pub fn new(mut icons: AppIcons) -> BarIcons {
        BarIcons {
            logo: icons.has(START_ICON),
            icons: Some(icons),
            ..BarIcons::default()
        }
    }

    /// Whether the Start logo is installed.
    #[must_use]
    pub fn has_logo(&self) -> bool {
        self.logo
    }

    /// Keep exactly the icons of the apps of `windows` (by window id) and of
    /// the pinned `pins`. A new window or pin is also when to look for apps
    /// and icons installed or updated since: every icon is then resolved
    /// again if there were any.
    pub fn sync<'a>(
        &mut self,
        windows: impl Iterator<Item = (u32, &'a str)> + Clone,
        pins: impl Iterator<Item = &'a str> + Clone,
    ) {
        let Some(icons) = self.icons.as_mut() else {
            return;
        };
        let appeared = windows.clone().any(|(id, _)| !self.windows.contains(&id))
            || pins.clone().any(|pin| !self.pins.contains(pin));
        self.windows = windows.clone().map(|(id, _)| id).collect();
        self.pins = pins.clone().map(str::to_owned).collect();
        if appeared && icons.refresh() {
            self.resolved.clear();
            self.logo = icons.has(START_ICON);
        }
        let mut next = HashMap::new();
        for app in windows.map(|(_, app)| app).chain(pins) {
            if next.contains_key(app) {
                continue;
            }
            let icon = self
                .resolved
                .remove(app)
                .unwrap_or_else(|| icons.icon_for(app));
            next.insert(app.to_owned(), icon);
        }
        self.resolved = next;
    }

    /// The `px`-sized icon of `app`: the generic one until it is resolved.
    #[must_use]
    pub fn image<Msg: Clone + 'static>(&self, app: &str, px: i32) -> View<Msg> {
        app_image(self.resolved.get(app), px)
    }
}

#[cfg(test)]
#[path = "../../icons/tests/support/app_icon_cases.rs"]
pub(crate) mod cases;

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use icedtea_ui::BUNDLED_ADWAITA_LIGHT;
    use icedtea_ui::anim::clock::ManualClock;
    use icedtea_ui::css::cascade::CompiledSheet;
    use icedtea_ui::text::FontDatabase;
    use icedtea_ui::view::app::{App, Frames, ScriptStep};
    use icedtea_ui::view::builders::box_;
    use icedtea_ui::widgets::Orientation;

    use super::*;
    use crate::launcher_view::{LauncherModel, entry_icon};

    const PX: u32 = 24;

    /// No compositor: nothing here launches anything.
    struct NoWm;

    impl crate::compositor_client::CompositorCommands for NoWm {
        fn focus_window(&self, _: u32) {}
        fn close_window(&self, _: u32) {}
        fn set_workspace(&self, _: u32) {}
        fn spawn_app(&self, _: &str) -> bool {
            false
        }
        fn quit(&self) -> bool {
            false
        }
    }

    /// `icons` in a row, drawn from the table's theme in yellow.
    fn drawn<Msg: Clone + 'static>(icons: impl Fn() -> Vec<View<Msg>> + 'static) -> Frames {
        let count = u32::try_from(icons().len()).expect("a few");
        let sheet = format!("{BUNDLED_ADWAITA_LIGHT}\n* {{ color: #ffff00; }}");
        App::new(
            (),
            |(), _| icedtea_ui::view::Cmd::None,
            move |()| box_(Orientation::Horizontal, icons()),
        )
        .with_sheet(CompiledSheet::compile(&sheet))
        .with_fonts(FontDatabase::new())
        .with_icons(cases::theme())
        .run_offscreen(
            (PX * count, PX),
            Rc::new(ManualClock::new()),
            vec![ScriptStep::Capture],
        )
        .expect("a frame")
    }

    fn check_table(frames: &Frames) {
        for (n, case) in (0..).zip(cases::CASES) {
            cases::check(case, [255, 255, 0], |x, y| {
                let at = |f: f32| (f * PX as f32) as u32;
                let (r, g, b, a) = frames
                    .pixel(0, n * PX + at(x), at(y))
                    .expect("inside the frame");
                [r, g, b, a]
            });
        }
    }

    /// The shared table, on the taskbar and in the Start menu.
    // Mutation check: draw a path as `IconRef::Recolor`, or let either one
    // look at `Icon=` itself, and a case fails.
    #[test]
    fn the_taskbar_and_the_menu_draw_the_icons_the_table_says() {
        let dir = tempfile::tempdir().expect("tempdir");
        cases::write_entries(dir.path());
        let px = i32::try_from(PX).expect("small");

        let mut bar = BarIcons::new(cases::app_icons(dir.path()));
        bar.sync(
            (1..).zip(cases::CASES).map(|(id, case)| (id, case.id)),
            std::iter::empty(),
        );
        check_table(&drawn(move || {
            let icons = cases::CASES.iter();
            icons.map(|case| bar.image::<()>(case.id, px)).collect()
        }));

        let mut menu = LauncherModel::new(Rc::new(NoWm));
        menu.dirs = vec![dir.path().to_path_buf()];
        menu.icons = Some(cases::app_icons(dir.path()));
        menu.open();
        check_table(&drawn(move || {
            let entries = cases::CASES
                .iter()
                .map(|case| menu.index.find(case.id).expect("scanned"));
            entries.map(|entry| entry_icon("app", entry, px)).collect()
        }));
    }

    /// A pinned app updated while the session runs has its icon at the next
    /// window, whichever app that is of.
    // Mutation check: keep `resolved` when `refresh` found a change.
    #[test]
    fn a_pinned_app_gets_its_new_icon() {
        let dir = tempfile::tempdir().expect("tempdir");
        cases::write_entries(dir.path());
        let mut bar = BarIcons::new(cases::app_icons(dir.path()));
        let pins = ["absent"];
        bar.sync(std::iter::empty(), pins.into_iter());
        assert_eq!(
            bar.resolved["absent"],
            AppIcon::Named(GENERIC_APP_ICON.into())
        );
        std::fs::write(
            dir.path().join("absent.desktop"),
            "[Desktop Entry]\nName=Absent\nExec=absent\nIcon=themed\n",
        )
        .expect("update the entry");
        bar.sync([(1, "named")].into_iter(), pins.into_iter());
        assert_eq!(bar.resolved["absent"], AppIcon::Named("themed".into()));
    }
}
