//! What a surface looks like on an output that has more pixels than it: drawn with those, and not
//! enlarged.

use super::*;
use crate::layout::Align;
use crate::view::builders::{box_, button, label};
use crate::widgets::Orientation;
use crate::widgets::image::image_named;
use crate::widgets::label::LabelExt as _;
use skia_rs_safe::canvas::Surface;

/// 1.25, 1.5, 1.75 and 2.
const SCALES: [Scale; 4] = [
    Scale::from_120ths(150),
    Scale::from_120ths(180),
    Scale::from_120ths(210),
    Scale::from_120ths(240),
];

/// 1.25, 1.5, 1.6 and 1.75.
const BETWEEN: [Scale; 4] = [
    Scale::from_120ths(150),
    Scale::from_120ths(180),
    Scale::from_120ths(192),
    Scale::from_120ths(210),
];

const SIZE: (u32, u32) = (160, 80);

const WHITE: [u8; 4] = [255; 4];
const BLACK: [u8; 4] = [0, 0, 0, 255];
const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];

/// For an icon that has its own.
const PALETTE: crate::icons::Palette = {
    let black = crate::css::value::Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    crate::icons::Palette {
        foreground: black,
        success: black,
        warning: black,
        error: black,
    }
};

/// Icons that look different at each size: a ring.
fn theme() -> IconTheme {
    static ROOT: std::sync::LazyLock<tempfile::TempDir> = std::sync::LazyLock::new(|| {
        let root = tempfile::tempdir().expect("a directory");
        let theme = root.path().join("Rings");
        std::fs::create_dir_all(theme.join("scalable")).expect("a theme");
        let index = "[Icon Theme]\nName=Rings\nDirectories=scalable\n\n\
                     [scalable]\nSize=48\nMinSize=8\nMaxSize=512\nType=Scalable\n";
        std::fs::write(theme.join("index.theme"), index).expect("its index");
        let ring = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"16\" height=\"16\">\
                    <circle cx=\"8\" cy=\"8\" r=\"6\" fill=\"none\" stroke=\"#000\"/></svg>";
        std::fs::write(theme.join("scalable/ring.svg"), ring).expect("its icon");
        root
    });
    IconTheme::with_name_and_roots("Rings", vec![ROOT.path().to_path_buf()])
}

/// A captured frame.
struct Picture {
    width: usize,
    bytes: Vec<u8>,
}

impl Picture {
    fn rows(&self) -> impl Iterator<Item = &[[u8; 4]]> {
        self.bytes.as_chunks::<4>().0.chunks_exact(self.width)
    }

    fn row(&self, y: usize) -> &[[u8; 4]] {
        self.rows().nth(y).expect("a row of the picture")
    }

    fn column(&self, x: usize) -> Vec<[u8; 4]> {
        self.rows().map(|row| row[x]).collect()
    }
}

/// How many pixels of `colour` there are each time that there are some.
fn runs(pixels: &[[u8; 4]], colour: [u8; 4]) -> Vec<usize> {
    let runs = pixels.chunk_by(|a, b| a == b);
    runs.filter(|run| run[0] == colour)
        .map(<[_]>::len)
        .collect()
}

/// `view` with `css` after `steps`, on an output of `scale` from the start.
fn shown<Msg: Clone + 'static>(
    scale: Scale,
    css: &str,
    view: fn(&()) -> View<Msg>,
    steps: Vec<ScriptStep<Msg>>,
) -> Picture {
    let mut script = vec![ScriptStep::Output(SIZE, scale)];
    script.extend(steps);
    script.push(ScriptStep::Capture);
    let css = format!(
        "window {{ background-color: #fff; color: #000; }}
         .page {{ min-width: {}px; min-height: {}px; }} {css}",
        SIZE.0, SIZE.1
    );
    let icons = theme();
    // In the corner of the window, and not in the middle.
    let page = move |model: &()| {
        let rest = box_(Orientation::Vertical, []).vexpand(true);
        box_(Orientation::Vertical, [view(model), rest])
            .class("page")
            .halign(Align::Fill)
    };
    let app = App::new((), |(), _| Cmd::None, page)
        .with_sheet(CompiledSheet::compile(&css))
        .with_fonts(FontDatabase::probe_only())
        .with_root_width_capped(true)
        .with_icons(icons);
    let mut app = app;
    app.painting = Painting::Check;
    let frames = app.run_offscreen(SIZE, Rc::new(ManualClock::new()), script);
    let mut frames = frames.expect("the offscreen loop runs").frames;
    Picture {
        width: scale.buffer_size(SIZE).0 as usize,
        bytes: frames.pop().expect("the last frame"),
    }
}

