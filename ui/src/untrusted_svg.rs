//! SVG documents another process names, made safe to parse and to draw.
//!
//! The renderer trusts a document in ways a file of a hundred bytes can
//! exploit. What it does with each kind of drawing, and what is done here:
//!
//! | Drawing | What its cost follows in the renderer | Here |
//! |---|---|---|
//! | `<circle>`, and an `<ellipse>` that is one | its radius: every pixel, on screen or not | redrawn as a path |
//! | `<line>` | its length, pixel by pixel | redrawn as a path (which also gives it its width) |
//! | a stroke of no width, on anything | the length of the outline | given a width too small to see |
//! | dashes | the length over the dash | dropped: drawn solid |
//! | fills, and strokes with a width | edges x rows of the picture, and its pixels | [`work`] |
//! | curves in a stroke | up to 4096 points each, by their size | [`work`] |
//! | `clip-path` | 16 samples a pixel x the outline's points | [`work`] |
//! | `opacity` on a group | the whole picture, once a group | [`work`] |
//! | gradients | their stops, for each pixel | [`work`] |
//! | transforms, `viewBox` | nothing themselves; they scale all of the above | followed by [`work`] |
//! | `<use>` | whatever it names, each time | followed by [`work`] |
//! | `<text>` | its characters (it has no font, and draws nothing) | [`work`] |
//! | `<image>` | what the embedded file declares | refused |
//! | patterns, masks, filters | not implemented: a flat colour, or nothing | - |

use std::collections::HashMap;

use skia_rs_safe::codec::Image;
use skia_rs_safe::core::{Matrix, Point, Rect};
use skia_rs_safe::path::{Path, PathBuilder, PathElement};
use skia_rs_safe::svg::{
    AlignX, AlignY, MeetOrSlice, SvgDom, SvgNode, SvgNodeKind, SvgPaint, apply_stylesheet,
};

use crate::icons::Palette;
use crate::icons::render::rasterise;
use crate::icons::symbolic::{self, MAX_SVG_DEPTH};

/// The longest document read. Far past any icon that is only shapes.
const MAX_TEXT: usize = 1024 * 1024;

/// The most `;` or `=` in one tag, and `;` in the stylesheets: the parsers
/// compare each declaration and attribute with all before it.
const MAX_DECLARATIONS: usize = 1024;

/// The most spaces in one selector: its parser recurses at each.
const MAX_SELECTOR_SPACES: usize = 256;

/// The most stylesheet, in bytes copied to each of its selectors and in bytes
/// held against each element.
const MAX_STYLE_WORK: usize = 16 * 1024 * 1024;

/// The most one document's drawing may cost. A unit is one edge tested
/// against one line of pixels, or work that takes about as long: a few
/// nanoseconds. At the size of a card's icon an ordinary one takes a
/// thousandth of this, and the costliest of those installed (one
/// clipped many times over) less than half.
const MAX_WORK: u64 = 100_000_000;

/// What an element costs whatever it is, for the state the renderer builds
/// for it.
const ELEMENT_WORK: u64 = 64;

/// What a gradient costs for each pixel, before its stops are looked at.
const GRADIENT_WORK: u64 = 32;

/// The longest reference (`url(#id)`, `#id`): the renderer copies an
/// inherited one for every element under it.
const MAX_REFERENCE: usize = 1024;

/// The largest coordinate, in the document or on screen, the renderer's `f32`
/// arithmetic keeps finite from end to end.
const MAX_COORDINATE: f32 = 1e15;

/// Above this, `f32` is too coarse for a curve ever to look flat, and the
/// renderer splits it as far as it may.
const MAX_EXACT: f32 = 262_144.0;

/// The most points the renderer splits one curve into.
const MAX_CURVE_POINTS: u64 = 4096;

/// Whether `text` can be handed to the SVG parser: whether parsing it, its
/// attributes and its stylesheets takes time in keeping with its length.
///
/// Decided on the text itself, as the parser would be done with (or stuck in)
/// all of this before there is a document to look at.
pub(crate) fn text_fits(text: &str) -> bool {
    let count = |text: &str, byte: u8| text.bytes().filter(|b| *b == byte).count();
    if text.len() > MAX_TEXT {
        return false;
    }
    let tags_fit = text
        .split('<')
        .all(|tag| count(tag, b';') <= MAX_DECLARATIONS && count(tag, b'=') <= MAX_DECLARATIONS);
    if !tags_fit {
        return false;
    }
    // From the first stylesheet's start to the last one's end, whatever is in
    // between: comments and CDATA sections can hide where one really ends.
    let is_style = |tag: &str| {
        let name = tag
            .split(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '/'))
            .next()
            .unwrap_or_default();
        name.rsplit(':').next() == Some("style")
    };
    let mut styles = text
        .match_indices('<')
        .map(|(at, _)| at)
        .filter(|at| is_style(text[at + 1..].trim_start_matches('/')));
    let Some(start) = styles.next() else {
        return true;
    };
    let css = &text[start..styles.next_back().unwrap_or(text.len())];
    // A character reference could stand for any of what is counted here.
    !css.contains('&')
        && count(css, b';') <= MAX_DECLARATIONS
        && (count(css, b',') + 1).saturating_mul(css.len()) <= MAX_STYLE_WORK
        && css
            .split([',', '{', '}', ';'])
            .all(|part| count(part, b' ') <= MAX_SELECTOR_SPACES)
}

