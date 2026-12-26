//! What the window looks like: the theme stack with the tokens of the user's mode, and this
//! program's own sheet over it.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use icedtea_registry_schema::{ColorScheme, Palette};
use icedtea_ui::app::{ThemeEnv, load_layered_stylesheet};
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::css::parse::ColorScheme as MediaScheme;
use icedtea_ui::css::parse::{Stylesheet, parse_stylesheet_with_base};

use crate::app::SettingsModel;

const STYLE: &str = include_str!("../style.css");

/// Parse `path` as a complete base theme, falling back to the bundled light
/// Adwaita sheet (with a warning) when it cannot be read — the exact
/// convention `ui/src/bin/window-probe.rs:41` uses for the same variable.
fn read_theme_file(path: &Path) -> Stylesheet {
    match std::fs::read_to_string(path) {
        Ok(css) => parse_stylesheet_with_base(&css, path.parent()),
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "cannot read $ICEDTEA_UI_THEME; using bundled Adwaita");
            parse_stylesheet_with_base(icedtea_ui::BUNDLED_ADWAITA_LIGHT, None)
        }
    }
}

/// The theme stack of `env` with `scheme` and what of `palette` is for it, and this app's own
/// sheet layered on top. `$GTK_THEME` goes over the mode, tokens and all.
#[must_use]
pub fn sheet_in(env: ThemeEnv, scheme: ColorScheme, palette: &Palette) -> CompiledSheet {
    let env = ThemeEnv {
        color_scheme: Some(match scheme {
            ColorScheme::Light => MediaScheme::Light,
            ColorScheme::Dark => MediaScheme::Dark,
        }),
        ..env
    };
    let media = env.media_env();
    let shown = match media.color_scheme {
        MediaScheme::Light => ColorScheme::Light,
        MediaScheme::Dark => ColorScheme::Dark,
    };
    let env = ThemeEnv {
        tokens: Some(shown.css_with(palette)),
        ..env
    };
    let mut stylesheet = load_layered_stylesheet(&env);
    stylesheet.append_layer(parse_stylesheet_with_base(STYLE, None));
    CompiledSheet::compile_with_env(&stylesheet, &media)
}

/// `$ICEDTEA_UI_THEME`'s sheet, if that names one.
///
/// It is a path to a *complete* base theme file (P2-D7, spelled per the M5
/// contract's E3 ruling — binding on both P2-D7 and P3-D6), used whole and
/// compiled under the default (light, no contrast preference) media
/// environment — again `window-probe.rs`'s convention, not `gallery
/// --theme`'s media-aware one, since the three bundled sheets a gate writes
/// to that path already bake in their own colours unconditionally. The user's
/// mode changes nothing about it.
fn fixed_sheet() -> Option<CompiledSheet> {
    let path = std::env::var("ICEDTEA_UI_THEME").ok()?;
    let mut stylesheet = read_theme_file(Path::new(&path));
    let tokens = ColorScheme::Light.css();
    stylesheet.append_layer(parse_stylesheet_with_base(tokens, None));
    stylesheet.append_layer(parse_stylesheet_with_base(STYLE, None));
    Some(CompiledSheet::from_stylesheet(stylesheet))
}

