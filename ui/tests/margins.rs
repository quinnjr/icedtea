//! `View::margin` keeps a widget off its neighbours, whatever it is in.

use std::rc::Rc;

use icedtea_ui::anim::ManualClock;
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::icons::IconTheme;
use icedtea_ui::layout::Align;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::{
    BoxExt, GridExt, OverlayExt, box_, grid, overlay, progress_bar, scrolled_window,
};
use icedtea_ui::view::{App, Cmd, ScriptStep, View};
use icedtea_ui::widgets::Orientation;

const SIZE: (u32, u32) = (200, 100);

/// Left, top, width and height, in px.
type Place = (u32, u32, u32, u32);

fn block(id: &str) -> View<()> {
    box_(Orientation::Horizontal, Vec::new())
        .id(id)
        .halign(Align::Start)
        .valign(Align::Start)
        .width_request(20)
        .height_request(10)
}

/// Where the widgets `inner` and `other` are in their container, in the last of `views`, which come one after the
/// other.
fn places(css: &str, views: Vec<fn() -> View<()>>) -> [Place; 2] {
    let steps = views.len();
    let mut script = vec![ScriptStep::Advance(std::time::Duration::ZERO)];
    script.extend((1..steps).map(|_| ScriptStep::Message(())));
    script.push(ScriptStep::Capture);
    let sheet = format!(
        "window {{ background-color: #ffffff; }} #inner {{ background-color: #ff0000; }} \
         #other {{ background-color: #0000ff; }} #container {{ background-color: #00ff00; }} \
         {css}"
    );
    let frames = App::new(
        0,
        |at: &mut usize, ()| {
            *at += 1;
            Cmd::None
        },
        move |at: &usize| {
            box_(Orientation::Vertical, [views[*at]().id("container")])
                .width_request(SIZE.0 as i32)
                .height_request(SIZE.1 as i32)
        },
    )
    .with_sheet(CompiledSheet::compile(&sheet))
    .with_fonts(FontDatabase::new())
    .with_icons(IconTheme::with_name_and_roots("hicolor", vec![]))
    .run_offscreen(SIZE, Rc::new(ManualClock::new()), script)
    .expect("it renders offscreen");
    let last = frames.len() - 1;
    let place = |is: &dyn Fn(u8, u8, u8) -> bool| -> Place {
        let all = (0..SIZE.0).flat_map(|x| (0..SIZE.1).map(move |y| (x, y)));
        let on: Vec<_> = all
            .filter(|(x, y)| {
                let (r, g, b, _) = frames.pixel(last, *x, *y).expect("inside");
                is(r, g, b)
            })
            .collect();
        let left = on.iter().map(|at| at.0).min().unwrap_or(0);
        let top = on.iter().map(|at| at.1).min().unwrap_or(0);
        let right = on.iter().map(|at| at.0 + 1).max().unwrap_or(0);
        let bottom = on.iter().map(|at| at.1 + 1).max().unwrap_or(0);
        (left, top, right - left, bottom - top)
    };
    let container = place(&|r, g, b| (r, g, b) != (255, 255, 255));
    // One that is not shown is nowhere.
    let within = |at: Place| match at {
        (.., 0, 0) => at,
        (left, top, width, height) => (left - container.0, top - container.1, width, height),
    };
    let inner = within(place(&|r, g, b| r > 200 && g < 50 && b < 50));
    let other = within(place(&|r, g, b| b > 200 && r < 50 && g < 50));
    [inner, other]
}

fn row(inner: View<()>) -> View<()> {
    box_(Orientation::Horizontal, [inner, block("other")]).halign(Align::Start)
}

fn with_margin() -> View<()> {
    block("inner").margin(3, 5, 7, 11)
}

// Mutation check: do not apply it; swap two sides; leave it in place when the prop goes; put it
// in the child's layout, which a homogeneous box and an overlay write over.
#[test]
fn a_margin_is_kept_free_in_every_container() {
    let row_view: fn() -> View<()> = || row(with_margin());
    let inner = (11, 3, 20, 10);
    let beside = (36, 0, 20, 10);
    assert_eq!(places("", vec![row_view]), [inner, beside]);
    let column = || box_(Orientation::Vertical, [with_margin(), block("other")]);
    assert_eq!(places("", vec![column]), [inner, (0, 20, 20, 10)]);
    let in_grid = || {
        grid([with_margin().at(0, 0), block("other").at(1, 1)])
            .halign(Align::Start)
            .valign(Align::Start)
    };
    assert_eq!(places("", vec![in_grid]), [inner, (36, 20, 20, 10)]);
    let above =
        || overlay(block("other").width_request(100).height_request(50)).overlay(with_margin());
    assert_eq!(places("", vec![above])[0], inner);
    let same_widths = || {
        box_(Orientation::Horizontal, [with_margin(), block("other")])
            .homogeneous(true)
            .width_request(100)
    };
    let [inner_of_both, other] = places("", vec![same_widths]);
    assert_eq!((inner_of_both.0, inner_of_both.1), (11, 3));
    assert!(
        other.0 >= inner_of_both.0 + inner_of_both.2 + 5,
        "{other:?}"
    );
    // One of the kinds that leave such props to the toolkit.
    let bar = || {
        row(progress_bar(0.5)
            .id("inner")
            .width_request(20)
            .margin(0, 5, 0, 11))
    };
    let bare_bar = || row(progress_bar(0.5).id("inner").width_request(20));
    let beside_bar = |view| places("", vec![view])[1].0;
    assert_eq!(beside_bar(bar), beside_bar(bare_bar) + 16);
    let scrolled = || {
        scrolled_window(with_margin().width_request(50))
            .width_request(100)
            .height_request(60)
    };
    let found = places("", vec![scrolled])[0];
    assert_eq!((found.0, found.1), (11, 3));
}

/// It comes and goes with the view, is besides that of the style sheet, and does not center what
/// asked for no alignment.
#[test]
fn a_margin_is_besides_what_else_places_a_widget() {
    let bare: fn() -> View<()> = || row(block("inner"));
    let row_view: fn() -> View<()> = || row(with_margin());
    assert_eq!(
        places("", vec![bare, row_view, bare]),
        [(0, 0, 20, 10), (20, 0, 20, 10)]
    );
    assert_eq!(
        places("#inner { margin: 1px 2px 3px 4px; }", vec![row_view]),
        [(15, 4, 20, 10), (42, 0, 20, 10)]
    );
    let below_zero = || row(block("inner").margin(-5, -5, -5, -5));
    assert_eq!(places("", vec![below_zero]), places("", vec![bare]));
    let filling = || {
        let inner = box_(Orientation::Horizontal, Vec::new()).id("inner");
        box_(
            Orientation::Vertical,
            [inner.height_request(10).margin(0, 5, 0, 5)],
        )
        .width_request(100)
        .halign(Align::Start)
    };
    assert_eq!(places("", vec![filling])[0], (5, 0, 90, 10));
}
