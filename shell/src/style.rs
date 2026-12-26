//! What the shell looks like, and the user's light or dark mode, which it follows while it runs.
//!
//! A sheet belongs to a `Window`. It has three layers: the bundled Adwaita, the tokens of the
//! mode with the flat look of our programs, and `style.css`, which has no colours of its own.
//!
//! The bar, the menu and the notifications each have a window on a thread of its own. They share
//! the [`Look`]: when it changes, each is sent a message and takes the sheet for it
//! ([`following`]).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use icedtea_registry_schema::{Appearance, ColorScheme, Palette, Themes};
use icedtea_ui::app::append_tokens;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::css::parse::parse_stylesheet_with_base;
use icedtea_ui::css::value::Rgba;
use icedtea_ui::gallery::Theme;

/// `shell/style.css`, verbatim.
const PANEL_CSS: &str = include_str!("../style.css");

/// What of the settings decides how the shell looks.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Look {
    pub scheme: ColorScheme,
    /// Only the accent is for the shell: the other two are for title bars.
    pub palette: Palette,
}

impl From<&Appearance> for Look {
    fn from(appearance: &Appearance) -> Self {
        Look {
            scheme: appearance.color_scheme,
            palette: appearance.palette.clone(),
        }
    }
}

/// Tells a window that there is another look.
type Listener = Arc<dyn Fn() + Send + Sync>;

struct Shared {
    look: Option<Look>,
    /// By the number of their [`Listening`].
    listeners: Vec<(u64, Listener)>,
    next: u64,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    look: None,
    listeners: Vec::new(),
    next: 0,
});

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the shell looks like now: the defaults until [`set_look`].
#[must_use]
pub fn look() -> Look {
    shared().look.clone().unwrap_or_default()
}

/// Have the shell look like `look`. Every window that listens is told if that is something new.
pub fn set_look(look: Look) {
    let listeners = {
        let mut shared = shared();
        if shared.look.as_ref() == Some(&look) {
            return;
        }
        shared.look = Some(look);
        shared.listeners.clone()
    };
    // Not under the lock: they may ask for the look.
    for (_, tell) in listeners {
        tell();
    }
}

/// Is told of another look for as long as it is there: see [`on_change`].
#[must_use = "nothing is told any more once it is dropped"]
pub struct Listening(u64);

impl Drop for Listening {
    fn drop(&mut self) {
        // What it holds is dropped after the lock is let go of.
        let _gone = {
            let mut shared = shared();
            let at = shared.listeners.iter().position(|(id, _)| *id == self.0);
            at.map(|at| shared.listeners.swap_remove(at))
        };
    }
}

/// Call `tell` whenever the look has changed. It must not block.
pub fn on_change(tell: impl Fn() + Send + Sync + 'static) -> Listening {
    let mut shared = shared();
    let id = shared.next;
    shared.next += 1;
    shared.listeners.push((id, Arc::new(tell)));
    Listening(id)
}

/// The theme `$ICEDTEA_THEME` names, which goes over the user's mode. An unreadable value is
/// none, per the contract's untrusted-input rule.
#[must_use]
pub fn theme_from_env() -> Option<Theme> {
    let name = std::env::var("ICEDTEA_THEME").ok()?;
    Theme::parse(&name)
}

fn scheme_of(theme: Theme) -> ColorScheme {
    match theme {
        Theme::Dark => ColorScheme::Dark,
        Theme::Light | Theme::HighContrast => ColorScheme::Light,
    }
}

/// Which of the shell's windows a sheet is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum For {
    /// The bar or the menu, with what opens from them.
    Panel,
    /// The stack of notifications: only the cards paint, and the rest of the
    /// surface shows what is beneath.
    Notifications,
}

/// Clears the window background the theme gives every surface.
const NOTIF_WINDOW_CSS: &str =
    "window, window.background { background-color: transparent; background-image: none; }";

fn compile(theme: Theme, tokens: &str, window: For) -> CompiledSheet {
    let env = theme.media_env();
    let mut sheet = parse_stylesheet_with_base(theme.sheet(), None);
    append_tokens(&mut sheet, tokens, true, env.contrast);
    let own = match window {
        For::Panel => PANEL_CSS.to_string(),
        For::Notifications => format!("{PANEL_CSS}\n{NOTIF_WINDOW_CSS}"),
    };
    sheet.append_layer(parse_stylesheet_with_base(&own, None));
    CompiledSheet::compile_with_env(&sheet, &env)
}

/// The sheet of `window` in `look`.
#[must_use]
pub fn sheet_in(look: &Look, window: For) -> CompiledSheet {
    let theme = theme_from_env().unwrap_or(match look.scheme {
        ColorScheme::Light => Theme::Light,
        ColorScheme::Dark => Theme::Dark,
    });
    let tokens = scheme_of(theme).css_with(&look.palette);
    compile(theme, &tokens, window)
}

/// The sheet of the bar and the menu in `theme`, in its own colours.
#[must_use]
pub fn sheet_for(theme: Theme) -> CompiledSheet {
    compile(theme, scheme_of(theme).css(), For::Panel)
}

