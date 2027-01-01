//! What the windows look like: the theme stack with the tokens of the user's mode, and this
//! program's own sheet over it.

use std::cell::RefCell;
use std::rc::Rc;

use icedtea_registry_schema::{Appearance, ColorScheme, Palette, Themes};
use icedtea_ui::app::{ThemeEnv, load_layered_stylesheet};
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::css::parse::{ColorScheme as MediaScheme, parse_stylesheet_with_base};

use crate::core::State;

const STYLE: &str = include_str!("../style.css");

/// What the user has set of it, in icedtea Settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Look {
    pub scheme: ColorScheme,
    pub palette: Palette,
    /// The icon theme.
    pub icons: Option<String>,
}

impl Look {
    pub fn load(
        registry: &icedtea_registry::Registry,
    ) -> Result<Self, icedtea_registry::RegistryError> {
        let appearance = Appearance::load(registry)?;
        Ok(Self {
            scheme: appearance.color_scheme,
            palette: appearance.palette,
            icons: Themes::load(registry)?.icons,
        })
    }
}

/// The theme stack of `env` in `look`, and this program's own sheet on top. `$GTK_THEME` goes over
/// the mode, tokens and all.
#[must_use]
pub fn sheet_in(env: ThemeEnv, look: &Look) -> CompiledSheet {
    let env = ThemeEnv {
        color_scheme: Some(match look.scheme {
            ColorScheme::Light => MediaScheme::Light,
            ColorScheme::Dark => MediaScheme::Dark,
        }),
        ..env
    };
    let media = env.media_env();
    let scheme = match media.color_scheme {
        MediaScheme::Light => ColorScheme::Light,
        MediaScheme::Dark => ColorScheme::Dark,
    };
    let env = ThemeEnv {
        tokens: Some(scheme.css_with(&look.palette)),
        ..env
    };
    let mut stylesheet = load_layered_stylesheet(&env);
    stylesheet.append_layer(parse_stylesheet_with_base(STYLE, None));
    CompiledSheet::compile_with_env(&stylesheet, &media)
}

/// For `App::with_sheet_from`: the sheet of the look that there is, compiled once for each.
pub fn following() -> impl Fn(&State) -> Rc<CompiledSheet> {
    let had: RefCell<Option<(Look, Rc<CompiledSheet>)>> = RefCell::new(None);
    move |state| {
        let mut had = had.borrow_mut();
        if let Some((_, sheet)) = had.as_ref().filter(|(look, _)| *look == state.look) {
            return Rc::clone(sheet);
        }
        let sheet = Rc::new(sheet_in(ThemeEnv::from_env(), &state.look));
        *had = Some((state.look.clone(), Rc::clone(&sheet)));
        sheet
    }
}