/// A name that is too long for its menu, or for the list or the button of a drop-down, ends with
/// "…" before the edge, and a short one is there as it is.
// Mutation check: have a menu, or the list or the button of a drop-down, say it by `set_text`.
#[test]
fn a_long_name_ends_before_the_edge() {
    use crate::widgets::drop_down::drop_down;
    use crate::widgets::popover::PopoverExt as _;
    use crate::widgets::popover_menu::{popover_menu, popover_menu_item};
    const LONG: &str =
        "iiiiiiiiii iiiiiiiiii iiiiiiiiii iiiiiiiiii iiiiiiiiii iiiiiiiiii iiiiiiiiii";
    fn menu(name: &str) -> View<()> {
        popover_menu([popover_menu_item(name)])
            .has_arrow(false)
            .halign(Align::Fill)
    }
    fn list(name: &str) -> View<()> {
        drop_down(&[name]).halign(Align::Fill)
    }
    fn open(name: &str) -> View<()> {
        list(name).prop(
            crate::view::PropName::Expanded,
            crate::view::Prop::Bool(true),
        )
    }
    let css = "button, row { padding: 4px 10px; min-height: 16px; } row { margin-top: 2px; }";
    type Shows = fn(&()) -> View<()>;
    let views: [[Shows; 2]; 3] = [
        [|()| menu(LONG), |()| menu("iii")],
        [|()| list(LONG), |()| list("iii")],
        [|()| open(LONG), |()| open("iii")],
    ];
    for scale in std::iter::once(Scale::from_120ths(120)).chain(SCALES) {
        for (at, [long, short]) in views.into_iter().enumerate() {
            let lines = |view| {
                let picture = shown(scale, css, view, Vec::new());
                let has_ink = |x: &usize| picture.column(*x).iter().any(|pixel| pixel[0] < 128);
                let inked: Vec<usize> = (0..picture.width).filter(has_ink).collect();
                (inked[0], inked[inked.len() - 1])
            };
            let edge = |x: u32| scale.edge(x as f32) as usize;
            let (start, end) = lines(long);
            assert_eq!(start / edge(10).max(1), 1, "{scale:?} {at}: {start}");
            let room = edge(SIZE.0 - 20)..edge(SIZE.0 - 10) + 1;
            assert!(room.contains(&end), "{scale:?} {at}: {end} in {room:?}");
            // Three letters, and nothing after them.
            let (start, end) = lines(short);
            let wide = end - start;
            assert!(
                (edge(4)..edge(12)).contains(&wide),
                "{scale:?} {at}: {wide}"
            );
        }
    }
}

fn boxes((): &()) -> View<()> {
    let boxes = (0..15).map(|_| label("").class("a"));
    box_(Orientation::Horizontal, boxes).halign(Align::Start)
}

/// A border of 1 px is whole pixels everywhere, and as many on each side of each box: never one
/// that is half of two, nor two for one box and one for the next.
// Mutation check: in `paint_node_with_children`, do not go to pixels.
#[test]
fn borders_are_whole_pixels() {
    let css = "label { min-width: 5px; min-height: 9px; margin: 1px; border: 1px solid #000; }";
    for (scale, thick) in SCALES.into_iter().zip([1, 1, 1, 2]) {
        let picture = shown(scale, css, boxes, Vec::new());
        for row in picture.rows() {
            assert!(
                row.iter().all(|pixel| [BLACK, WHITE].contains(pixel)),
                "{scale:?} has other colours: {row:?}"
            );
        }
        // Across the middle, where only the sides are.
        let middle = scale.edge(6.0) as usize;
        assert_eq!(runs(picture.row(middle), BLACK), [thick; 30], "{scale:?}");
        let across = picture.column(scale.edge(4.0) as usize);
        assert_eq!(runs(&across, BLACK), [thick; 2], "{scale:?}");
    }
}