/// A document that was found safe to draw, at the size it was found so.
///
/// Only [`tame`] makes one and nothing changes one, so what is drawn is what
/// was measured: a change made in between (a symbolic icon's new colours,
/// say, which fill shapes that had no fill) would be work nobody counted.
pub(crate) struct Tamed {
    dom: SvgDom,
    px: i32,
}

impl Tamed {
    pub(crate) fn draw(&self) -> Option<Image> {
        rasterise(&self.dom, self.px)
    }
}

/// Make a parsed document safe to render at `px` x `px`, or refuse it; see
/// the [module](self) for what is changed. A symbolic one takes the colours
/// of `recolour` first.
///
/// Refused are an `<image>` (an embedded one is decoded with no check of what
/// it declares, see [`crate::decode`]; an external one is never drawn), a
/// `<use>` of anything but an element of the document, a stylesheet too long
/// to match against every element, and drawing past [`MAX_WORK`].
pub(crate) fn tame(mut dom: SvgDom, px: i32, recolour: Option<&Palette>) -> Option<Tamed> {
    if !styles_fit(&dom) {
        return None;
    }
    if let Some(palette) = recolour {
        dom = symbolic::recolour(&dom, palette);
    }
    // Resolve the styles now, as the renderer would: they can set a dash too.
    let sheet = std::mem::take(&mut dom.stylesheet);
    apply_stylesheet(&mut dom, &sheet);
    let mut stack = vec![&mut dom.root];
    while let Some(node) = stack.pop() {
        normalise(node)?;
        stack.extend(&mut node.children);
    }
    work(&dom, px).map(|_| Tamed { dom, px })
}

/// Whether the stylesheet can be matched against, and copied to, every
/// element.
fn styles_fit(dom: &SvgDom) -> bool {
    if dom.stylesheet.rules.is_empty() {
        return true;
    }
    let mut bytes = 0usize;
    for rule in &dom.stylesheet.rules {
        for (name, value) in rule.declarations.iter() {
            bytes = bytes.saturating_add(name.len() + value.len());
        }
    }
    let mut elements = 0usize;
    let mut stack = vec![&dom.root];
    while let Some(node) = stack.pop() {
        // Each class of an element is one more thing to match.
        elements += 1 + node.classes.len();
        if let Some(css) = node.attributes.get("__text_content") {
            bytes = bytes.saturating_add(css.len());
        }
        stack.extend(&node.children);
    }
    bytes.saturating_mul(elements) <= MAX_STYLE_WORK
}

/// Replace what the renderer draws without regard for the picture's edges by
/// a path, which it clips. `None` for what may not be drawn at all.
fn normalise(node: &mut SvgNode) -> Option<()> {
    let path = match &node.kind {
        SvgNodeKind::Image(_) => return None,
        // One that names nothing draws nothing.
        SvgNodeKind::Use(href)
            if !(href.is_empty() || href.starts_with('#')) || href.len() > MAX_REFERENCE =>
        {
            return None;
        }
        SvgNodeKind::Circle(c) => Some(oval(c.cx, c.cy, c.r, c.r)),
        SvgNodeKind::Ellipse(e) => Some(oval(e.cx, e.cy, e.rx, e.ry)),
        SvgNodeKind::Line(line) => {
            let mut path = PathBuilder::new();
            path.move_to(line.x1, line.y1);
            path.line_to(line.x2, line.y2);
            // A line has no inside, and filling one costs a pass over it.
            node.fill = Some(SvgPaint::None);
            Some(path.build())
        }
        _ => None,
    };
    if let Some(path) = path {
        node.kind = SvgNodeKind::Path(Box::new(path));
    }
    for paint in [&node.fill, &node.stroke] {
        if let Some(SvgPaint::Url(url, _)) = paint
            && url.len() > MAX_REFERENCE
        {
            return None;
        }
    }
    if node
        .attributes
        .get("clip-path")
        .is_some_and(|clip| clip.len() > MAX_REFERENCE)
    {
        return None;
    }
    if let Some(width) = &mut node.stroke_width {
        // Not `<= 0.0`: that lets a NaN through.
        let drawn = *width > 0.0;
        if !drawn {
            *width = f32::MIN_POSITIVE;
        }
    }
    node.attributes.remove("style");
    node.attributes.remove("stroke-dasharray");
    Some(())
}

/// An ellipse as four cubics (the renderer flattens a conic as if it had no
/// weight, which bulges). Nothing for one without an inside, as SVG has it.
fn oval(cx: f32, cy: f32, rx: f32, ry: f32) -> Path {
    /// How far along its tangent a quarter circle's control point lies.
    const KAPPA: f32 = 0.552_284_8;
    let mut path = PathBuilder::new();
    if rx > 0.0 && ry > 0.0 {
        let (kx, ky) = (rx * KAPPA, ry * KAPPA);
        let (left, right, top, bottom) = (cx - rx, cx + rx, cy - ry, cy + ry);
        path.move_to(right, cy);
        path.cubic_to(right, cy + ky, cx + kx, bottom, cx, bottom);
        path.cubic_to(cx - kx, bottom, left, cy + ky, left, cy);
        path.cubic_to(left, cy - ky, cx - kx, top, cx, top);
        path.cubic_to(cx + kx, top, right, cy - ky, right, cy);
        path.close();
    }
    path.build()
}

