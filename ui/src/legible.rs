//! Whether what a sheet makes of a view can be read: the colours each text gets, and what is
//! behind it, in every state it can be in. For the tests of our programs, which have it look at
//! their own views.

use crate::css::cascade::CompiledSheet;
use crate::css::computed::{ComputedStyle, ResolveEnv};
use crate::css::node::{Node, PseudoStates};
use crate::css::registry::Prop;
use crate::css::select::MatchCx;
use crate::css::value::{Keyword, Rgba};

/// What WCAG asks for: the least contrast of a text.
pub const TEXT: f32 = 4.5;
/// And of an icon.
pub const MARK: f32 = icedtea_icons::GRAPHIC_CONTRAST;
/// And of a border that is drawn, to one of its sides: it need not be strong, but it is there.
const EDGE: f32 = 1.1;

/// A text or an icon in one state of the view.
#[derive(Clone, Debug)]
pub struct Seen {
    /// The nodes that lead to it.
    pub path: String,
    pub state: PseudoStates,
    pub color: Rgba,
    /// What is behind it.
    pub on: Rgba,
    /// Whether something but a plain colour is there too.
    pub is_flat: bool,
    /// The least contrast it has to have. None at all if it cannot be used now.
    pub least: f32,
}

impl Seen {
    /// Whether it can be read.
    #[must_use]
    pub fn is_legible(&self) -> bool {
        self.color.contrast_on(self.on) >= self.least
    }
}

/// A surface or a border of any node, in one state of the view.
struct Drawn {
    path: String,
    state: PseudoStates,
    what: &'static str,
    color: Rgba,
    /// What it is told from: the one that differs most.
    beside: Option<Rgba>,
    is_flat: bool,
}

/// What is wrong with `root` in `sheet`, over a dark and a bright surface: a text or an icon that
/// cannot be read, one that is not on a plain colour, a border that cannot be seen, and a hue that is
/// not one of `hues`.
#[must_use]
pub fn complaints(root: &Node, sheet: &CompiledSheet, hues: &[[u8; 3]]) -> Vec<String> {
    let surfaces = [0.0, 1.0].map(|level| Rgba {
        r: level,
        g: level,
        b: level,
        a: 1.0,
    });
    let mut all = Found::default();
    for behind in surfaces {
        look_at(root, sheet, behind, &mut all);
    }
    let Found { seen, drawn } = all;
    let has_hue = |color: Rgba| {
        let bytes = [color.r, color.g, color.b].map(|c| (c * 255.0).round() as u8);
        let is_grey = bytes.iter().all(|byte| *byte == bytes[0]);
        !is_grey && !hues.contains(&bytes)
    };
    let mut found = Vec::new();
    if seen.is_empty() {
        found.push("there is nothing to read".to_string());
    }
    for one in &seen {
        let faults = [
            (!one.is_legible(), "cannot be read"),
            (!one.is_flat, "is not on a plain colour"),
            (has_hue(one.color) || has_hue(one.on), "has a hue"),
        ];
        for (_, fault) in faults.into_iter().filter(|(is_there, _)| *is_there) {
            found.push(format!("{fault}: {one:?}"));
        }
    }
    for one in &drawn {
        let is_seen = |beside| one.color.contrast_on(beside) >= EDGE;
        let faults = [
            (!one.beside.is_none_or(is_seen), "cannot be seen"),
            (!one.is_flat, "is not a plain colour"),
            (has_hue(one.color), "has a hue"),
        ];
        for (_, fault) in faults.into_iter().filter(|(is_there, _)| *is_there) {
            let Drawn {
                path, state, what, ..
            } = one;
            let (color, beside) = (one.color, one.beside);
            found.push(format!(
                "{what} {fault}: {path} {state:?} {color:?} {beside:?}"
            ));
        }
    }
    found
}

/// `top` over an opaque `below`.
fn over(top: Rgba, below: Rgba) -> Rgba {
    let mix = |top_c: f32, below_c: f32| top_c * top.a + below_c * (1.0 - top.a);
    Rgba {
        r: mix(top.r, below.r),
        g: mix(top.g, below.g),
        b: mix(top.b, below.b),
        a: 1.0,
    }
}

