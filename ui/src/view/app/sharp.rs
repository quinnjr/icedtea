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
        box_(Orientation::Vertical, [view(model), rest]).class("page")
    };
    let app = App::new((), |(), _| Cmd::None, page)
        .with_sheet(CompiledSheet::compile(&css))
        .with_fonts(FontDatabase::probe_only())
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

fn boxes((): &()) -> View<()> {
    let boxes = (0..15).map(|_| label("").class("a"));
    box_(Orientation::Horizontal, boxes).halign(Align::Start)
}

/// A border of 1 px is whole pixels everywhere, and as many on each side of each box: never one
/// that is half of two, nor two for one box and one for the next.
// Mutation checks: in `Scale::allocation`, leave the borders as they are times the scale; in
// `paint_node_with_children`, do not go to pixels.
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
        let mut out = format!("P6 {} {} 255\n", side * 2, side).into_bytes();
        for y in 0..side {
            for p in &picture.row(at + y)[at..at + side] {
                out.extend(&p[..3]);
            }
            for p in want.pixels()[y * side * 4..(y + 1) * side * 4]
                .as_chunks::<4>()
                .0
            {
                out.extend(&p[..3]);
            }
        }
        std::fs::write(
            "/tmp/claude-1000/s/157714292371/scratchpad/st-dbg/icon.ppm",
            out,
        )
        .unwrap();
        for y in 0..side {
            let is: Vec<u8> = picture.row(at + y)[at..at + side].as_flattened().to_vec();
            let row = &want.pixels()[y * side * 4..(y + 1) * side * 4];
            assert!(is == row, "{scale:?}, row {y}");
        }
    }
}

/// A surface that comes to another output is as if it had been there from the start, and what is
/// painted after that, too.
// Mutation checks: in `Shown::set_scale`, do not have all painted; take the damage in pixels of
// the surface.
#[test]
fn another_scale_is_heeded_at_once() {
    let view = |(): &()| -> View<()> {
        let buttons = ["one", "two"].map(|text| button(text));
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