/// What an element passes on to those inside it, as far as cost goes.
#[derive(Clone, Copy)]
struct Inherited {
    matrix: Matrix,
    /// What the fill costs for each pixel past what a flat colour does;
    /// `None` when not filled.
    fill: Option<u64>,
    /// As `fill`, for the stroke.
    stroke: Option<u64>,
    stroke_width: f32,
    /// How many copies of the clip mask the renderer holds: one for each
    /// element open since the first `clip-path`.
    masks: u64,
}

/// What rendering `dom` at `px` x `px` costs, in the units of [`MAX_WORK`].
/// `None` if that is more than [`MAX_WORK`], if elements nest past
/// [`MAX_SVG_DEPTH`], or if a coordinate leaves what `f32` can hold.
///
/// Walks the document as the renderer does, and adds up what it would do, so
/// the answer is the same on every machine. It costs no more than the drawing
/// itself: it stops as soon as the sum is too high.
fn work(dom: &SvgDom, px: i32) -> Option<u64> {
    let mut ids = HashMap::new();
    let mut stack = vec![&dom.root];
    while let Some(node) = stack.pop() {
        // The last element with an id is the one a reference finds.
        if let Some(id) = &node.id {
            ids.insert(id.as_str(), node);
        }
        // Reversed, so nodes are visited in document order.
        stack.extend(node.children.iter().rev());
    }
    let mut bounded = HashMap::new();
    subtree_size(&dom.root, &mut bounded);

    let side = px.max(1) as f32;
    let Some(matrix) = viewbox_matrix(dom, side) else {
        // Nothing is drawn.
        return Some(0);
    };
    let mut meter = Meter { side, spent: 0 };
    let root = Inherited {
        matrix,
        fill: Some(0),
        stroke: None,
        stroke_width: 1.0,
        masks: 0,
    };
    let mut stack = vec![(&dom.root, root, 1usize)];
    while let Some((node, parent, depth)) = stack.pop() {
        if depth > MAX_SVG_DEPTH {
            return None;
        }
        meter.spend(ELEMENT_WORK)?;
        if !node.visible {
            continue;
        }
        let state = meter.element(node, parent, &ids)?;
        match &node.kind {
            SvgNodeKind::Use(href) => {
                if let Some(used) = ids.get(href.trim_start_matches('#')) {
                    stack.push((used, state, depth + 1));
                }
            }
            SvgNodeKind::Svg | SvgNodeKind::Group | SvgNodeKind::Unknown(_) => {
                // The bounds of all it holds, for a gradient it may not have.
                meter.spend(bounded.get(&std::ptr::from_ref(node)).copied().unwrap_or(0))?;
                stack.extend(node.children.iter().map(|child| (child, state, depth + 1)));
            }
            _ => {}
        }
    }
    Some(meter.spent)
}

/// The elements in and under `node`, noted for each of them that has any.
fn subtree_size(node: &SvgNode, sizes: &mut HashMap<*const SvgNode, u64>) -> u64 {
    // As deep as the parser's own limit, which `MAX_SVG_DEPTH` is.
    let size = 1 + node
        .children
        .iter()
        .map(|child| subtree_size(child, sizes))
        .sum::<u64>();
    if !node.children.is_empty() {
        sizes.insert(std::ptr::from_ref(node), size);
    }
    size
}

/// Adds up what a render does, and says when it is too much.
struct Meter {
    /// The picture's width and height.
    side: f32,
    spent: u64,
}

impl Meter {
    fn spend(&mut self, units: u64) -> Option<()> {
        self.spent = self.spent.saturating_add(units);
        (self.spent <= MAX_WORK).then_some(())
    }

    /// The picture's pixels.
    fn area(&self) -> u64 {
        (self.side * self.side) as u64
    }

    /// Charge for `node` itself, without its children, and return what they
    /// inherit.
    fn element(
        &mut self,
        node: &SvgNode,
        parent: Inherited,
        ids: &HashMap<&str, &SvgNode>,
    ) -> Option<Inherited> {
        let cost_of = |paint: &SvgPaint| match paint {
            SvgPaint::None => None,
            SvgPaint::Url(url, _) => match ids.get(url.trim_start_matches('#')).map(|n| &n.kind) {
                Some(SvgNodeKind::LinearGradient(gradient)) => {
                    Some(GRADIENT_WORK + gradient.stops.len() as u64)
                }
                Some(SvgNodeKind::RadialGradient(gradient)) => {
                    Some(GRADIENT_WORK + gradient.stops.len() as u64)
                }
                _ => Some(0),
            },
            _ => Some(0),
        };
        let mut state = Inherited {
            matrix: parent.matrix.concat(&node.transform),
            fill: node.fill.as_ref().map_or(parent.fill, cost_of),
            stroke: node.stroke.as_ref().map_or(parent.stroke, cost_of),
            stroke_width: node.stroke_width.unwrap_or(parent.stroke_width),
            masks: parent.masks,
        };
        // Both paints are built for every element, drawn or not.
        self.spend(state.fill.unwrap_or(0) + state.stroke.unwrap_or(0))?;

        if let Some(clip) = node.attributes.get("clip-path").and_then(|c| url_id(c))
            && let Some(clip) = ids.get(clip)
            && matches!(clip.kind, SvgNodeKind::ClipPath(_))
            && self.clip(clip, &state.matrix)?
        {
            state.masks = state.masks.max(1);
        }
        if state.masks > 0 {
            // Copied as the element opens, and for each of its two draws.
            state.masks += 1;
            self.spend(3 * state.masks * (self.area() / 16 + 1))?;
        }
        if node.opacity < 1.0 {
            // A layer: cleared, and laid over what is below it.
            self.spend(8 * self.area())?;
        }

        match &node.kind {
            SvgNodeKind::Text(text) => self.spend(8 * text.content.len() as u64)?,
            _ => {
                if let Some(path) = outline(node) {
                    self.draw(&path, &state)?;
                }
            }
        }
        Some(state)
    }

