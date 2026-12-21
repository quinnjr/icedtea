//! Icons for the title bars the compositor draws: each window's app icon and
//! the button symbols, looked up exactly as the shell does (`icedtea-icons`).

use std::collections::HashMap;

use icedtea_icons::desktop::{AppIcon, AppIcons, has_icon};
use icedtea_icons::{IconTheme, Palette, Rgba, render};

/// The size every title-bar icon is drawn at, in px.
pub const ICON_PX: i32 = 16;

/// The most app ids remembered. App ids are client strings, and a client may
/// change its own as often as it likes.
const MAX_APPS: usize = 256;

/// Where the desktop entries and the icon theme are read from.
type Source = Box<dyn Fn() -> (AppIcons, IconTheme) + Send>;

/// The icon theme and the app icons resolved from it so far. Nothing is read
/// from disk until the first title bar needs an icon.
pub struct TitleIcons {
    source: Source,
    loaded: Option<(AppIcons, IconTheme)>,
    apps: HashMap<String, AppIcon>,
}

impl TitleIcons {
    #[must_use]
    pub fn new(source: Source) -> TitleIcons {
        TitleIcons {
            source,
            loaded: None,
            apps: HashMap::new(),
        }
    }

    /// The session's own application dirs and icon theme.
    #[must_use]
    pub fn from_env() -> TitleIcons {
        TitleIcons::new(Box::new(|| (AppIcons::from_env(), IconTheme::from_env())))
    }

    /// Forget everything read so far: the theme may have changed.
    pub fn refresh(&mut self) {
        self.loaded = None;
        self.apps.clear();
    }

    /// Forget one app's icon, so an app that was updated while closed has
    /// its new icon when it opens again.
    pub fn forget_app(&mut self, app_id: &str) {
        self.apps.remove(app_id);
    }

    /// The icon of the app a window reports as `app_id`.
    pub fn app_icon(&mut self, app_id: &str) -> AppIcon {
        if let Some(icon) = self.apps.get(app_id) {
            return icon.clone();
        }
        let (apps, theme) = self.loaded.get_or_insert_with(&self.source);
        let icon = apps.icon_for(app_id, theme);
        if self.apps.len() >= MAX_APPS {
            self.apps.clear();
        }
        self.apps.insert(app_id.to_owned(), icon.clone());
        icon
    }

    /// `icon` as `ICON_PX` square premultiplied RGBA, a symbolic one in the
    /// color `fg` (its alpha included). `None` when the theme has no such
    /// icon or it cannot be drawn.
    pub fn pixels(&mut self, icon: &AppIcon, fg: [u8; 4]) -> Option<Vec<u8>> {
        let (_, theme) = self.loaded.get_or_insert_with(&self.source);
        let [r, g, b, _] = fg.map(|c| f32::from(c) / 255.0);
        let palette = Palette::for_color(Rgba { r, g, b, a: 1.0 });
        let px = ICON_PX.unsigned_abs();
        match icon {
            AppIcon::Named(name) => {
                // `render` draws `image-missing` for a name it cannot find,
                // where a title bar has a better answer: a glyph, or nothing.
                if !has_icon(theme, name) {
                    return None;
                }
                let image = theme.render(name, px, 1, false, &palette)?;
                let mut pixels = render::premultiplied_rgba(&image)?;
                if name.ends_with("-symbolic") {
                    fade(&mut pixels, fg[3]);
                }
                Some(pixels)
            }
            AppIcon::Path(path) => {
                let image = theme.render_path(path.clone(), px, 1, false, &palette)?;
                render::premultiplied_rgba(&image)
            }
        }
    }
}

/// Scale premultiplied pixels to `alpha`.
fn fade(pixels: &mut [u8], alpha: u8) {
    for channel in pixels {
        let scaled = u16::from(*channel) * u16::from(alpha) / 255;
        *channel = u8::try_from(scaled).unwrap_or(u8::MAX);
    }
}

/// Copy the `ICON_PX` square `icon` into the `width x height` buffer `into`
/// with its corner at `(x, y)`, clipped to the buffer.
pub fn blit(into: &mut [u8], (width, height): (i32, i32), icon: &[u8], (x, y): (i32, i32)) {
    for row in 0..ICON_PX {
        for col in 0..ICON_PX {
            let (tx, ty) = (x + col, y + row);
            if tx < 0 || ty < 0 || tx >= width || ty >= height {
                continue;
            }
            let from = ((row * ICON_PX + col) * 4) as usize;
            let to = ((ty * width + tx) * 4) as usize;
            if let (Some(to), Some(from)) = (into.get_mut(to..to + 4), icon.get(from..from + 4)) {
                to.copy_from_slice(from);
            }
        }
    }
}
