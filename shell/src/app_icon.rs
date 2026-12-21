//! App icons for the bar: which icon each window's and pin's app has.
//!
//! `view` is a pure function of the model, and resolving an app reads the
//! application dirs, so `update` resolves the apps on the bar when they
//! change and `view` only looks them up.

use std::collections::HashMap;

use icedtea_ui::icons::IconTheme;
use icedtea_ui::icons::desktop::{AppIcon, AppIcons, GENERIC_APP_ICON, has_icon};
use icedtea_ui::view::View;
use icedtea_ui::view::builders::{ImageExt, image_named};

/// The Start logo's icon name (`shell/data/icons/`).
pub const START_ICON: &str = "icedtea-start-symbolic";

/// The desktop entries and the icon theme, for resolving app ids.
pub struct IconSource {
    apps: AppIcons,
    theme: IconTheme,
}

impl IconSource {
    #[must_use]
    pub fn new(apps: AppIcons, theme: IconTheme) -> IconSource {
        IconSource { apps, theme }
    }

    /// The session's own application dirs and icon theme.
    #[must_use]
    pub fn from_env() -> IconSource {
        IconSource::new(AppIcons::from_env(), IconTheme::from_env())
    }

    /// Whether the theme has an icon called `name`.
    pub fn has(&mut self, name: &str) -> bool {
        has_icon(&mut self.theme, name)
    }
}

/// The icon of every app on the bar, by app id.
#[derive(Default)]
pub struct BarIcons {
    source: Option<IconSource>,
    resolved: HashMap<String, AppIcon>,
    logo: bool,
}

impl BarIcons {
    #[must_use]
    pub fn new(mut source: IconSource) -> BarIcons {
        BarIcons {
            logo: source.has(START_ICON),
            source: Some(source),
            resolved: HashMap::new(),
        }
    }

    /// Whether the Start logo is installed.
    #[must_use]
    pub fn has_logo(&self) -> bool {
        self.logo
    }

    /// Keep exactly the icons of `apps`: resolve the new ones, forget the
    /// ones that left. An app that was updated has its new icon the next
    /// time it opens.
    pub fn sync<'a>(&mut self, apps: impl Iterator<Item = &'a str>) {
        let Some(source) = self.source.as_mut() else {
            return;
        };
        let mut next = HashMap::new();
        for app in apps {
            if next.contains_key(app) {
                continue;
            }
            let icon = self
                .resolved
                .remove(app)
                .unwrap_or_else(|| source.apps.icon_for(app, &mut source.theme));
            next.insert(app.to_owned(), icon);
        }
        self.resolved = next;
    }

    /// The `px`-sized icon of `app`: the generic one until it is resolved.
    #[must_use]
    pub fn image<Msg: Clone + 'static>(&self, app: &str, px: i32) -> View<Msg> {
        match self.resolved.get(app) {
            Some(AppIcon::Named(name)) => image_named(name),
            Some(AppIcon::Path(path)) => image_named(GENERIC_APP_ICON).file(path),
            None => image_named(GENERIC_APP_ICON),
        }
        .pixel_size(px)
    }
}