    /// Charge for drawing `path`, filled and stroked as `state` has it.
    fn draw(&mut self, path: &Path, state: &Inherited) -> Option<()> {
        self.spend(2 * path.verb_count() as u64)?;
        let shape = Shape::of(path, &state.matrix)?;
        if let Some(paint) = state.fill {
            self.fill(shape.edges, shape.top, shape.bottom, paint)?;
        }
        if let Some(paint) = state.stroke {
            let m = &state.matrix.values;
            // A mitre reaches four half-widths out.
            let reach =
                2.0 * state.stroke_width * (m[0].abs() + m[1].abs() + m[3].abs() + m[4].abs());
            let points = curve_points(path, 0.25);
            // A round join has five points on each side, a round cap less
            // than the 24 given to each contour.
            let edges = 10 * points + 24 * shape.contours;
            let (top, bottom) = (shape.top - reach, shape.bottom + reach);
            if !in_range(state.stroke_width) || !in_range(top) || !in_range(bottom) {
                return None;
            }
            self.spend(4 * edges)?;
            self.fill(edges, top, bottom, paint)?;
        }
        Some(())
    }

    /// Charge for a fill: four times a row every edge is tested, and then
    /// every pixel of the row may be written,
    /// at `paint` past what a flat colour takes.
    fn fill(&mut self, edges: u64, top: f32, bottom: f32, paint: u64) -> Option<()> {
        let rows = (bottom.ceil().min(self.side) - top.floor().max(0.0)).max(0.0) as u64;
        let row = 4 * edges + self.side as u64 * (8 + paint);
        self.spend(edges.saturating_add(rows.saturating_mul(row)))
    }

    /// Charge for clipping to `clip`. Whether there is anything to clip to:
    /// the renderer ignores one with no shapes in it.
    fn clip(&mut self, clip: &SvgNode, matrix: &Matrix) -> Option<bool> {
        let mut points = 0u64;
        let mut stack: Vec<_> = clip.children.iter().map(|child| (child, *matrix)).collect();
        while let Some((node, parent)) = stack.pop() {
            self.spend(1)?;
            let matrix = parent.concat(&node.transform);
            if let Some(path) = outline(node) {
                self.spend(4 * path.verb_count() as u64)?;
                Shape::of(&path, &matrix)?;
                points += curve_points(&path.transformed(&matrix), 0.1);
            } else {
                stack.extend(node.children.iter().map(|child| (child, matrix)));
            }
        }
        if points > 0 {
            // Every curve is split afresh for each of a pixel's 16 samples,
            // which takes longer than testing an edge.
            self.spend(points.saturating_mul(2 * 16 * self.area()))?;
        }
        Some(points > 0)
    }
}

/// `node`'s outline, if it is a shape.
fn outline(node: &SvgNode) -> Option<std::borrow::Cow<'_, Path>> {
    use std::borrow::Cow;
    match &node.kind {
        SvgNodeKind::Path(path) => Some(Cow::Borrowed(path)),
        SvgNodeKind::Rect(r) => {
            let rect = Rect::from_xywh(r.x, r.y, r.width, r.height);
            let mut path = PathBuilder::new();
            if r.rx > 0.0 || r.ry > 0.0 {
                path.add_round_rect(&rect, r.rx, r.ry);
            } else {
                path.add_rect(&rect);
            }
            Some(Cow::Owned(path.build()))
        }
        SvgNodeKind::Polyline(points) | SvgNodeKind::Polygon(points) => {
            let (first, rest) = points.split_first()?;
            let mut path = PathBuilder::new();
            path.move_to(first.x, first.y);
            for point in rest {
                path.line_to(point.x, point.y);
            }
            path.close();
            Some(Cow::Owned(path.build()))
        }
        _ => None,
    }
}

/// A path as the renderer fills it.
struct Shape {
    /// The straight edges it is cut into.
    edges: u64,
    contours: u64,
    /// The rows of the picture it spans.
    top: f32,
    bottom: f32,
}