#[derive(Default)]
struct Found {
    seen: Vec<Seen>,
    drawn: Vec<Drawn>,
}

/// Everything under `root`, as `sheet` has it over a surface that shows `behind`: at rest, and
/// with all there is in each of the states that a user or a program brings about.
fn look_at(root: &Node, sheet: &CompiledSheet, behind: Rgba, found: &mut Found) {
    let states = [
        PseudoStates::empty(),
        PseudoStates::HOVER,
        PseudoStates::HOVER | PseudoStates::ACTIVE,
        PseudoStates::CHECKED,
        PseudoStates::CHECKED | PseudoStates::HOVER,
        PseudoStates::SELECTED,
        PseudoStates::SELECTED | PseudoStates::HOVER,
        PseudoStates::BACKDROP,
        PseudoStates::DISABLED,
    ];
    let nodes: Vec<Node> = std::iter::once(root.clone())
        .chain(root.descendants())
        .collect();
    let before: Vec<_> = nodes.iter().map(Node::states).collect();
    for state in states {
        for (node, own) in nodes.iter().zip(&before) {
            // Only what is in a list is ever selected, and not what is in that.
            let is_choice = matches!(&*node.name().to_string(), "row" | "child" | "cell");
            let state = match is_choice {
                true => state,
                false => state - PseudoStates::SELECTED,
            };
            node.set_states(*own | state);
        }
        let walk = Walk {
            path: String::new(),
            state,
            on: behind,
            is_flat: true,
            opacity: 1.0,
            is_disabled: false,
        };
        look(root, None, sheet, &walk, &mut MatchCx::new(), found);
    }
    for (node, own) in nodes.iter().zip(before) {
        node.set_states(own);
    }
}

struct Walk {
    path: String,
    state: PseudoStates,
    on: Rgba,
    is_flat: bool,
    opacity: f32,
    is_disabled: bool,
}

fn look(
    node: &Node,
    parent: Option<&ComputedStyle>,
    sheet: &CompiledSheet,
    above: &Walk,
    cx: &mut MatchCx,
    found: &mut Found,
) {
    let style = ComputedStyle::resolve(sheet, node, parent, &ResolveEnv::default(), cx);
    let id = node.id().map(|id| format!("#{}", id.as_str()));
    let walk = Walk {
        path: format!("{} {}{}", above.path, node.name(), id.unwrap_or_default()),
        state: above.state,
        on: over(style.get(Prop::BackgroundColor), above.on),
        is_flat: above.is_flat && style.background_layers().is_empty(),
        opacity: above.opacity * style.opacity(),
        is_disabled: above.is_disabled || node.states().contains(PseudoStates::DISABLED),
    };
    let mut draws = |what, color: Rgba, beside, is_flat| {
        found.drawn.push(Drawn {
            path: walk.path.clone(),
            state: walk.state,
            what,
            color,
            beside,
            is_flat,
        });
    };
    let is_plain = style.background_layers().is_empty();
    if !is_plain || style.get::<Rgba>(Prop::BackgroundColor).a > 0.0 {
        draws("a surface", walk.on, None, is_plain);
    }
    let sides = style.border_widths().into_iter().zip(style.border_styles());
    for ((width, line), color) in sides.zip(style.border_colors()) {
        if width > 0.0 && color.a > 0.0 && !matches!(line, Keyword::None | Keyword::Hidden) {
            let color = over(color, walk.on);
            let far = |on: &Rgba| color.contrast_on(*on);
            let beside = [walk.on, above.on]
                .into_iter()
                .max_by(|a, b| far(a).total_cmp(&far(b)));
            draws("a border", color, beside, true);
        }
    }
    let least = match &*node.name().to_string() {
        "label" | "text" | "placeholder" => Some(TEXT),
        "image" | "arrow" => Some(MARK),
        _ => None,
    };
    if let Some(least) = least {
        let color = style.color();
        found.seen.push(Seen {
            path: walk.path.clone(),
            state: walk.state,
            color: Rgba {
                a: color.a * walk.opacity,
                ..color
            },
            on: walk.on,
            is_flat: walk.is_flat,
            least: if walk.is_disabled { 1.0 } else { least },
        });
    }
    for child in node.children() {
        look(&child, Some(&style), sheet, &walk, cx, found);
    }
}