/// Nothing of what is behind them is seen between two boxes that touch, nor is a pixel of both.
// Mutation checks: round the width of a box in `Scale::rect`; have the backgrounds painted in
// the pixels of the surface.
#[test]
fn boxes_that_touch_have_no_seam() {
    let css = "label { min-width: 7px; min-height: 29px; background-color: #f00; }
               label:nth-child(2n) { background-color: #00f; }";
    for scale in SCALES {
        let picture = shown(scale, css, boxes, Vec::new());
        let row = picture.row(3);
        let end = scale.edge(15.0 * 7.0) as usize;
        assert!(
            row[..end].iter().all(|pixel| [RED, BLUE].contains(pixel)),
            "{scale:?}: {row:?}"
        );
        assert!(row[end..].iter().all(|pixel| *pixel == WHITE), "{scale:?}");
        assert_eq!(runs(row, RED).len(), 8);
        let column = picture.column(3);
        assert_eq!(runs(&column, RED), [scale.edge(29.0) as usize], "{scale:?}");
    }
}

/// Frames in many places: each has its number of px before it.
fn frames<Msg: Clone + 'static>(inside: fn() -> View<Msg>) -> View<Msg> {
    let rows = (0..4).map(|_| {
        let boxes = (0..7).map(|_| box_(Orientation::Horizontal, [inside()]).class("frame"));
        box_(Orientation::Horizontal, boxes).halign(Align::Start)
    });
    box_(Orientation::Vertical, rows)
}

/// The colours that are next to each other, across each row and down each column.
fn neighbours(picture: &Picture) -> impl Iterator<Item = [[u8; 4]; 2]> {
    let columns = (0..picture.width).map(|x| picture.column(x));
    let lines = picture.rows().map(<[_]>::to_vec).chain(columns);
    lines.flat_map(|line| {
        let pairs = line.array_windows().copied();
        pairs.filter(|[a, b]| a != b).collect::<Vec<_>>()
    })
}

/// The mark of the focus is one with the border, as the theme has it: 1 px each.
// Mutation check: round the offset of an outline by itself.
#[test]
fn an_outline_touches_the_border_that_it_is_in() {
    let view = |(): &()| -> View<()> { frames(|| label("").class("a")) };
    let css = ".frame { min-width: 13px; min-height: 9px; margin: 1px 2px 2px 1px;
               border: 1px solid #000; outline: 1px solid #00f; outline-offset: -2px; }";
    for scale in BETWEEN {
        let picture = shown(scale, css, view, Vec::new());
        let mut both = 0;
        for pair in neighbours(&picture) {
            both += usize::from(pair == [BLACK, BLUE]);
        }
        assert!(both > 28, "{scale:?}: there are some");
        for (row, line) in picture.rows().enumerate() {
            for run in line.chunk_by(|a, b| a == b).collect::<Vec<_>>().windows(3) {
                // From white over black to blue, or it is along the border.
                let is_out = run[0][0] == WHITE && run[1][0] == BLACK && run[1].len() < 4;
                assert!(!is_out || run[2][0] == BLUE, "{scale:?}, row {row}");
            }
        }
    }
}