impl Shape {
    /// `None` if a coordinate is out of range.
    fn of(path: &Path, matrix: &Matrix) -> Option<Shape> {
        let mut shape = Shape {
            edges: 0,
            contours: 0,
            top: f32::INFINITY,
            bottom: f32::NEG_INFINITY,
        };
        for element in path {
            shape.edges += match element {
                PathElement::Move(_) => {
                    shape.contours += 1;
                    1
                }
                PathElement::Line(_) | PathElement::Close => 1,
                PathElement::Quad(..) | PathElement::Conic(..) => 8,
                PathElement::Cubic(..) => 12,
            };
        }
        for point in path.points() {
            let on_screen = matrix.map_point(*point);
            if ![point.x, point.y, on_screen.x, on_screen.y]
                .into_iter()
                .all(in_range)
            {
                return None;
            }
            shape.top = shape.top.min(on_screen.y);
            shape.bottom = shape.bottom.max(on_screen.y);
        }
        if path.points().is_empty() {
            (shape.top, shape.bottom) = (0.0, 0.0);
        }
        Some(shape)
    }
}

/// Whether `value` is a number the renderer can calculate with.
fn in_range(value: f32) -> bool {
    value.abs() <= MAX_COORDINATE
}

/// The most points the renderer cuts `path` into, splitting each curve in
/// half until it is within `tolerance` of straight.
fn curve_points(path: &Path, tolerance: f32) -> u64 {
    let mut points = 0;
    let mut from = Point::zero();
    for element in path {
        let (end, bend) = match element {
            PathElement::Move(to) | PathElement::Line(to) => (to, None),
            PathElement::Quad(c, to) | PathElement::Conic(c, to, _) => {
                (to, Some((bend(from, c, to), extent(&[from, c, to]))))
            }
            PathElement::Cubic(c, d, to) => (
                to,
                Some((
                    bend(from, c, d).max(bend(c, d, to)),
                    extent(&[from, c, d, to]),
                )),
            ),
            PathElement::Close => (from, None),
        };
        points += bend.map_or(1, |(bend, extent)| {
            if extent > MAX_EXACT {
                return MAX_CURVE_POINTS;
            }
            // Each split leaves a quarter of the bend.
            let mut points = 2;
            let mut bend = bend;
            while bend > tolerance && points < MAX_CURVE_POINTS {
                bend /= 4.0;
                points *= 2;
            }
            points
        });
        from = end;
    }
    points
}

/// How far from evenly spaced along a line three control points are.
fn bend(a: Point, b: Point, c: Point) -> f32 {
    (a.x - 2.0 * b.x + c.x).abs() + (a.y - 2.0 * b.y + c.y).abs()
}

fn extent(points: &[Point]) -> f32 {
    points
        .iter()
        .fold(0.0, |most, p| p.x.abs().max(p.y.abs()).max(most))
}

/// The id in a `clip-path`, read as the renderer reads it.
fn url_id(reference: &str) -> Option<&str> {
    let reference = reference.trim();
    if let Some(url) = reference.strip_prefix("url(") {
        let url = url.trim_end_matches(')').trim_matches(['"', '\'']);
        Some(url.trim_start_matches('#'))
    } else {
        reference.strip_prefix('#')
    }
}

