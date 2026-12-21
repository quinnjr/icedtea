//! A widget that loses its alignment props looks like one that never had any.

use std::rc::Rc;

use icedtea_ui::anim::ManualClock;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::icons::IconTheme;
use icedtea_ui::layout::Align;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::{box_, label};
use icedtea_ui::view::{App, Cmd, Frames, ScriptStep, View};
use icedtea_ui::widgets::Orientation;

const SIZE: (u32, u32) = (120, 90);

/// Give the widget its props, or take them away.
type Dress = fn(View<()>) -> View<()>;

fn view(outer: Orientation, dress: Dress) -> View<()> {
    let inner = box_(Orientation::Horizontal, [label("x")]).id("inner");
    box_(outer, [dress(inner), label("beside")])
        .width_request(100)
        .height_request(70)
}

/// The last frame of a widget dressed `before`, then `after`.
fn frame(outer: Orientation, before: Dress, after: Dress) -> Frames {
    App::new(
        false,
        |changed: &mut bool, ()| {
            *changed = true;
            Cmd::None
        },
        move |changed: &bool| view(outer, if *changed { after } else { before }),
    )
    .with_sheet(CompiledSheet::compile(
        "window { background-color: #ffffff; } #inner { background-color: #ff0000; }",
    ))
    .with_fonts(FontDatabase::new())
    .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
    .run_offscreen(
        SIZE,
        Rc::new(ManualClock::new()),
        vec![
            ScriptStep::Advance(std::time::Duration::ZERO),
            ScriptStep::Message(()),
            ScriptStep::Capture,
        ],
    )
    .expect("it renders offscreen")
}

fn same(a: &Frames, b: &Frames) -> bool {
    (0..SIZE.1).all(|y| (0..SIZE.0).all(|x| a.pixel(0, x, y) == b.pixel(0, x, y)))
}

// Mutation check: leave the centring in place when the last of the props goes,
// or drop it while another is still there.
#[test]
fn a_widget_without_alignment_is_placed_as_if_it_never_had_any() {
    let bare: Dress = |view| view;
    let cases: [(&str, Dress, Dress); 7] = [
        ("halign", |v| v.halign(Align::Fill), bare),
        ("valign", |v| v.valign(Align::End), bare),
        ("hexpand", |v| v.hexpand(true), bare),
        ("vexpand", |v| v.vexpand(true), bare),
        (
            "all of them",
            |v| {
                v.halign(Align::Start)
                    .valign(Align::Start)
                    .hexpand(true)
                    .vexpand(true)
            },
            bare,
        ),
        (
            "all but halign",
            |v| v.halign(Align::Center).hexpand(true),
            |v| v.halign(Align::Center),
        ),
        (
            "all but valign",
            |v| v.valign(Align::Center).halign(Align::Fill),
            |v| v.valign(Align::Center),
        ),
    ];
    // Centring is something to ask for: a column fills what asks for nothing.
    assert!(!same(
        &frame(Orientation::Vertical, bare, |v| v.halign(Align::Center)),
        &frame(Orientation::Vertical, bare, bare)
    ));
    for outer in [Orientation::Horizontal, Orientation::Vertical] {
        for (what, before, after) in cases {
            assert!(
                same(&frame(outer, before, after), &frame(outer, after, after)),
                "{outer:?}: {what} taken away leaves something behind"
            );
        }
    }
}