/// What fills a box begins where its border ends, and so does what fills that.
// Mutation checks: leave out `with_inside`; have `Scale::allocation` round the content by itself.
#[test]
fn nothing_shows_between_a_border_and_what_fills_the_box() {
    let of_boxes = |(): &()| -> View<()> {
        frames(|| {
            let within = label("").class("within");
            box_(Orientation::Horizontal, [within]).class("fill")
        })
    };
    use crate::view::builders::{DrawingAreaExt as _, drawing_area};
    let of_drawings = |(): &()| -> View<()> {
        frames(|| {
            let blue = crate::css::value::Rgba {
                r: 0.0,
                g: 0.0,
                b: 1.0,
                a: 1.0,
            };
            drawing_area(move |canvas, rect, _| {
                let paint = crate::paint::fill_paint(blue);
                crate::scale::draw_rect(canvas, &rect, &paint);
            })
            .content_width(13)
            .content_height(9)
        })
    };
    let css = ".frame { min-width: 13px; min-height: 9px; margin: 1px 2px 2px 1px;
               border: 1px solid #000; background-color: #f00; }
               .fill { background-color: #f00; }
               .within { min-width: 13px; min-height: 9px; background-color: #00f; }";
    for scale in BETWEEN {
        for view in [of_boxes, of_drawings] {
            let picture = shown(scale, css, view, Vec::new());
            let all = || picture.rows().flatten();
            assert!(all().any(|pixel| *pixel == BLUE), "it is filled");
            let left = all().filter(|pixel| **pixel == RED).count();
            assert_eq!(left, 0, "{scale:?}: the box shows");
        }
    }
}

/// A row at the edge of what scrolls it changes up to there, though the border around that is
/// thinner than its share. [`Painting::Check`] compares it.
// Mutation checks: have `Tree::drawn` clip by `Scale::rect`, or by the scroller alone and not what
// that is in.
#[test]
fn a_row_changes_up_to_the_border_around_its_scroller() {
    use crate::view::builders::scrolled_window;
    let view = |(): &()| -> View<()> {
        let rows = ["one", "two", "three", "four"].map(|it| button(it).class("row"));
        let rows = scrolled_window(box_(Orientation::Vertical, rows)).class("list");
        let within = box_(Orientation::Vertical, [rows]).class("frame");
        box_(Orientation::Vertical, [within]).class("frame")
    };
    let motion = |x, y| ScriptStep::Event(InputEvent::PointerMotion { x, y, time_ms: 0 });
    let settle = || (0..4).map(|_| ScriptStep::Advance(Duration::from_millis(300)));
    for scale in BETWEEN {
        for margin in 0..5 {
            for is_nested in [false, true] {
                let frame = u8::from(is_nested);
                let css = format!(
                    ".frame {{ border: {frame}px solid #000; }}
                     .page > .frame {{ margin: {margin}px; }}
                     .list {{ border: 1px solid #000; min-width: 90px; min-height: 41px; }}
                     .row {{ min-height: 20px; padding: 0; margin: 0; border: none;
                             border-radius: 0; background-color: #f00; }}
                     .row:hover {{ background-color: #00f; }}"
                );
                let mut steps: Vec<_> = settle().collect();
                let (x, y) = (f64::from(margin) + 20.0, f64::from(margin) + 10.0);
                steps.push(motion(x, y));
                steps.extend(settle());
                let picture = shown(scale, &css, view, steps);
                let blue = picture.rows().flatten().filter(|is| **is == BLUE);
                assert!(blue.count() > 500, "{scale:?}: the pointer is on a row");
            }
        }
    }
}

/// What is in a box is painted by the edges of its border also if only that is painted anew, and
/// the box is somewhere else. [`Painting::Check`] compares it.
// Mutation check: in `paint_one`, leave out `with_inside` for a node that is apart.
#[test]
fn what_is_far_from_its_box_is_where_it_was() {
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    let view = |(): &()| -> View<()> {
        let far = box_(Orientation::Vertical, []).class("far");
        let of_far = box_(Orientation::Vertical, [far]).class("o");
        let both = [of_far, button("").class("b")];
        let both = both.map(|it| it.halign(Align::Start).valign(Align::Start));
        box_(Orientation::Horizontal, both).halign(Align::Start)
    };
    let settle = || (0..4).map(|_| ScriptStep::Advance(Duration::from_millis(300)));
    for scale in BETWEEN {
        for margin in 0..=3 {
            let css = format!(
                ".o {{ margin: {margin}px; border: 1px solid #000; }}
                 .far {{ min-width: 8px; min-height: 8px; box-shadow: 78px 0 0 #00f; }}
                 .b {{ margin: 0 0 0 100px; padding: 0; border: none; min-width: 20px;
                       min-height: 20px; box-shadow: none; background-image: none;
                       background-color: #f00; }}
                 .b:hover {{ background-color: #0f0; }}"
            );
            let mut steps: Vec<_> = settle().collect();
            steps.push(ScriptStep::Event(InputEvent::PointerMotion {
                x: 118.0,
                y: 10.0,
                time_ms: 0,
            }));
            steps.extend(settle());
            let picture = shown(scale, &css, view, steps);
            for colour in [BLUE, GREEN] {
                let is_there = picture.rows().flatten().any(|is| *is == colour);
                assert!(is_there, "{scale:?}, {margin}: {colour:?}");
            }
        }
    }
}

/// A caret is whole pixels wherever it is: a line, or a block while what is typed takes the place
/// of what is there. What it is on is seen in it, and is what it was when it goes.
// Mutation checks: in `paint_caret_now`, draw `placed` without `scale::draw_rect`, or clip to it
// without `scale::clip_rect`.
#[test]
fn a_caret_is_whole_pixels() {
    use crate::view::builders::{editable_label, entry, password_entry, search_entry, spin_button};
    let fields: [fn(&()) -> View<()>; 5] = [
        |()| entry("WW").halign(Align::Start),
        |()| search_entry("WW").halign(Align::Start),
        |()| password_entry("WW").halign(Align::Start),
        |()| spin_button(55.0, 0.0, 99.0).halign(Align::Start),
        |()| editable_label("WW").halign(Align::Start),
    ];
    let pointer = |x, y| InputEvent::PointerMotion { x, y, time_ms: 0 };
    let press = |pressed| InputEvent::PointerButton {
        button: crate::window::pointer::BTN_LEFT,
        pressed,
        serial: 0,
        time_ms: 0,
    };
    let key = |name| InputEvent::Key(crate::widgets::headless::Headless::key(name));
    let settle = || (0..4).map(|_| ScriptStep::Advance(Duration::from_millis(300)));
    for scale in BETWEEN {
        for (index, field) in fields.into_iter().enumerate() {
            for margin in 0..4 {
                // Room for the caret above the letters and below them.
                let css = format!(
                    "entry, search, password, spinbutton, editablelabel {{
                         margin: {margin}px; font-size: 13px; line-height: 2; }}
                     button {{ color: transparent; }}"
                );
                let caret = |keys: &[&'static str]| {
                    let mut steps: Vec<_> = settle().collect();
                    let click = [pointer(8.0, 14.0), press(true), press(false)];
                    let events = click.into_iter().chain(keys.iter().map(|name| key(name)));
                    for event in events {
                        steps.push(ScriptStep::Event(event));
                        steps.push(ScriptStep::Advance(Duration::ZERO));
                    }
                    steps.extend(settle());
                    let picture = shown(scale, &css, field, steps);
                    let about = format!("{scale:?}, field {index}, {margin}, {keys:?}");
                    let rows: Vec<_> = picture.rows().map(<[_]>::to_vec).collect();
                    let is_white = |row: &Vec<[u8; 4]>| row.iter().all(|is| *is == WHITE);
                    let first = rows.iter().position(|row| !is_white(row));
                    let last = rows.iter().rposition(|row| !is_white(row));
                    let (first, last) = first.zip(last).expect(&about);
                    // There is only the caret above the letters and below them.
                    let across = |row: &[[u8; 4]]| {
                        let runs = row.chunk_by(|a, b| a == b);
                        let runs: Vec<_> = runs.map(|run| (run[0], run.len())).collect();
                        let [before @ .., (BLACK, wide), (WHITE, _)] = &runs[..] else {
                            panic!("{about}: {runs:?}");
                        };
                        let start: usize = before.iter().map(|(_, long)| long).sum();
                        assert!(
                            before.iter().all(|(is, _)| *is == WHITE),
                            "{about}: {runs:?}"
                        );
                        (start, *wide)
                    };
                    let is = across(&rows[first]);
                    assert_eq!(across(&rows[last]), is, "{about}");
                    // Where what it is on is seen in it.
                    let (start, wide) = is;
                    let inks = rows[first..=last]
                        .iter()
                        .filter(|row| row[start..start + wide].iter().any(|is| *is != BLACK));
                    (is, inks.count(), rows)
                };
                let (thin, _, without) = caret(&["Home"]);
                assert_eq!(
                    thin.1,
                    scale.thickness(1.0) as usize,
                    "{scale:?}, field {index}"
                );
                let (block, inks, rows) = caret(&["Home", "Insert"]);
                assert_eq!(block.0, thin.0, "{scale:?}, field {index}");
                assert!(
                    block.1 > 4 && inks > 2,
                    "{scale:?}, field {index}: {block:?}, {inks}"
                );
                // The next letter is as it was, up to there.
                let next = block.0 + block.1;
                for (is, was) in rows.iter().zip(&without) {
                    assert_eq!(
                        is[next..],
                        was[next..],
                        "{scale:?}, field {index}, {margin}"
                    );
                }
                let (after, ..) = caret(&["Home", "Insert", "Insert"]);
                assert_eq!(after, thin, "{scale:?}, field {index}");
            }
        }
    }
}

/// What marks a check box is in the middle of it, though its border is thinner than its share.
// Mutation checks: leave out `with_inside` around `paint_icon_source`; have `icon_box_in_pixels`
// go by `Scale::edge` at every scale; leave out the pixel more of `shape_box_in_pixels`.
#[test]
fn a_mark_is_in_the_middle_of_its_box() {
    use crate::widgets::check_button::{CheckButtonExt as _, check_button};
    let view = |(): &()| -> View<()> {
        let check = check_button("").inconsistent(true).halign(Align::Start);
        box_(Orientation::Vertical, [check])
    };
    for scale in BETWEEN {
        for margin in 0..4 {
            // The button itself draws one too.
            let css = format!(
                "checkbutton {{ color: transparent; margin: {margin}px; }}
                 check {{ min-width: 14px; min-height: 14px; border: 1px solid #000;
                          color: #00f; -gtk-icon-source: builtin; }}"
            );
            let picture = shown(scale, &css, view, Vec::new());
            let pixels = || {
                let rows = picture.rows().enumerate();
                rows.flat_map(|(y, row)| row.iter().enumerate().map(move |(x, is)| ([x, y], is)))
            };
            for side in [0, 1] {
                let edge = || pixels().filter(|(_, is)| **is == BLACK);
                let edge = || edge().map(|(at, _)| at[side]);
                let (first, last) = (edge().min().expect("a border"), edge().max().expect("one"));
                let (mut sum, mut all) = (0.0, 0.0);
                for (at, is) in pixels().filter(|(_, is)| **is != BLACK) {
                    let ink = f64::from(255 - is[1]);
                    sum += ink * at[side] as f64;
                    all += ink;
                }
                assert!(all > 0.0, "{scale:?}: there is a mark");
                let off = sum / all - (first + last) as f64 / 2.0;
                assert!(off.abs() < 0.1, "{scale:?}, {margin}, side {side}: {off}");
            }
        }
    }
}

/// The mark of a day is as thick in each row of days, and so is the line under large text.
// Mutation checks: draw either as any other rectangle.
#[test]
fn lines_of_more_than_one_pixel_are_as_thick_everywhere() {
    use crate::widgets::calendar::{CalendarExt as _, calendar};
    /// How many rows are dark for this long, for each line.
    fn thick(picture: &Picture, long: usize) -> Vec<usize> {
        let is_line = picture.rows().map(|row| {
            let dark = |run: &[[u8; 4]]| run[0] == BLACK && run.len() >= long;
            row.chunk_by(|a, b| a == b).any(dark)
        });
        let is_line: Vec<bool> = is_line.collect();
        let last = is_line.last() == Some(&true);
        let runs = is_line.chunk_by(|a, b| a == b).filter(|run| run[0]);
        let mut runs: Vec<_> = runs.map(<[_]>::len).collect();
        // That one goes on below the window.
        runs.truncate(runs.len() - usize::from(last));
        runs
    }
    let days = |(): &()| -> View<()> {
        let days = [1, 8, 15, 22, 29].into_iter();
        days.fold(calendar(2026, 1, 1), |it, day| it.mark_day(day))
    };
    let text = |(): &()| -> View<()> {
        let lines = (0..3).map(|_| label("<u>mmmm</u>").markup(true).halign(Align::Start));
        box_(Orientation::Vertical, lines)
    };
    for scale in BETWEEN {
        let want = scale.thickness(2.0) as usize;
        for top in 0..5 {
            let css = format!("calendar {{ margin-top: {top}px; font-size: 7px; }}");
            let picture = shown(scale, &css, days, Vec::new());
            let is = thick(&picture, scale.edge(12.0) as usize);
            assert!(!is.is_empty(), "{scale:?}: a day is marked");
            assert!(is.iter().all(|is| *is == want), "{scale:?}, {top}: {is:?}");
            let css =
                format!("label {{ margin-top: {top}px; font-size: 24px; line-height: 0.9; }}");
            let picture = shown(scale, &css, text, Vec::new());
            let is = thick(&picture, scale.edge(50.0) as usize);
            assert!(is.len() >= 2, "{scale:?}: {is:?}");
            assert!(is.iter().all(|is| *is == want), "{scale:?}, {top}: {is:?}");
        }
    }
}

/// Text on a screen with twice the pixels is that of a font of twice the size, and so for each
/// scale between: it has all the pixels, and stands on the edge of one.
// Mutation checks: in `Tree::paint_part`, paint into a picture of the old size and enlarge that;
// have `Scale::baseline` give back what it is given.
#[test]
fn text_has_all_the_pixels() {
    let view = |(): &()| -> View<()> { label("Hill").halign(Align::Start) };
    for (scale, font) in SCALES.into_iter().zip([20, 24, 28, 32]) {
        let picture = shown(scale, "label { font-size: 16px; }", view, Vec::new());
        // The same letters at the same place, but for less than a pixel.
        let ink = |picture: &Picture| -> f64 {
            let pixels = picture.rows().flatten();
            pixels.map(|pixel| f64::from(255 - pixel[0]) / 255.0).sum()
        };
        let want = shown(
            Scale::ONE,
            &format!("label {{ font-size: {font}px; }}"),
            view,
            Vec::new(),
        );
        let (is, want) = (ink(&picture), ink(&want));
        assert!(
            (is / want - 1.0).abs() < 0.02,
            "{scale:?}: {is} and not {want}"
        );
        // The letters stand on a line: right above it their stems are as dark as anywhere, and
        // right below it is nothing.
        let dark: Vec<f64> = picture
            .rows()
            .map(|row| {
                row.iter()
                    .map(|pixel| f64::from(255 - pixel[0]) / 255.0)
                    .sum()
            })
            .collect();
        let last = dark.iter().rposition(|ink| *ink > 0.0).expect("some text");
        assert!(
            dark[last] > 0.95 * dark[last - 1],
            "{scale:?}: the letters end between two pixels: {:?}",
            &dark[last - 3..=last]
        );
    }
}

/// A line breaks where it does at scale 1.
// Mutation check: lay the window out with the size of its picture.
#[test]
fn a_text_has_its_lines_at_any_scale() {
    let view =
        |(): &()| -> View<()> { label("one two three four five six seven eight nine").wrap(true) };
    let css = "label { line-height: 2; font-size: 10px; }";
    // Some lines of text have a gap in them, but none is as high as the one between two.
    let lines = |picture: &Picture, scale: Scale| {
        let is_empty = picture
            .rows()
            .map(|row| row.iter().all(|pixel| *pixel == WHITE));
        let is_empty: Vec<bool> = is_empty.collect();
        let gaps = is_empty.chunk_by(|a, b| a == b);
        let gap = scale.edge(4.0) as usize;
        gaps.filter(|run| run[0] && run.len() >= gap).count()
    };
    let one = lines(&shown(Scale::ONE, css, view, Vec::new()), Scale::ONE);
    assert!(one > 2, "it wraps: {one}");
    for scale in SCALES {
        let picture = shown(scale, css, view, Vec::new());
        assert_eq!(lines(&picture, scale), one, "{scale:?}");
    }
}

/// An icon is drawn with as many pixels as it has on the screen.
// Mutation checks: ask the theme for the size on the surface, or for the next whole scale; put it
// where it is without rounding.
#[test]
fn an_icon_is_drawn_for_its_pixels() {
    let view = |(): &()| -> View<()> { image_named("ring").halign(Align::Start) };
    let css = "image { -gtk-icon-size: 16px; margin: 3px; }";
    for scale in SCALES {
        let picture = shown(scale, css, view, Vec::new());
        let side = (16.0 * scale.factor()).round() as usize;
        let icon = theme()
            .render("ring", side as u32, 1, false, &PALETTE)
            .expect("an icon of the theme");
        let mut want = Surface::new_raster_n32_premul(side as i32, side as i32).expect("a surface");
        want.canvas().clear(skia_rs_safe::core::Color::WHITE);
        want.canvas().draw_image(&icon, 0.0, 0.0, None);
        let at = scale.edge(3.0) as usize;
        for y in 0..side {
            let is: Vec<u8> = picture.row(at + y)[at..at + side].as_flattened().to_vec();
            let row = &want.pixels()[y * side * 4..(y + 1) * side * 4];
            assert!(is == row, "{scale:?}, row {y}");
        }
    }
}

/// What a program sends as pixels is mostly larger than it is shown, and has thin lines: these are
/// there, and as dark, wherever they are in it.
// Mutation checks: have `is_averaged` say no; or only of what gets less than half as large.
#[test]
fn a_smaller_picture_has_all_its_lines() {
    use crate::widgets::picture::{DecodedPicture, picture_sized};
    /// A line of 2 px in a picture of `SIDE`, which stands or lies, after `AT` others.
    fn line<const SIDE: usize, const AT: usize, const LIES: bool>((): &()) -> View<()> {
        let pixels = (0..SIDE * SIDE).flat_map(|index| {
            let at = if LIES { index / SIDE } else { index % SIDE };
            [0, 0, 0, if (AT..AT + 2).contains(&at) { 255 } else { 0 }]
        });
        let side = SIDE as u32;
        let pixels = icedtea_contract::Pixels::new(side, side, pixels.collect());
        let picture = DecodedPicture::from_pixels(pixels.expect("all of them"), side);
        picture_sized(&picture.expect("a picture"), 16, 16).halign(Align::Start)
    }
    type Lines = [fn(&()) -> View<()>; 8];
    let large: Lines = [
        line::<64, 20, false>,
        line::<64, 21, false>,
        line::<64, 22, false>,
        line::<64, 23, false>,
        line::<64, 20, true>,
        line::<64, 21, true>,
        line::<64, 22, true>,
        line::<64, 23, true>,
    ];
    let small: Lines = [
        line::<22, 8, false>,
        line::<22, 9, false>,
        line::<22, 10, false>,
        line::<22, 11, false>,
        line::<22, 8, true>,
        line::<22, 9, true>,
        line::<22, 10, true>,
        line::<22, 11, true>,
    ];
    let scales = [120, 150, 180, 240].map(Scale::from_120ths);
    for (scale, lines, had) in scales
        .into_iter()
        .map(|scale| (scale, large, 64.0))
        .chain(scales[..2].iter().map(|scale| (*scale, small, 22.0)))
    {
        let side = f64::from(16.0 * scale.factor());
        for (index, view) in lines.into_iter().enumerate() {
            let picture = shown(scale, "", view, Vec::new());
            let ink = |line: &[[u8; 4]]| -> f64 {
                line.iter().map(|px| f64::from(255 - px[0]) / 255.0).sum()
            };
            // Across the line, wherever that is done.
            let across: Vec<f64> = if index < 4 {
                picture.rows().map(ink).collect()
            } else {
                (0..picture.width)
                    .map(|x| ink(&picture.column(x)))
                    .collect()
            };
            let want = 2.0 / had * side;
            for (at, is) in across[..side as usize].iter().enumerate() {
                assert!(
                    (is - want).abs() < want * 0.05,
                    "{scale:?}, {had} px, {index}, {at}: {is}"
                );
            }
        }
    }
}

/// A surface that comes to another output is as if it had been there from the start, and what is
/// painted after that, too.
// Mutation check: take the damage in pixels of the surface.
#[test]
fn another_scale_is_heeded_at_once() {
    let view = |(): &()| -> View<()> {
        let buttons = ["one", "two"].map(button);
        box_(Orientation::Horizontal, buttons).halign(Align::Start)
    };
    let css = "button { border: 1px solid #000; padding: 3px; margin: 2px; }
               button:hover { background-color: #f00; box-shadow: 0 0 3px #00f; }";
    let to = |x: f64| {
        ScriptStep::Event(InputEvent::PointerEnter {
            x,
            y: 8.0,
            serial: 0,
            target: SurfaceTarget::Window,
        })
    };
    let all = [Scale::ONE].into_iter().chain(SCALES);
    for scale in all.clone() {
        let want = shown(scale, css, view, vec![to(8.0)]);
        for before in all.clone() {
            let steps = vec![to(8.0), ScriptStep::Output(SIZE, scale)];
            let is = shown(before, css, view, steps);
            let bytes = scale.buffer_size(SIZE);
            assert_eq!(is.bytes.len(), bytes.0 as usize * bytes.1 as usize * 4);
            assert!(is.bytes == want.bytes, "{scale:?} after {before:?}");
        }
    }
}