/// For `App::with_sheet_from`: the sheet in the saved mode and accent, which are the ones that
/// the rest of the desktop has. It is compiled once for each.
pub fn following() -> impl Fn(&SettingsModel) -> Rc<CompiledSheet> {
    let fixed = fixed_sheet().map(Rc::new);
    let had: RefCell<Option<(ColorScheme, Palette, Rc<CompiledSheet>)>> = RefCell::new(None);
    move |m| {
        if let Some(fixed) = &fixed {
            return Rc::clone(fixed);
        }
        let saved = &m.model.saved.appearance;
        let mut had = had.borrow_mut();
        let same = |(scheme, palette, _): &&(ColorScheme, Palette, Rc<CompiledSheet>)| {
            *scheme == saved.color_scheme && *palette == saved.palette
        };
        if let Some((_, _, sheet)) = had.as_ref().filter(same) {
            return Rc::clone(sheet);
        }
        let env = ThemeEnv::from_env();
        let sheet = Rc::new(sheet_in(env, saved.color_scheme, &saved.palette));
        let palette = saved.palette.clone();
        *had = Some((saved.color_scheme, palette, Rc::clone(&sheet)));
        sheet
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Msg, update, view};
    use crate::pages::PageId;
    use icedtea_ui::view::App;
    use icedtea_ui::view::app::ScriptStep;

    /// Every page can be read in both modes, whatever state its controls are in, and is flat and
    /// grey but for the accent and errors. So can the lists that are pulled down, the bar in each
    /// of its forms, the palette, and all of that in a narrow window.
    // Mutation check: have `.conflict` or `.note` be `text_disabled`, or leave `button` out of
    // `controls.css`.
    #[test]
    fn every_page_can_be_read_in_both_modes() {
        use crate::app::ColorSlot;
        type Change = fn(&mut SettingsModel);
        let everywhere: [Change; 3] = [
            |_| (),
            |m| {
                let _ = update(m, Msg::Narrowed(true));
            },
            |m| {
                let _ = update(m, Msg::CloseAsked);
            },
        ];
        let of_a_page: [(PageId, Change); 3] = [
            (PageId::Appearance, |m| {
                m.color_picker = Some(ColorSlot::Accent);
            }),
            (PageId::Keybindings, |m| {
                let _ = update(m, Msg::CaptureArmed("close".to_string()));
            }),
            (PageId::Displays, |m| {
                m.outputs_available = true;
                let head = crate::pages::displays::fixtures::head;
                m.displays.heads = vec![
                    head("DP-1", 1920, 1080, 0, 0, true),
                    head("DP-2", 1920, 1080, 1920, 0, true),
                ];
                m.displays.selected = Some(0);
            }),
        ];
        let all = PageId::ALL.into_iter();
        let all = all.flat_map(|page| everywhere.map(|change| (page, change)));
        let all: Vec<_> = all.chain(of_a_page).collect();
        for scheme in ColorScheme::ALL {
            let sheet = || sheet_in(ThemeEnv::default(), scheme, &Palette::default());
            for (at, (page, change)) in all.iter().enumerate() {
                let (mut m, _workers) = crate::app::tests::test_model();
                m.page = *page;
                m.wallpaper_error = Some("No such file".to_string());
                let keys = &mut m.model.working.keybindings;
                let combo = keys.values().next().expect("one").clone();
                for other in keys.values_mut().take(3) {
                    *other = combo.clone();
                }
                m.conflicts = crate::model::duplicate_bindings(&m.model.working);
                assert!(!m.conflicts.is_empty());
                change(&mut m);
                let probe = App::new(m, update, view)
                    .probe(
                        (720, 540),
                        sheet(),
                        icedtea_ui::text::FontDatabase::probe_only(),
                        icedtea_ui::icons::IconTheme::with_name_and_roots("hicolor", vec![]),
                        Rc::new(icedtea_ui::anim::ManualClock::new()),
                    )
                    .expect("it lays out");
                let nodes: Vec<_> = probe.root().descendants().collect();
                assert!(
                    nodes
                        .iter()
                        .any(|node| node.id().is_some_and(|id| id.as_str() == "footer"))
                );
                let found = icedtea_ui::legible::complaints(probe.root(), &sheet(), &scheme.hues());
                assert!(found.is_empty(), "{scheme:?} {page:?} {at}: {found:#?}");
            }
        }
    }

    /// The marks that tell which one it is can be seen on what they are on: at the page that is
    /// shown, the entry of a list that is set, the mode and the colour that are chosen.
    // Mutation checks: have any of them be `line`; have the rows of a list under the pointer be
    // without a border.
    #[test]
    fn what_is_chosen_can_be_seen_in_both_modes() {
        use icedtea_ui::css::computed::{ComputedStyle, ResolveEnv};
        use icedtea_ui::css::node::{Node, PseudoStates};
        use icedtea_ui::css::select::MatchCx;
        use icedtea_ui::css::value::Rgba;
        let surfaces = ["window_bg", "sidebar_bg", "raised_bg", "control_active_bg"];
        let under_the_pointer =
            PseudoStates::CHECKED | PseudoStates::SELECTED | PseudoStates::HOVER;
        for scheme in ColorScheme::ALL {
            let sheet = sheet_in(ThemeEnv::default(), scheme, &Palette::default());
            for (name, class, state, on) in [
                ("row", "", PseudoStates::SELECTED, &surfaces[1..2]),
                ("row", "activatable", PseudoStates::CHECKED, &surfaces[2..]),
                ("row", "activatable", under_the_pointer, &surfaces[2..]),
                ("button", "pick", PseudoStates::empty(), &surfaces[..1]),
                ("button", "dot", PseudoStates::empty(), &surfaces[..1]),
                ("button", "swatch", PseudoStates::empty(), &surfaces[..1]),
            ] {
                let window = Node::with_classes("window", &["background"]);
                let mut at = window.clone();
                let mut go = |node: Node| {
                    at.append_child(&node);
                    at = node;
                };
                match (name, class) {
                    ("row", "") => {
                        let list = Node::new("box");
                        list.set_id(Some("sidebar"));
                        go(list);
                    }
                    _ => {
                        let content = Node::new("box");
                        content.set_id(Some("content"));
                        go(content);
                    }
                }
                if class == "activatable" {
                    go(Node::new("dropdown"));
                    go(Node::with_classes("popover", &["background", "menu"]));
                    go(Node::new("contents"));
                    go(Node::new("listview"));
                }
                let classes: Vec<&str> = match (name, class) {
                    ("row", "") => vec![],
                    ("row", class) => vec![class],
                    (_, class) => vec![class, "chosen"],
                };
                let node = Node::with_classes(name, &classes);
                node.set_states(state);
                go(node.clone());
                let env = ResolveEnv::default();
                let style = ComputedStyle::resolve(&sheet, &node, None, &env, &mut MatchCx::new());
                // The left one, which all of them have.
                let mark = style.border_colors()[3];
                assert!(style.border_widths()[3] >= 2.0, "{name} {class}");
                for on in on {
                    let [r, g, b] = icedtea_registry_schema::theme::channels(scheme.token(on))
                        .expect("a colour")
                        .map(|c| f32::from(c) / 255.0);
                    let ratio = mark.contrast_on(Rgba { r, g, b, a: 1.0 });
                    assert!(ratio >= 3.0, "{scheme:?} {name} {class} on {on}: {ratio}");
                }
            }
        }
    }

    /// Which way a switch is can be seen though it cannot be moved now, on a page and on a card.
    // Mutation check: have the knob be `line`.
    #[test]
    fn a_switch_that_is_disabled_says_which_way_it_is() {
        use icedtea_ui::css::computed::{ComputedStyle, ResolveEnv};
        use icedtea_ui::css::node::{Node, PseudoStates};
        use icedtea_ui::css::registry::Prop;
        use icedtea_ui::css::select::MatchCx;
        use icedtea_ui::css::value::Rgba;
        for scheme in ColorScheme::ALL {
            let sheet = sheet_in(ThemeEnv::default(), scheme, &Palette::default());
            for state in [PseudoStates::empty(), PseudoStates::CHECKED] {
                let (switch, knob) = (Node::new("switch"), Node::new("slider"));
                switch.append_child(&knob);
                switch.set_states(state | PseudoStates::DISABLED);
                let env = ResolveEnv::default();
                let of = |node: &Node| {
                    let style =
                        ComputedStyle::resolve(&sheet, node, None, &env, &mut MatchCx::new());
                    style.get::<Rgba>(Prop::BackgroundColor)
                };
                assert_eq!(of(&switch).a, 0.0, "what is behind it is seen");
                for on in ["window_bg", "raised_bg"] {
                    let [r, g, b] = icedtea_registry_schema::theme::channels(scheme.token(on))
                        .expect("a colour")
                        .map(|c| f32::from(c) / 255.0);
                    let ratio = of(&knob).contrast_on(Rgba { r, g, b, a: 1.0 });
                    assert!(ratio >= 3.0, "{scheme:?} {state:?} on {on}: {ratio}");
                }
            }
        }
    }

    /// So can what no page has now, or only while it is pulled past its end.
    // Mutation checks: leave `frame` or `overshoot` out of `controls.css`; give the latter a
    // background, or a border on another side.
    #[test]
    fn a_frame_and_the_end_of_a_list_are_grey_too() {
        use icedtea_ui::css::computed::{ComputedStyle, ResolveEnv};
        use icedtea_ui::css::node::Node;
        use icedtea_ui::css::registry::Prop;
        use icedtea_ui::css::select::MatchCx;
        use icedtea_ui::css::value::Rgba;
        for scheme in ColorScheme::ALL {
            let window = Node::with_classes("window", &["background"]);
            let list = Node::new("scrolledwindow");
            let frame = Node::new("frame");
            window.append_child(&frame);
            window.append_child(&list);
            frame.append_child(&Node::new("label"));
            let sheet = sheet_in(ThemeEnv::default(), scheme, &Palette::default());
            // What is under it is still there to be read: it is a line on that side.
            for (side, edge) in ["top", "right", "bottom", "left"].into_iter().enumerate() {
                let node = Node::with_classes("overshoot", &[edge]);
                list.append_child(&node);
                let env = ResolveEnv::default();
                let style = ComputedStyle::resolve(&sheet, &node, None, &env, &mut MatchCx::new());
                assert_eq!(style.get::<Rgba>(Prop::BackgroundColor).a, 0.0, "{edge}");
                assert!(style.background_layers().is_empty(), "{edge}");
                let mut line = [0.0; 4];
                line[side] = 2.0;
                assert_eq!(style.border_widths(), line, "{edge}");
            }
            let found = icedtea_ui::legible::complaints(&window, &sheet, &scheme.hues());
            assert!(found.is_empty(), "{scheme:?}: {found:#?}");
        }
    }

    /// The number in a spin button begins where the text of an entry does.
    // Mutation check: leave the padding out of `controls.css`.
    #[test]
    fn a_number_begins_where_a_text_does() {
        use icedtea_ui::view::builders::{box_, entry};
        use icedtea_ui::widgets::spin_button::spin_button;
        use icedtea_ui::widgets::types::Orientation;
        let probe = App::new(
            (),
            |(), (): ()| icedtea_ui::view::Cmd::None,
            |()| {
                let both = [
                    entry("4").id("entry"),
                    spin_button(4.0, 0.0, 9.0).id("spin"),
                ];
                box_(Orientation::Vertical, both)
            },
        )
        .probe(
            (200, 100),
            sheet_in(ThemeEnv::default(), ColorScheme::Dark, &Palette::default()),
            icedtea_ui::text::FontDatabase::probe_only(),
            icedtea_ui::icons::IconTheme::with_name_and_roots("hicolor", vec![]),
            Rc::new(icedtea_ui::anim::ManualClock::new()),
        )
        .expect("it lays out");
        let text = |id: &str| {
            let mut nodes = probe.root().descendants();
            let node = nodes.find(|node| node.id().is_some_and(|it| it.as_str() == id));
            let at = probe.allocation(&node.expect(id)).expect("laid out");
            at.content_box.x - at.border_box.x
        };
        assert_eq!(text("spin"), text("entry"));
        assert!(text("spin") > 5.0);
    }

    /// Choosing a mode changes nothing yet, and the window has it once it is saved.
    // Mutation check: go by `working`.
    #[test]
    fn the_window_has_the_mode_that_is_saved() {
        let (m, _workers) = crate::app::tests::test_model();
        let mut loaded = m.model.saved.clone();
        loaded.appearance.color_scheme = ColorScheme::Light;
        let frames = App::new(
            m,
            move |m: &mut SettingsModel, msg| {
                if matches!(msg, Msg::ColorPickerClosed) {
                    m.model.saved = loaded.clone();
                }
                update(m, msg)
            },
            view,
        )
        .with_sheet_from(following())
        .run_offscreen(
            (720, 540),
            Rc::new(icedtea_ui::anim::ManualClock::new()),
            vec![
                ScriptStep::Capture,
                ScriptStep::Message(Msg::ColorSchemeSelected(0)),
                ScriptStep::Capture,
                ScriptStep::Message(Msg::ColorPickerClosed),
                ScriptStep::Capture,
            ],
        )
        .expect("it runs");
        let corner = |frame| frames.pixel(frame, 700, 300).expect("a pixel");
        let of = |scheme: ColorScheme| {
            let [r, g, b] = icedtea_registry_schema::theme::channels(scheme.token("window_bg"))
                .expect("a colour");
            (r, g, b, 255)
        };
        assert_eq!(corner(0), of(ColorScheme::Dark));
        assert_eq!(corner(1), of(ColorScheme::Dark));
        assert_eq!(corner(2), of(ColorScheme::Light));
    }

    /// It has it at once and whole, on each page: no frame has something of both modes.
    // Mutation checks: start transitions of no length; leave out `Animations::sheet_changed`.
    #[test]
    fn every_page_changes_mode_in_one_frame() {
        use icedtea_ui::view::Cmd;
        for page in crate::pages::PageId::ALL {
            let (mut m, _workers) = crate::app::tests::test_model();
            m.page = page;
            let settle = || (0..4).map(|_| ScriptStep::Advance(std::time::Duration::from_secs(1)));
            let script = settle().chain([
                ScriptStep::Capture,
                ScriptStep::CaptureOf(Msg::ColorPickerClosed),
            ]);
            let script = script.chain(settle()).chain([ScriptStep::Capture]);
            let frames = App::new(
                m,
                |m: &mut SettingsModel, msg| {
                    if matches!(msg, Msg::ColorPickerClosed) {
                        m.model.saved.appearance.color_scheme = ColorScheme::Light;
                        m.model.working.appearance.color_scheme = ColorScheme::Light;
                        return Cmd::None;
                    }
                    update(m, msg)
                },
                view,
            )
            .with_sheet_from(following())
            .run_offscreen(
                (720, 540),
                Rc::new(icedtea_ui::anim::ManualClock::ticking()),
                script.collect(),
            )
            .expect("it runs");
            assert!(frames.differing(0, 2) > 720 * 540 / 2, "{page:?}");
            assert_eq!(frames.differing(1, 2), 0, "{page:?}");
        }
    }
}