/// The sheet of the notifications in `theme`, in its own colours.
#[must_use]
pub fn notif_sheet_for(theme: Theme) -> CompiledSheet {
    compile(theme, scheme_of(theme).css(), For::Notifications)
}

/// For `App::with_sheet_from`: the sheet of `window` in the look there is at the time. It is
/// compiled once for each.
pub fn following<M>(window: For) -> impl Fn(&M) -> Rc<CompiledSheet> {
    following_that_of(window, |_| look())
}

/// As [`following`], in the look that the model has: for a view with colours of its own, which
/// have to be those of the sheet in every frame.
pub fn following_that_of<M>(
    window: For,
    of: impl Fn(&M) -> Look,
) -> impl Fn(&M) -> Rc<CompiledSheet> {
    let had: RefCell<Option<(Look, Rc<CompiledSheet>)>> = RefCell::new(None);
    move |model| {
        let look = of(model);
        let mut had = had.borrow_mut();
        if let Some((_, sheet)) = had.as_ref().filter(|(was, _)| *was == look) {
            return Rc::clone(sheet);
        }
        let sheet = Rc::new(sheet_in(&look, window));
        *had = Some((look, Rc::clone(&sheet)));
        sheet
    }
}

/// The colour of the text on a notification in `look`, and so of a symbolic icon beside it.
#[must_use]
pub fn text_colour(look: &Look) -> Rgba {
    let scheme = theme_from_env().map_or(look.scheme, scheme_of);
    let [r, g, b] = icedtea_registry_schema::theme::channels(scheme.token("text"))
        .unwrap_or_default()
        .map(|channel| f32::from(channel) / 255.0);
    Rgba { r, g, b, a: 1.0 }
}

/// Go by what the registry has from now on, on a thread of its own, and tell the programs that
/// are not ours. `on_appearance` is told of all there is each time, for what is no part of a look.
pub fn follow_settings(on_appearance: impl Fn(&Appearance) + Send + 'static) {
    use icedtea_registry_schema::loading::until_it_works;
    // Then it is a file, which tells no news, and is for one at a time to open.
    if std::env::var_os("ICEDTEA_REGISTRY_DB").is_some() {
        return;
    }
    let follow = move || {
        let (changed, changes) = std::sync::mpsc::channel();
        // Watched first, so that nothing is missed in between. It is watched for as long as
        // this handle is there.
        let registry = until_it_works(|| {
            let registry = icedtea_registry_schema::connect()?;
            for root in [
                icedtea_registry_schema::appearance::ROOT,
                icedtea_registry_schema::themes::ROOT,
            ] {
                let changed = changed.clone();
                registry.watch(root.to_string(), move |_, _| {
                    let _ = changed.send(());
                })?;
            }
            Ok::<_, icedtea_registry::RegistryError>(registry)
        });
        let apps = crate::apps::Apps::start();
        let mut told = None;
        loop {
            let appearance = until_it_works(|| Appearance::load(&registry));
            let themes = until_it_works(|| Themes::load(&registry));
            icedtea_ui::icons::choose_theme(themes.icons.as_deref());
            let look = Look::from(&appearance);
            set_look(look.clone());
            on_appearance(&appearance);
            // Most of what is there to be set has nothing to do with it.
            let news = (look, themes);
            if told.as_ref() != Some(&news) {
                apps.tell(&news.0, &news.1);
                told = Some(news);
            }
            if changes.recv().is_err() {
                return;
            }
            while changes.try_recv().is_ok() {}
        }
    };
    let thread = std::thread::Builder::new().name("settings-look".to_string());
    if let Err(err) = thread.spawn(follow) {
        tracing::warn!(%err, "the light or dark mode is that of the start");
    }
}

/// For the tests of the views: each has it look at its own.
#[cfg(test)]
pub(crate) mod looks {
    use super::*;
    use icedtea_ui::anim::ManualClock;
    use icedtea_ui::legible::complaints;
    use icedtea_ui::view::app::ScriptStep;
    use icedtea_ui::view::{App, Cmd, View};
    use icedtea_ui::widgets::types::Orientation;