/// The renderer's own mapping of the document onto a `side` x `side` picture.
/// `None` when it draws nothing.
fn viewbox_matrix(dom: &SvgDom, side: f32) -> Option<Matrix> {
    let view = dom
        .view_box
        .unwrap_or_else(|| Rect::from_xywh(0.0, 0.0, side, side));
    let (width, height) = (view.width(), view.height());
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let (sx, sy) = (side / width, side / height);
    let ratio = dom.preserve_aspect_ratio;
    let (sx, sy) = match (ratio.align, ratio.meet_or_slice) {
        (None, _) => (sx, sy),
        (Some(_), MeetOrSlice::Meet) => (sx.min(sy), sx.min(sy)),
        (Some(_), MeetOrSlice::Slice) => (sx.max(sy), sx.max(sy)),
    };
    let (ax, ay) = ratio.align.map_or((0.0, 0.0), |(x, y)| {
        let x = match x {
            AlignX::Min => 0.0,
            AlignX::Mid => 0.5,
            AlignX::Max => 1.0,
        };
        let y = match y {
            AlignY::Min => 0.0,
            AlignY::Mid => 0.5,
            AlignY::Max => 1.0,
        };
        (x, y)
    });
    let tx = (side - width * sx) * ax - view.left * sx;
    let ty = (side - height * sy) * ay - view.top * sy;
    Some(Matrix::translate(tx, ty).concat(&Matrix::scale(sx, sy)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PX: i32 = 40;

    fn document(body: &str) -> String {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 16 16">{body}</svg>"#
        )
    }

    fn parsed(body: &str) -> SvgDom {
        skia_rs_safe::svg::parse_svg(&document(body)).expect("parses")
    }

    fn tamed(body: &str) -> Option<SvgDom> {
        tame(parsed(body), PX, None).map(|tamed| tamed.dom)
    }

    /// What drawing `body` costs once tamed.
    fn cost(body: &str) -> u64 {
        work(&tamed(body).expect(body), PX).expect(body)
    }

    /// The alpha of each pixel of `dom`, drawn.
    fn alphas(dom: &SvgDom) -> Vec<u8> {
        let image = rasterise(dom, PX).expect("drawn");
        (0..PX)
            .flat_map(|y| (0..PX).map(move |x| (x, y)))
            .map(|(x, y)| (image.read_pixel(x, y).expect("in the picture").a * 255.0).round() as u8)
            .collect()
    }

    fn at(alphas: &[u8], x: usize, y: usize) -> u8 {
        alphas[y * PX as usize + x]
    }

    /// Mutation check: let `Image` through, and the document with the
    /// embedded 8 PB PNG aborts whoever renders it.
    #[test]
    fn an_svg_with_an_image_or_an_outside_reference_is_refused() {
        assert!(tamed(r#"<rect width="16" height="16"/>"#).is_some());
        for body in [
            r#"<image href="data:image/png;base64,iVBORw0KGgo="/>"#,
            r##"<defs><g id="a"><image xlink:href="data:image/png;base64,AAAA"/></g></defs><use href="#a"/>"##,
            r#"<image href="file:///etc/passwd"/>"#,
            r#"<use href="other.svg#a"/>"#,
        ] {
            assert!(tamed(body).is_none(), "{body}");
        }
    }

    #[test]
    fn an_svg_whose_uses_multiply_or_never_end_is_refused() {
        let shape = r#"<g id="a0"><rect width="1" height="1"/></g>"#;
        let level = |n: usize| {
            let uses = format!("<use href=\"#a{}\"/>", n - 1).repeat(10);
            format!("<g id=\"a{n}\">{uses}</g>")
        };
        let nested = |levels: usize| {
            let groups: String = (1..=levels).map(level).collect();
            format!("<defs>{shape}{groups}</defs><use href=\"#a{levels}\"/>")
        };
        assert!(tamed(&nested(2)).is_some(), "a hundred shapes");
        assert!(tamed(&nested(9)).is_none(), "a thousand million");
        assert!(tamed(r##"<g id="a"><use href="#a"/></g>"##).is_none());
        // One at each level is little work, but takes the renderer deep.
        let chain = |levels: usize| {
            let groups: String = (1..=levels)
                .map(|n| format!("<g id=\"a{n}\"><use href=\"#a{}\"/></g>", n - 1))
                .collect();
            format!("<defs>{shape}{groups}</defs><use href=\"#a{levels}\"/>")
        };
        assert!(tamed(&chain(MAX_SVG_DEPTH / 4)).is_some());
        assert!(tamed(&chain(MAX_SVG_DEPTH)).is_none());
        // A clip path is walked again for every element it clips.
        let clip = format!(
            r#"<clipPath id="c">{}</clipPath>"#,
            r#"<rect width="1" height="1"/>"#.repeat(100)
        );
        let clipped = r#"<rect clip-path="url(#c)" width="1" height="1"/>"#;
        assert!(tamed(&format!("{clip}{}", clipped.repeat(2))).is_some());
        assert!(tamed(&format!("{clip}{}", clipped.repeat(1000))).is_none());
    }

    /// A symbolic icon is filled whatever its shapes say, and so is counted.
    ///
    /// Mutation check: recolour after `work` in `tame`.
    #[test]
    fn what_recolouring_fills_is_counted() {
        let palette = Palette::for_color(crate::css::value::Rgba::TRANSPARENT);
        let zigzag: String = (0..2000)
            .map(|n| format!("L{} {}", n % 2 * 16, 16 - n % 2 * 16))
            .collect();
        let body = format!(
            r##"<defs><path id="p" fill="none" d="M0 0{zigzag}"/></defs>{}"##,
            r##"<use href="#p"/>"##.repeat(400)
        );
        assert!(tame(parsed(&body), PX, None).is_some(), "nothing is filled");
        assert!(tame(parsed(&body), PX, Some(&palette)).is_none());
        let one = r#"<path fill="none" d="M0 0H16V16H0z"/>"#;
        let drawn = tame(parsed(one), PX, Some(&palette)).expect("little work");
        assert!(work(&drawn.dom, PX) > work(&tamed(one).expect("less still"), PX));
    }

    /// Every shape the renderer would walk to its far end, whatever the
    /// picture's size, is gone from a tamed document.
    ///
    /// Mutation check: drop any arm of `normalise`, or test the width with
    /// `<= 0.0`.
    #[test]
    fn nothing_is_left_that_the_renderer_draws_unclipped() {
        let shapes = r#"<circle r="9"/><ellipse rx="9" ry="9"/><line x2="9"/>"#;
        let widths = ["0", "-1", "NaN", "0px", "wide"];
        let mut body = format!("<defs>{shapes}</defs>{shapes}");
        for width in widths {
            body += &format!(r##"<path stroke="#000" stroke-width="{width}" d="M0 0H9"/>"##);
            body += &format!(
                r##"<g style="stroke-width:{width}"><path stroke="#000" d="M0 0H9"/></g>"##
            );
        }
        body += r#"<style>path { stroke-dasharray: 0.0001 }</style>"#;
        body += r#"<path stroke-dasharray="1" d="M0 0H9"/><path style="stroke-dasharray:1" d="M0 0H9"/>"#;
        let dom = tamed(&body).expect("kept");
        let mut seen = 0;
        let mut stack = vec![&dom.root];
        while let Some(node) = stack.pop() {
            seen += 1;
            assert!(
                !matches!(
                    node.kind,
                    SvgNodeKind::Circle(_) | SvgNodeKind::Ellipse(_) | SvgNodeKind::Line(_)
                ),
                "{:?}",
                node.kind
            );
            assert!(node.stroke_width.is_none_or(|width| width > 0.0));
            assert!(!node.attributes.contains_key("stroke-dasharray"));
            assert!(!node.attributes.contains_key("style"));
            stack.extend(&node.children);
        }
        assert!(seen > 20, "the whole document was looked at");
    }

    /// The size of a shape does not enter into its cost: what is off the
    /// picture is not drawn. (Before, the circle took 2.5e13 pixels.)
    #[test]
    fn a_shape_far_larger_than_the_picture_costs_no_more_than_one_that_fills_it() {
        for (small, huge) in [
            (r#"<circle r="20"/>"#, r#"<circle r="1000000"/>"#),
            (
                r#"<ellipse rx="20" ry="21"/>"#,
                r#"<ellipse rx="1e6" ry="1e7"/>"#,
            ),
            (
                r#"<rect width="16" height="16"/>"#,
                r#"<rect width="1e9" height="1e9"/>"#,
            ),
            (
                r##"<line stroke="#000" y2="16"/>"##,
                r##"<line stroke="#000" y2="1e9"/>"##,
            ),
            (
                r##"<path stroke="#000" stroke-width="0" d="M0 0V16"/>"##,
                r##"<path stroke="#000" stroke-width="0" d="M0 0V1e9"/>"##,
            ),
            (
                r#"<g transform="scale(2)"><circle r="20"/></g>"#,
                r#"<g transform="scale(1e6)"><circle r="20"/></g>"#,
            ),
        ] {
            assert!(cost(huge) <= 2 * cost(small), "{huge}: {}", cost(huge));
            // And it can in fact be drawn.
            alphas(&tamed(huge).expect("kept"));
        }
    }

    /// Mutation check: leave out any one of the charges in `Meter`.
    #[test]
    fn work_that_grows_with_the_document_is_counted_and_refused() {
        let pixels = (PX * PX) as u64;
        // Many edges, in rows of the picture: 4 tests a row each.
        let zigzag = |n: usize| format!(r#"<path d="M0 0{}"/>"#, "L16 16L0 0".repeat(n));
        assert!(cost(&zigzag(100)) >= 200 * 4 * PX as u64);
        assert!(tamed(&zigzag(700_000)).is_none());
        // Curves that a stroke cuts into thousands of points each.
        let curve = r##"<path fill="none" stroke="#000" d="M0 0Q1e6 1e6 0 16"/>"##;
        assert!(cost(curve) >= MAX_CURVE_POINTS * 10 * 4 * PX as u64);
        assert!(tamed(&curve.repeat(100)).is_none());
        // However slight the bend, where `f32` is too coarse to see it.
        let far = r##"<path fill="none" stroke="#000" d="M1e7 0Q1e7 0 1e7 16"/>"##;
        assert!(cost(far) >= MAX_CURVE_POINTS * 10 * 4 * PX as u64);
        // A line has no inside to fill.
        assert!(cost(r#"<line y2="16"/>"#) < cost(r#"<path d="M0 0V16"/>"#) / 2);
        // A layer the size of the picture for each group.
        let layer = r#"<g opacity="0.5"/>"#;
        assert!(cost(&layer.repeat(100)) >= 100 * pixels);
        assert!(tamed(&layer.repeat(90_000)).is_none());
        // Stops, searched for every pixel.
        let gradient = |stops: usize| {
            format!(
                r##"<linearGradient id="g">{}</linearGradient><rect fill="url(#g)" width="16" height="16"/>"##,
                r##"<stop offset="0.5"/>"##.repeat(stops)
            )
        };
        assert!(cost(&gradient(1000)) >= 1000 * pixels);
        let rect = r##"<rect fill="url(#g)" width="16" height="16"/>"##;
        assert!(tamed(&(gradient(40_000) + &rect.repeat(3))).is_none());
        // A clip: 16 samples of every pixel against every edge.
        let clip =
            r##"<clipPath id="c"><rect width="9" height="9"/></clipPath><g clip-path="url(#c)"/>"##;
        assert!(cost(clip) >= 16 * pixels * 4);
        // The mask, copied at each level under it.
        let under = |n: usize| {
            format!(
                r##"<clipPath id="c"><rect width="9" height="9"/></clipPath><g clip-path="url(#c)">{}{}</g>"##,
                "<g>".repeat(n),
                "</g>".repeat(n)
            )
        };
        assert!(cost(&under(100)) - cost(&under(50)) >= 50 * 75 * pixels / 16);
        // Text, and the bounds of every group at every level.
        assert!(cost(&format!("<text>{}</text>", "x".repeat(1000))) >= 1000);
        let deep = format!(
            "{}{}{}",
            "<g>".repeat(100),
            "<g/>".repeat(1000),
            "</g>".repeat(100)
        );
        assert!(cost(&deep) >= 100 * 1000);
        // What is not drawn is not counted.
        assert!(cost(&format!(r#"<g display="none">{}</g>"#, zigzag(100_000))) < 1000);
    }

    #[test]
    fn coordinates_past_what_can_be_calculated_with_are_refused() {
        for body in [
            r#"<path d="M0 0L1e30 1"/>"#,
            r#"<rect width="1e38" height="1e38"/>"#,
            r#"<g transform="scale(1e20)"><rect width="1" height="1"/></g>"#,
            r#"<g transform="scale(1e38)"><g transform="scale(1e38)"><rect width="1" height="1"/></g></g>"#,
            r##"<path stroke="#000" stroke-width="1e30" d="M0 0L1 1"/>"##,
        ] {
            assert!(tamed(body).is_none(), "{body}");
        }
    }

    /// Redrawn as paths, the shapes still look like themselves.
    #[test]
    fn a_redrawn_circle_and_line_look_like_one() {
        // Radius 6 around the middle: 15 pixels of the picture.
        for body in [
            r#"<circle cx="8" cy="8" r="6"/>"#,
            r#"<ellipse cx="8" cy="8" rx="6" ry="6"/>"#,
            r##"<style>circle { fill: #000 }</style><circle cx="8" cy="8" r="6"/>"##,
        ] {
            let drawn = alphas(&tamed(body).expect("kept"));
            let (mut inside, mut outside) = (0, 0);
            for y in 0..PX as usize {
                for x in 0..PX as usize {
                    let from_middle = (x as f32 - 19.5).hypot(y as f32 - 19.5);
                    if from_middle < 14.0 {
                        assert_eq!(at(&drawn, x, y), 255, "{body} {x},{y}");
                        inside += 1;
                    } else if from_middle > 16.0 {
                        assert_eq!(at(&drawn, x, y), 0, "{body} {x},{y}");
                        outside += 1;
                    }
                }
            }
            assert!(inside > 500 && outside > 500);
        }
        // Two units wide: rows 18 to 22 of the picture.
        let line = r##"<line y1="8" x2="16" y2="8" stroke="#000" stroke-width="2"/>"##;
        let drawn = alphas(&tamed(line).expect("kept"));
        assert_eq!(
            [10, 18, 21, 30].map(|y| at(&drawn, 20, y)),
            [0, 255, 255, 0]
        );
        // SVG has no stroke of no width, and no circle of no radius.
        for nothing in [
            r##"<path stroke="#000" stroke-width="0" fill="none" d="M0 8H16"/>"##,
            r##"<circle cx="8" cy="8" r="0" stroke="#000"/>"##,
            r##"<circle cx="8" cy="8" r="-6"/>"##,
        ] {
            let drawn = alphas(&tamed(nothing).expect("kept"));
            assert!(drawn.iter().all(|alpha| *alpha == 0), "{nothing}");
        }
    }

    /// Mutation check: keep `stroke-dasharray` and the render never ends.
    #[test]
    fn dashes_too_short_to_advance_are_drawn_solid() {
        let line = "x2=\"1000000\" stroke=\"#000\"";
        for body in [
            format!(r#"<line {line} stroke-dasharray="0.0001"/>"#),
            format!(r#"<line {line} style="stroke-dasharray:0.0001"/>"#),
            format!(r#"<style>line {{ stroke-dasharray: 0.0001 }}</style><line {line}/>"#),
        ] {
            alphas(&tamed(&body).expect("kept"));
        }
    }

    /// Mutation check: drop any one condition of `text_fits`.
    #[test]
    fn a_text_its_parser_would_choke_on_is_refused() {
        let fits = |body: &str| text_fits(&document(body));
        let style = |css: &str| format!("<style>{css}</style>");
        assert!(fits(&style(".a, .b > path { fill: #000; stroke: none }")));
        assert!(fits(&"<g/>".repeat(1000)));
        assert!(fits(&format!(r#"<path d="M{}"/>"#, "0 0 ".repeat(10_000))));
        let many = "a:b;".repeat(MAX_DECLARATIONS + 1);
        for body in [
            " ".repeat(MAX_TEXT),
            format!(r#"<g style="{many}"/>"#),
            format!("<g {}/>", "a='' ".repeat(MAX_DECLARATIONS + 1)),
            style(&format!("a {{{many}}}")),
            // The same, in pieces.
            style(&format!(
                "a {{{}}}",
                format!("{}<!-- -->", &many[..2000]).repeat(3)
            )),
            style(&format!(
                "<![CDATA[</style>]]>a {{{}<![CDATA[{}]]>}}",
                &many[..2400],
                &many[..2400]
            )),
            format!(
                "<s:style>{}</s:style>",
                "a ".repeat(MAX_SELECTOR_SPACES + 2)
            ),
            style(&format!("{}{{}}", "a ".repeat(MAX_SELECTOR_SPACES + 2))),
            style(&format!("{}{{}}", "a,".repeat(MAX_TEXT / 4))),
            style("a&#32;b { }"),
        ] {
            assert!(!fits(&body), "{}", &body[..body.len().min(60)]);
        }
    }

    /// Mutation check: have `styles_fit` return `true`.
    #[test]
    fn a_stylesheet_too_long_for_its_elements_is_refused() {
        let css = format!("<style>* {{ x: {} }}</style>", "y".repeat(20_000));
        assert!(tamed(&format!("{css}{}", "<g/>".repeat(100))).is_some());
        assert!(tamed(&format!("{css}{}", "<g/>".repeat(10_000))).is_none());
    }
}