    /// All text and every icon in `view` can be read in both modes, on a plain surface, whatever
    /// state the widgets are in; and nothing has a hue but by one of the tokens that have one.
    pub(crate) fn assert_legible<Msg: Clone + 'static>(
        window: For,
        class: Option<&str>,
        view: impl Fn() -> View<Msg>,
    ) {
        for scheme in ColorScheme::ALL {
            let sheet = || {
                let look = Look {
                    scheme,
                    ..Look::default()
                };
                sheet_in(&look, window)
            };
            let body = icedtea_ui::view::builders::box_(Orientation::Vertical, [view()]);
            let body = std::cell::RefCell::new(Some(body));
            let probe = App::new(
                (),
                |(), _: Msg| Cmd::None,
                move |()| body.borrow_mut().take().expect("built once"),
            )
            .probe(
                (800, 700),
                sheet(),
                icedtea_ui::text::FontDatabase::probe_only(),
                icedtea_ui::icons::IconTheme::with_name_and_roots("hicolor", vec![]),
                Rc::new(icedtea_ui::anim::ManualClock::new()),
            )
            .expect("it lays out");
            if let Some(class) = class {
                probe.root().add_class(class);
            }
            let found = complaints(probe.root(), &sheet(), &scheme.hues());
            assert!(found.is_empty(), "{scheme:?}: {found:#?}");
        }
    }

    /// The first frame after `told`, with which the light mode comes, is as every later one:
    /// nothing in it is still dark. `begin` is what is done before.
    ///
    /// The test has to be [`alone`](super::tests::alone).
    pub(crate) fn assert_one_frame<M: 'static, Msg: Clone + 'static>(
        app: App<M, Msg>,
        size: (u32, u32),
        begin: Vec<ScriptStep<Msg>>,
        told: Msg,
    ) {
        let settle = || (0..4).map(|_| ScriptStep::Advance(std::time::Duration::from_secs(1)));
        let script = begin.into_iter().chain(settle());
        let script = script.chain([ScriptStep::Capture, ScriptStep::CaptureOf(told)]);
        let script = script.chain(settle()).chain([ScriptStep::Capture]);
        let frames = app
            .run_offscreen(size, Rc::new(ManualClock::ticking()), script.collect())
            .expect("it runs");
        let all = (size.0 * size.1) as usize;
        assert!(frames.differing(0, 2) > all / 2, "the mode is another");
        assert_eq!(frames.differing(1, 2), 0, "of {all} pixels");
    }

    /// Have the shell in the light mode.
    pub(crate) fn to_light() {
        set_look(Look {
            scheme: ColorScheme::Light,
            ..Look::default()
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The look is one for the whole process, and tests run at the same time. Whoever sets it
    /// holds this, and it is the default one at both ends.
    pub(crate) struct Alone(#[expect(dead_code, reason = "held")] MutexGuard<'static, ()>);

    pub(crate) fn alone() -> Alone {
        static ONE: Mutex<()> = Mutex::new(());
        let one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        shared().look = None;
        Alone(one)
    }

    impl Drop for Alone {
        fn drop(&mut self) {
            shared().look = None;
        }
    }

    /// A window that is gone is told of nothing, and leaves nothing behind.
    // Mutation check: leave out `Listening`'s drop.
    #[test]
    fn a_listener_ends_with_its_window() {
        let _alone = alone();
        let heard = Arc::new(());
        let held = Arc::clone(&heard);
        let listening = on_change(move || {
            let _ = &held;
            // It may ask.
            assert_eq!(look().scheme, ColorScheme::Light);
        });
        set_look(Look {
            scheme: ColorScheme::Light,
            ..Look::default()
        });
        assert_eq!(Arc::strong_count(&heard), 2);
        drop(listening);
        assert_eq!(Arc::strong_count(&heard), 1);
    }

    /// Every window has the sheet of the look there is, and the same one until that changes.
    // Mutation check: keep the first; compile it each time.
    #[test]
    fn a_sheet_follows_the_look() {
        let _alone = alone();
        let sheet = following::<()>(For::Panel);
        let first = sheet(&());
        assert!(Rc::ptr_eq(&first, &sheet(&())));
        set_look(Look {
            scheme: ColorScheme::Light,
            ..Look::default()
        });
        let second = sheet(&());
        let of = |scheme| {
            let sheet = sheet_in(
                &Look {
                    scheme,
                    ..Look::default()
                },
                For::Panel,
            );
            format!("{:?}", sheet.colors.get("window_bg"))
        };
        let has = |sheet: &CompiledSheet| format!("{:?}", sheet.colors.get("window_bg"));
        assert_ne!(of(ColorScheme::Dark), of(ColorScheme::Light));
        assert_eq!(has(&first), of(ColorScheme::Dark));
        assert_eq!(has(&second), of(ColorScheme::Light));
    }

    /// A theme can replace every colour there is.
    // Mutation check: write one out in `style.css`.
    #[test]
    fn no_colour_is_written_out_in_the_sheets() {
        for (name, css) in [("style", PANEL_CSS), ("controls", icedtea_ui::CONTROLS)] {
            let mut rest = css.to_string();
            while let Some((before, after)) = rest.split_once("/*") {
                let after = after.split_once("*/").expect("a comment ends").1;
                rest = format!("{before}{after}");
            }
            for line in rest.lines().filter(|line| line.ends_with(';')) {
                let value = line.split_once(' ').map_or("", |(_, value)| value);
                for written in ["#", "rgb", "hsl", "white", "black"] {
                    assert!(!value.contains(written), "{name}: {line}");
                }
            }
        }
    }

    /// Every token a sheet asks for is there, in both modes.
    // Mutation check: rename one in `light.css` and `dark.css`.
    #[test]
    fn every_token_is_in_the_theme() {
        for css in [PANEL_CSS, icedtea_ui::CONTROLS] {
            let words = css.split(|c: char| !(c.is_alphanumeric() || "@_-".contains(c)));
            for name in words.filter_map(|word| word.strip_prefix('@')) {
                if name != "define-color" {
                    for scheme in ColorScheme::ALL {
                        assert!(!scheme.token(name).is_empty());
                    }
                }
            }
        }
    }
}
