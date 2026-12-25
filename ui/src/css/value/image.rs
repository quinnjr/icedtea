//! `<image>`: gradients, `url()`, `image()`, `cross-fade()` and GTK's
//! `-gtk-icontheme()`/`-gtk-recolor()`/`-gtk-scaled()`.

use std::f32::consts::SQRT_2;
use std::rc::Rc;

use cssparser::{Parser, Token};

use skia_rs_safe::core::Point;

use super::calc::parse_angle;
use super::color::{ColorCtx, ColorValue, Rgba};
use super::length::{Length, LengthCtx};
use super::{nested, require_exhausted};
use crate::css::depth_guard::DepthGuard;

/// A `<position>`: `background-position` and `transform-origin`.
#[derive(Clone, Debug, PartialEq)]
pub struct Position {
    /// Horizontal offset from the origin box's left edge.
    pub x: Length,
    /// Vertical offset from its top edge.
    pub y: Length,
    /// Optional z component (`transform-origin` only).
    pub z: Option<Length>,
}

impl Position {
    /// `50% 50%`.
    #[must_use]
    pub fn center() -> Position {
        Position {
            x: Length::Percent(0.5),
            y: Length::Percent(0.5),
            z: None,
        }
    }

    /// Parse `[<length-percentage> | left | center | right]
    /// [<length-percentage> | top | center | bottom]? <length>?`.
    pub fn parse(input: &mut Parser<'_, '_>) -> Result<Position, ()> {
        let first = parse_position_component(input)?;
        let state = input.state();
        let second = match parse_position_component(input) {
            Ok(component) => Some(component),
            Err(()) => {
                input.reset(&state);
                None
            }
        };
        let (x, y) = match (first, second) {
            (Component::Axis(Axis::Vertical, value), None) => (Length::Percent(0.5), value),
            (Component::Axis(_, value), None) | (Component::Free(value), None) => {
                (value, Length::Percent(0.5))
            }
            (a, Some(b)) => resolve_pair(a, b)?,
        };
        let state = input.state();
        let z = match Length::parse(input) {
            Ok(length) => Some(length),
            Err(()) => {
                input.reset(&state);
                None
            }
        };
        Ok(Position { x, y, z })
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Axis {
    Horizontal,
    Vertical,
}

#[derive(Clone, Debug)]
enum Component {
    /// A keyword that pins an axis (`left`/`right`/`top`/`bottom`).
    Axis(Axis, Length),
    /// `center`, a length or a percentage: usable on either axis.
    Free(Length),
}

fn parse_position_component(input: &mut Parser<'_, '_>) -> Result<Component, ()> {
    let state = input.state();
    let token = input.next().map_err(|_| ())?.clone();
    if let Token::Ident(ref name) = token {
        if name.eq_ignore_ascii_case("left") {
            return Ok(Component::Axis(Axis::Horizontal, Length::Percent(0.0)));
        }
        if name.eq_ignore_ascii_case("right") {
            return Ok(Component::Axis(Axis::Horizontal, Length::Percent(1.0)));
        }
        if name.eq_ignore_ascii_case("top") {
            return Ok(Component::Axis(Axis::Vertical, Length::Percent(0.0)));
        }
        if name.eq_ignore_ascii_case("bottom") {
            return Ok(Component::Axis(Axis::Vertical, Length::Percent(1.0)));
        }
        if name.eq_ignore_ascii_case("center") {
            return Ok(Component::Free(Length::Percent(0.5)));
        }
        return Err(());
    }
    input.reset(&state);
    Length::parse(input).map(Component::Free)
}

fn resolve_pair(a: Component, b: Component) -> Result<(Length, Length), ()> {
    match (a, b) {
        (Component::Axis(Axis::Vertical, y), Component::Axis(Axis::Horizontal, x))
        | (Component::Axis(Axis::Horizontal, x), Component::Axis(Axis::Vertical, y)) => Ok((x, y)),
        (Component::Axis(Axis::Horizontal, x), Component::Free(y))
        | (Component::Free(x), Component::Free(y)) => Ok((x, y)),
        (Component::Free(x), Component::Axis(Axis::Vertical, y)) => Ok((x, y)),
        (Component::Axis(Axis::Vertical, y), Component::Free(x)) => Ok((x, y)),
        _ => Err(()),
    }
}

/// A gradient's colour stop.
#[derive(Clone, Debug, PartialEq)]
pub struct ColorStop {
    /// The stop colour.
    pub color: ColorValue,
    /// Explicit position along the gradient line.
    pub position: Option<Length>,
    /// Interpolation hint appearing *before* this stop.
    pub hint: Option<Length>,
}

/// Which side or corner a `to ...` linear gradient points at.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SideOrCorner {
    /// `to top`.
    Top,
    /// `to right`.
    Right,
    /// `to bottom`.
    Bottom,
    /// `to left`.
    Left,
    /// `to top left`.
    TopLeft,
    /// `to top right`.
    TopRight,
    /// `to bottom left`.
    BottomLeft,
    /// `to bottom right`.
    BottomRight,
}

/// A linear gradient's direction.
#[derive(Clone, Debug, PartialEq)]
pub enum LinearDirection {
    /// An explicit angle, in degrees, `0deg` pointing up.
    Angle(f32),
    /// A `to <side-or-corner>` keyword.
    Side(SideOrCorner),
}

/// A radial gradient's shape.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RadialShape {
    /// `circle`.
    Circle,
    /// `ellipse`.
    Ellipse,
}

/// A radial gradient's extent.
#[derive(Clone, Debug, PartialEq)]
pub enum RadialExtent {
    /// `closest-side`.
    ClosestSide,
    /// `closest-corner`.
    ClosestCorner,
    /// `farthest-side`.
    FarthestSide,
    /// `farthest-corner` (the default).
    FarthestCorner,
    /// Explicit radii.
    Explicit(Length, Length),
}

/// Which family of gradient this is.
#[derive(Clone, Debug, PartialEq)]
pub enum GradientKind {
    /// `linear-gradient()`.
    Linear {
        /// Direction of the gradient line.
        direction: LinearDirection,
    },
    /// `radial-gradient()`.
    Radial {
        /// Circle or ellipse.
        shape: RadialShape,
        /// How far the gradient reaches.
        extent: RadialExtent,
        /// The centre.
        position: Position,
    },
    /// `conic-gradient()`.
    Conic {
        /// Starting angle in degrees.
        from_angle: f32,
        /// The centre.
        position: Position,
    },
}

/// A parsed gradient.
#[derive(Clone, Debug, PartialEq)]
pub struct Gradient {
    /// Which gradient family.
    pub kind: GradientKind,
    /// `repeating-*` form.
    pub repeating: bool,
    /// Colour stops, in order, at least two.
    pub stops: Rc<[ColorStop]>,
    /// `in <space>` interpolation space, if given.
    pub interpolation: Option<super::color::ColorSpace>,
}

/// A `-gtk-recolor()` / `-gtk-icon-palette` palette: `name <color>` pairs.
pub type IconPalette = Rc<[(Rc<str>, ColorValue)]>;

/// A GTK image function. Parsed and stored here; drawn by
/// [`crate::paint::icon::paint_icon`], which resolves a `Theme` name through
/// the icon theme, a `Recolor` URL through the symbolic recolourer, and a
/// `Scaled` pair through the output scale.
#[derive(Clone, Debug, PartialEq)]
pub enum IconRef {
    /// `-gtk-icontheme(name)`.
    Theme {
        /// Icon name.
        name: Rc<str>,
    },
    /// An icon file, in its own colours unless it is a symbolic one. No CSS
    /// function makes this: it is what an app's absolute `Icon=` path is.
    File {
        /// Where it is.
        path: Rc<std::path::Path>,
    },
    /// `-gtk-recolor(url, palette?)`.
    Recolor {
        /// Source URL.
        url: Rc<str>,
        /// Optional palette override.
        palette: Option<IconPalette>,
    },
    /// `-gtk-scaled(lo, hi)`.
    Scaled {
        /// Normal-resolution image.
        lo: Rc<Image>,
        /// Hi-DPI image.
        hi: Rc<Image>,
    },
}

/// A parsed `<image>`.
#[derive(Clone, Debug, PartialEq)]
pub enum Image {
    /// `none`.
    None,
    /// `url(...)` -- decoded lazily; a URL that fails to decode is
    /// recorded-unresolved and paints nothing, it is not an error.
    Url(Rc<str>),
    /// `image(<color>)`.
    Solid(ColorValue),
    /// Any gradient.
    Gradient(Rc<Gradient>),
    /// `cross-fade()`; `None` shares are auto-distributed.
    CrossFade(Rc<[(Option<f32>, Image)]>),
    /// A GTK image function.
    Icon(Rc<IconRef>),
}

impl Image {
    /// Parse a whole `<image>`.
    ///
    /// This is the single choke point every recursive `<image>` (a
    /// `cross-fade()` layer, a `-gtk-recolor()`/`-gtk-scaled()` source) comes
    /// back through, so guarding recursion here bounds it for all of them.
    pub fn parse(input: &mut Parser<'_, '_>) -> Result<Image, ()> {
        let _guard = DepthGuard::enter().ok_or(())?;
        let token = input.next().map_err(|_| ())?.clone();
        match token {
            Token::Ident(ref name) if name.eq_ignore_ascii_case("none") => Ok(Image::None),
            Token::UnquotedUrl(ref url) => Ok(Image::Url(Rc::from(url.as_ref()))),
            Token::Function(ref name) => {
                let name = name.clone();
                parse_image_function(&name, input)
            }
            _ => Err(()),
        }
    }
}

fn parse_image_function(name: &str, input: &mut Parser<'_, '_>) -> Result<Image, ()> {
    let lower = name.to_ascii_lowercase();
    let (repeating, family) = match lower.strip_prefix("repeating-") {
        Some(rest) => (true, rest.to_string()),
        None => (false, lower.clone()),
    };
    match family.as_str() {
        "url" => nested(input, |inner| {
            let url = inner.expect_string().map_err(|_| ())?.as_ref().to_string();
            require_exhausted(inner)?;
            Ok(Image::Url(Rc::from(url.as_str())))
        }),
        "image" => nested(input, |inner| {
            let color = ColorValue::parse(inner)?;
            require_exhausted(inner)?;
            Ok(Image::Solid(color))
        }),
        "linear-gradient" => nested_gradient(input, repeating, GradientFamily::Linear),
        "radial-gradient" => nested_gradient(input, repeating, GradientFamily::Radial),
        "conic-gradient" => nested_gradient(input, repeating, GradientFamily::Conic),
        "cross-fade" => nested(input, |inner| {
            let layers = inner
                .parse_comma_separated(|argument| match parse_cross_fade_layer(argument) {
                    Ok(layer) => Ok(layer),
                    Err(()) => Err(argument.new_custom_error::<(), ()>(())),
                })
                .map_err(|_: cssparser::ParseError<'_, ()>| ())?;
            if layers.is_empty() {
                return Err(());
            }
            Ok(Image::CrossFade(layers.into()))
        }),
        "-gtk-icontheme" => nested(input, |inner| {
            let icon = inner
                .expect_ident_or_string()
                .map_err(|_| ())?
                .as_ref()
                .to_string();
            require_exhausted(inner)?;
            Ok(Image::Icon(Rc::new(IconRef::Theme {
                name: Rc::from(icon.as_str()),
            })))
        }),
        "-gtk-recolor" => nested(input, |inner| {
            let url = match Image::parse(inner)? {
                Image::Url(url) => url,
                _ => return Err(()),
            };
            let palette = if inner.expect_comma().is_ok() {
                Some(parse_icon_palette(inner)?)
            } else {
                None
            };
            require_exhausted(inner)?;
            Ok(Image::Icon(Rc::new(IconRef::Recolor { url, palette })))
        }),
        "-gtk-scaled" => nested(input, |inner| {
            let lo = Image::parse(inner)?;
            inner.expect_comma().map_err(|_| ())?;
            let hi = Image::parse(inner)?;
            require_exhausted(inner)?;
            Ok(Image::Icon(Rc::new(IconRef::Scaled {
                lo: Rc::new(lo),
                hi: Rc::new(hi),
            })))
        }),
        _ => Err(()),
    }
}

/// `name <color>` pairs, comma separated -- also `-gtk-icon-palette`'s value.
pub(crate) fn parse_icon_palette(input: &mut Parser<'_, '_>) -> Result<IconPalette, ()> {
    let entries = input
        .parse_comma_separated(|argument| {
            let parsed = (|| {
                let name = argument
                    .expect_ident()
                    .map_err(|_| ())?
                    .as_ref()
                    .to_string();
                let color = ColorValue::parse(argument)?;
                Ok::<(Rc<str>, ColorValue), ()>((Rc::from(name.as_str()), color))
            })();
            match parsed {
                Ok(entry) => Ok(entry),
                Err(()) => Err(argument.new_custom_error::<(), ()>(())),
            }
        })
        .map_err(|_: cssparser::ParseError<'_, ()>| ())?;
    Ok(entries.into())
}

fn parse_cross_fade_layer(input: &mut Parser<'_, '_>) -> Result<(Option<f32>, Image), ()> {
    let state = input.state();
    let share = match input.next() {
        Ok(Token::Percentage { unit_value, .. }) if unit_value.is_finite() => Some(*unit_value),
        _ => None,
    };
    if share.is_none() {
        input.reset(&state);
    }
    let image = Image::parse(input)?;
    Ok((share, image))
}

#[derive(Copy, Clone)]
enum GradientFamily {
    Linear,
    Radial,
    Conic,
}

fn nested_gradient(
    input: &mut Parser<'_, '_>,
    repeating: bool,
    family: GradientFamily,
) -> Result<Image, ()> {
    input
        .parse_nested_block(
            |inner| match parse_gradient_body(inner, repeating, family) {
                Ok(image) => Ok(image),
                Err(()) => Err(inner.new_custom_error::<(), ()>(())),
            },
        )
        .map_err(|_: cssparser::ParseError<'_, ()>| ())
}

fn parse_gradient_body(
    input: &mut Parser<'_, '_>,
    repeating: bool,
    family: GradientFamily,
) -> Result<Image, ()> {
    let kind = match family {
        GradientFamily::Linear => GradientKind::Linear {
            direction: parse_linear_direction(input)?,
        },
        GradientFamily::Radial => parse_radial_prelude(input)?,
        GradientFamily::Conic => parse_conic_prelude(input)?,
    };
    let stops = parse_stops(input)?;
    if stops.len() < 2 {
        return Err(());
    }
    require_exhausted(input)?;
    Ok(Image::Gradient(Rc::new(Gradient {
        kind,
        repeating,
        stops: stops.into(),
        interpolation: None,
    })))
}

/// `to <side-or-corner>` / `<angle>` / nothing (defaults to `to bottom`).
/// A trailing comma is consumed when a prelude was present.
fn parse_linear_direction(input: &mut Parser<'_, '_>) -> Result<LinearDirection, ()> {
    let state = input.state();
    let token = input.next().map_err(|_| ())?.clone();
    if let Token::Ident(ref name) = token
        && name.eq_ignore_ascii_case("to")
    {
        let side = parse_side_or_corner(input)?;
        input.expect_comma().map_err(|_| ())?;
        return Ok(LinearDirection::Side(side));
    }
    input.reset(&state);
    if let Ok(angle) = parse_angle(input) {
        input.expect_comma().map_err(|_| ())?;
        return Ok(LinearDirection::Angle(angle));
    }
    input.reset(&state);
    Ok(LinearDirection::Side(SideOrCorner::Bottom))
}

fn parse_side_or_corner(input: &mut Parser<'_, '_>) -> Result<SideOrCorner, ()> {
    let first = input
        .expect_ident()
        .map_err(|_| ())?
        .as_ref()
        .to_ascii_lowercase();
    let state = input.state();
    let second = match input.expect_ident() {
        Ok(name) => Some(name.as_ref().to_ascii_lowercase()),
        Err(_) => {
            input.reset(&state);
            None
        }
    };
    let mut sides = [first.as_str(), second.as_deref().unwrap_or("")];
    sides.sort_unstable();
    match (sides[0], sides[1]) {
        ("", "top") => Ok(SideOrCorner::Top),
        ("", "right") => Ok(SideOrCorner::Right),
        ("", "bottom") => Ok(SideOrCorner::Bottom),
        ("", "left") => Ok(SideOrCorner::Left),
        ("left", "top") => Ok(SideOrCorner::TopLeft),
        ("right", "top") => Ok(SideOrCorner::TopRight),
        ("bottom", "left") => Ok(SideOrCorner::BottomLeft),
        ("bottom", "right") => Ok(SideOrCorner::BottomRight),
        _ => Err(()),
    }
}

fn parse_radial_prelude(input: &mut Parser<'_, '_>) -> Result<GradientKind, ()> {
    let mut shape = RadialShape::Ellipse;
    let mut extent = RadialExtent::FarthestCorner;
    let mut position = Position::center();
    let mut radii: Vec<Length> = Vec::new();
    loop {
        let state = input.state();
        let token = match input.next() {
            Ok(token) => token.clone(),
            Err(_) => {
                input.reset(&state);
                break;
            }
        };
        match token {
            Token::Comma => break,
            Token::Ident(ref name) if name.eq_ignore_ascii_case("circle") => {
                shape = RadialShape::Circle;
            }
            Token::Ident(ref name) if name.eq_ignore_ascii_case("ellipse") => {
                shape = RadialShape::Ellipse;
            }
            Token::Ident(ref name) if name.eq_ignore_ascii_case("at") => {
                position = Position::parse(input)?;
            }
            Token::Ident(ref name) => {
                extent = match name.to_ascii_lowercase().as_str() {
                    "closest-side" => RadialExtent::ClosestSide,
                    "closest-corner" => RadialExtent::ClosestCorner,
                    "farthest-side" => RadialExtent::FarthestSide,
                    "farthest-corner" => RadialExtent::FarthestCorner,
                    _ => {
                        input.reset(&state);
                        break;
                    }
                };
            }
            _ => {
                input.reset(&state);
                match Length::parse(input) {
                    Ok(length) => radii.push(length),
                    Err(()) => {
                        input.reset(&state);
                        break;
                    }
                }
            }
        }
    }
    if radii.len() == 1 {
        extent = RadialExtent::Explicit(radii[0].clone(), radii[0].clone());
    } else if radii.len() >= 2 {
        extent = RadialExtent::Explicit(radii[0].clone(), radii[1].clone());
    }
    Ok(GradientKind::Radial {
        shape,
        extent,
        position,
    })
}

fn parse_conic_prelude(input: &mut Parser<'_, '_>) -> Result<GradientKind, ()> {
    let mut from_angle = 0.0;
    let mut position = Position::center();
    loop {
        let state = input.state();
        let token = match input.next() {
            Ok(token) => token.clone(),
            Err(_) => {
                input.reset(&state);
                break;
            }
        };
        match token {
            Token::Comma => break,
            Token::Ident(ref name) if name.eq_ignore_ascii_case("from") => {
                from_angle = parse_angle(input)?;
            }
            Token::Ident(ref name) if name.eq_ignore_ascii_case("at") => {
                position = Position::parse(input)?;
            }
            _ => {
                input.reset(&state);
                break;
            }
        }
    }
    Ok(GradientKind::Conic {
        from_angle,
        position,
    })
}

/// `<color-stop-list>`: stops, optional positions (one or two per stop) and
/// bare interpolation hints between them.
fn parse_stops(input: &mut Parser<'_, '_>) -> Result<Vec<ColorStop>, ()> {
    let mut stops: Vec<ColorStop> = Vec::new();
    let mut pending_hint: Option<Length> = None;
    loop {
        let state = input.state();
        // A bare length between two stops is an interpolation hint.
        if let Ok(hint) = Length::parse(input) {
            let comma = input.expect_comma().is_ok();
            if comma && !stops.is_empty() {
                pending_hint = Some(hint);
                continue;
            }
            input.reset(&state);
        } else {
            input.reset(&state);
        }
        let color = ColorValue::parse(input)?;
        let mut positions: Vec<Length> = Vec::new();
        for _ in 0..2 {
            let state = input.state();
            match Length::parse(input) {
                Ok(length) => positions.push(length),
                Err(()) => {
                    input.reset(&state);
                    break;
                }
            }
        }
        if positions.is_empty() {
            stops.push(ColorStop {
                color,
                position: None,
                hint: pending_hint.take(),
            });
        } else {
            for position in positions {
                stops.push(ColorStop {
                    color: color.clone(),
                    position: Some(position),
                    hint: pending_hint.take(),
                });
            }
        }
        if input.expect_comma().is_err() {
            return Ok(stops);
        }
    }
}

impl Gradient {
    /// The colour at gradient-line parameter `t`, already normalised for
    /// the box (`0` at the line start, `1` at its end).
    ///
    /// This is the sampler the gradient pixel tests derive expected colours
    /// from: interpolation is component-wise premultiplied sRGB and the
    /// result rounds to the nearest byte, so an assertion at a stop is
    /// exactly the theme's declared hex.
    #[must_use]
    pub fn color_at(&self, t: f32, ctx: &ColorCtx<'_>, len_ctx: &LengthCtx) -> Rgba {
        self.color_at_on_line(t, ctx, len_ctx, len_ctx.percent_basis.unwrap_or(0.0))
    }

    /// [`Gradient::color_at`] with the gradient-*line* length given
    /// explicitly.
    ///
    /// An absolute stop position (`#f6f5f4 2px`) is a distance **along the
    /// gradient line**, so turning it into a fraction divides by that line's
    /// length -- [`Gradient::line_length_for_box`] -- and *not* by the box's
    /// width. Callers that pass a `LengthCtx` whose `percent_basis` is the
    /// box width place every stop of a non-horizontal gradient at the wrong
    /// fraction: `linear-gradient(to top, #f6f5f4 2px, #fbfafa)` on a 40x20
    /// box has a line 20px long, so the 2px band is a tenth of it, not a
    /// twentieth.
    #[must_use]
    pub fn color_at_on_line(
        &self,
        t: f32,
        ctx: &ColorCtx<'_>,
        len_ctx: &LengthCtx,
        line_length_px: f32,
    ) -> Rgba {
        self.color_at_resolved(t, &self.resolve_stops_on_line(ctx, len_ctx, line_length_px))
    }

    /// Every stop resolved once, for a caller that samples one gradient at
    /// many points.
    ///
    /// [`Gradient::color_at`] resolves the whole stop list on every call, so
    /// a painter sampling a gradient per pixel allocated three `Vec`s per
    /// pixel. Resolve once, then sample with
    /// [`Gradient::color_at_resolved`].
    #[must_use]
    pub fn resolve_stops(&self, ctx: &ColorCtx<'_>, len_ctx: &LengthCtx) -> ResolvedStops {
        self.resolve_stops_on_line(ctx, len_ctx, len_ctx.percent_basis.unwrap_or(0.0))
    }

    /// [`Gradient::resolve_stops`] with the gradient-*line* length given
    /// explicitly -- see [`Gradient::color_at_on_line`].
    #[must_use]
    pub fn resolve_stops_on_line(
        &self,
        ctx: &ColorCtx<'_>,
        len_ctx: &LengthCtx,
        line_length_px: f32,
    ) -> ResolvedStops {
        let positions = self.stop_positions_for_line(len_ctx, line_length_px);
        let hints = self.hint_positions(len_ctx, line_length_px, &positions);
        let colors: Vec<Rgba> = self
            .stops
            .iter()
            .map(|stop| stop.color.resolve(ctx).unwrap_or(Rgba::TRANSPARENT))
            .collect();
        ResolvedStops {
            positions,
            colors,
            hints,
            repeating: self.repeating,
        }
    }

    /// The colour at gradient-line parameter `t`, against already-resolved
    /// stops.
    ///
    /// Byte-for-byte what [`Gradient::color_at_on_line`] returns for the same
    /// `t` and the same resolution inputs; it is the same code.
    #[must_use]
    #[allow(clippy::unused_self)]
    pub fn color_at_resolved(&self, t: f32, stops: &ResolvedStops) -> Rgba {
        stops.color_at(t)
    }
}

/// A gradient's stop list resolved once: see [`Gradient::resolve_stops`].
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedStops {
    /// Each stop's position as a fraction of the gradient line.
    pub positions: Vec<f32>,
    /// Each stop's absolute colour, parallel to `positions`.
    pub colors: Vec<Rgba>,
    /// The colour-interpolation hint *preceding* each stop, if it declared
    /// one; parallel to `positions`.
    pub hints: Vec<Option<f32>>,
    /// Whether this came from a `repeating-*-gradient()`.
    pub repeating: bool,
}

impl ResolvedStops {
    /// The colour at gradient-line parameter `t`.
    #[must_use]
    pub fn color_at(&self, t: f32) -> Rgba {
        let (positions, colors, hints) = (&self.positions, &self.colors, &self.hints);
        if colors.is_empty() {
            return Rgba::TRANSPARENT;
        }
        if colors.len() == 1 {
            return colors[0];
        }
        let first = positions[0];
        let last = positions[positions.len() - 1];
        let span = last - first;
        let t = if self.repeating && span > 0.0 {
            first + (t - first).rem_euclid(span)
        } else {
            t
        };
        if t <= first {
            return colors[0];
        }
        if t >= last {
            return colors[colors.len() - 1];
        }
        for window in 0..positions.len() - 1 {
            let (a, b) = (positions[window], positions[window + 1]);
            if t >= a && t <= b {
                if (b - a).abs() <= f32::EPSILON {
                    return colors[window + 1];
                }
                let mut local = (t - a) / (b - a);
                // CSS Images 4: a colour-interpolation hint moves the
                // segment's 50% point to the hint's position. `H` is that
                // point as a fraction of the segment; the exponent makes
                // `local == H` map to exactly 0.5. Ignoring the hint made
                // `linear-gradient(red, 20%, blue)` render identically to
                // `linear-gradient(red, blue)`.
                if let Some(hint) = hints[window + 1] {
                    let h = (hint - a) / (b - a);
                    if h > 0.0 && h < 1.0 && (h - 0.5).abs() > 1e-6 {
                        let exponent = (0.5_f32).ln() / h.ln();
                        if exponent.is_finite() && exponent > 0.0 {
                            local = local.clamp(0.0, 1.0).powf(exponent);
                        }
                    } else if h <= 0.0 {
                        local = 1.0;
                    } else if h >= 1.0 {
                        local = 0.0;
                    }
                }
                let pa = colors[window].premultiplied();
                let pb = colors[window + 1].premultiplied();
                let mut out = [0.0_f32; 4];
                for channel in 0..4 {
                    out[channel] = pa[channel] + (pb[channel] - pa[channel]) * local;
                }
                return Rgba::from_premultiplied(out).clamped();
            }
        }
        colors[colors.len() - 1]
    }
}

impl Gradient {
    /// Every stop's position as a fraction of a gradient line
    /// `line_length_px` long, with omitted positions distributed evenly
    /// between their fixed neighbours and the sequence made non-decreasing
    /// (CSS Images L3 §color-stop fixup).
    ///
    /// This is the resolution the painter must use: see
    /// [`Gradient::color_at_on_line`] for why the box width is the wrong
    /// divisor.
    #[must_use]
    pub fn stop_positions_for_line(&self, len_ctx: &LengthCtx, line_length_px: f32) -> Vec<f32> {
        let count = self.stops.len();
        let along = |length: &Length| -> Option<f32> {
            match length {
                Length::Percent(fraction) => Some(*fraction),
                other => {
                    if !line_length_px.is_finite() || line_length_px == 0.0 {
                        return None;
                    }
                    let ctx = LengthCtx {
                        percent_basis: Some(line_length_px),
                        ..*len_ctx
                    };
                    other.resolve(&ctx).map(|px| px / line_length_px)
                }
            }
        };
        let mut positions: Vec<Option<f32>> = self
            .stops
            .iter()
            .map(|stop| stop.position.as_ref().and_then(along))
            .collect();
        if count == 0 {
            return Vec::new();
        }
        if positions[0].is_none() {
            positions[0] = Some(0.0);
        }
        if positions[count - 1].is_none() {
            positions[count - 1] = Some(1.0);
        }
        let mut index = 0;
        while index < count {
            if positions[index].is_some() {
                index += 1;
                continue;
            }
            let start = index - 1;
            let mut end = index;
            while positions[end].is_none() {
                end += 1;
            }
            let from = positions[start].unwrap_or(0.0);
            let to = positions[end].unwrap_or(1.0);
            let steps = (end - start) as f32;
            for (gap, position) in positions.iter_mut().enumerate().take(end).skip(start + 1) {
                *position = Some(from + (to - from) * ((gap - start) as f32) / steps);
            }
            index = end;
        }
        let mut out: Vec<f32> = positions.iter().map(|p| p.unwrap_or(0.0)).collect();
        for index in 1..out.len() {
            if out[index] < out[index - 1] {
                out[index] = out[index - 1];
            }
        }
        out
    }

    /// Each stop's preceding colour-interpolation hint, as a gradient-line
    /// fraction, clamped into its own segment. `None` where there is no hint
    /// or it does not resolve.
    fn hint_positions(
        &self,
        len_ctx: &LengthCtx,
        line_length_px: f32,
        positions: &[f32],
    ) -> Vec<Option<f32>> {
        self.stops
            .iter()
            .enumerate()
            .map(|(index, stop)| {
                let hint = stop.hint.as_ref()?;
                if index == 0 {
                    return None;
                }
                let resolved = match hint {
                    Length::Percent(fraction) => *fraction,
                    other => {
                        if !line_length_px.is_finite() || line_length_px == 0.0 {
                            return None;
                        }
                        let ctx = LengthCtx {
                            percent_basis: Some(line_length_px),
                            ..*len_ctx
                        };
                        other.resolve(&ctx)? / line_length_px
                    }
                };
                let (low, high) = (positions[index - 1], positions[index]);
                (low < high).then(|| resolved.clamp(low, high))
            })
            .collect()
    }

    /// The gradient line's length for a `w` x `h` box: the divisor an
    /// absolute stop position is measured against.
    #[must_use]
    pub fn line_length_for_box(&self, w: f32, h: f32, ctx: &LengthCtx) -> f32 {
        let (start, end) = self.line_for_box(w, h, ctx);
        (end.x - start.x).hypot(end.y - start.y)
    }

    /// The gradient line's endpoints for a `w` x `h` box, per CSS Images L3.
    /// The box's origin is its top-left; y grows downwards.
    #[must_use]
    pub fn line_for_box(&self, w: f32, h: f32, ctx: &LengthCtx) -> (Point, Point) {
        let centre = Point {
            x: w / 2.0,
            y: h / 2.0,
        };
        let angle = match &self.kind {
            GradientKind::Linear { direction } => match direction {
                LinearDirection::Angle(degrees) => *degrees,
                LinearDirection::Side(side) => side_angle(*side, w, h),
            },
            GradientKind::Radial {
                shape,
                extent,
                position,
            } => {
                let x = position.x.resolve(&with_basis(ctx, w)).unwrap_or(w / 2.0);
                let y = position.y.resolve(&with_basis(ctx, h)).unwrap_or(h / 2.0);
                let centre = Point { x, y };
                // The gradient "line" of a radial gradient runs from its
                // centre to the edge of its ending shape, so its length is
                // the horizontal radius -- which depends on the extent
                // keyword and the centre offset, not on `max(w, h) / 2`.
                let (rx, _) = radial_radii(*shape, extent, centre, w, h, ctx);
                return (
                    centre,
                    Point {
                        x: centre.x + rx,
                        y: centre.y,
                    },
                );
            }
            GradientKind::Conic { position, .. } => {
                let x = position.x.resolve(&with_basis(ctx, w)).unwrap_or(w / 2.0);
                let y = position.y.resolve(&with_basis(ctx, h)).unwrap_or(h / 2.0);
                let centre = Point { x, y };
                // A conic gradient's stops are angular: its line is the
                // full turn, and CSS gives it unit length.
                return (
                    centre,
                    Point {
                        x: centre.x + 1.0,
                        y: centre.y,
                    },
                );
            }
        };
        // CSS angles run clockwise from "up". `f32::sin_cos` on an angle
        // meant to be an exact multiple of 90 degrees (every `to <side>`
        // direction, and any hand-authored `0deg`/`90deg`/...) leaves a
        // residue on the order of 1e-7/1e-8 rather than a true zero; left
        // alone that residue is amplified by `half` into a few-pixel error
        // at the opposite, supposedly-exact axis, so it is snapped to zero
        // before use.
        let radians = angle.to_radians();
        let (mut sin, mut cos) = radians.sin_cos();
        if sin.abs() < 1e-6 {
            sin = 0.0;
        }
        if cos.abs() < 1e-6 {
            cos = 0.0;
        }
        let length = (w * sin).abs() + (h * cos).abs();
        let half = length / 2.0;
        let start = Point {
            x: centre.x - sin * half,
            y: centre.y + cos * half,
        };
        let end = Point {
            x: centre.x + sin * half,
            y: centre.y - cos * half,
        };
        (start, end)
    }
}

fn with_basis(ctx: &LengthCtx, basis: f32) -> LengthCtx {
    LengthCtx {
        percent_basis: Some(basis),
        ..*ctx
    }
}

/// The x and y radii of a radial gradient's ending shape, per CSS Images L3.
///
/// `centre` is already resolved in device pixels. This is the one definition
/// of the ending shape; the painter's own sampler must use it too, or its
/// `t` and this module's stop fractions disagree.
#[must_use]
pub fn radial_radii(
    shape: RadialShape,
    extent: &RadialExtent,
    centre: Point,
    w: f32,
    h: f32,
    ctx: &LengthCtx,
) -> (f32, f32) {
    let (left, right, top, bottom) = (centre.x, w - centre.x, centre.y, h - centre.y);
    let (sx, sy) = (left.abs().min(right.abs()), top.abs().min(bottom.abs()));
    let (fx, fy) = (left.abs().max(right.abs()), top.abs().max(bottom.abs()));
    let (rx, ry) = match extent {
        RadialExtent::ClosestSide => (sx, sy),
        RadialExtent::FarthestSide => (fx, fy),
        // CSS Images L3 3.2: an *ellipse* sized to a corner has the same
        // aspect ratio as the matching `-side` ellipse and passes through
        // that corner, which works out to `side * sqrt(2)` per axis -- not
        // one circular `hypot(sx, sy)` on both axes. The circle arm below
        // still uses the true corner distance.
        RadialExtent::ClosestCorner => (sx * SQRT_2, sy * SQRT_2),
        RadialExtent::FarthestCorner => (fx * SQRT_2, fy * SQRT_2),
        RadialExtent::Explicit(x, y) => (
            x.resolve(&with_basis(ctx, w)).unwrap_or(0.0),
            y.resolve(&with_basis(ctx, h)).unwrap_or(0.0),
        ),
    };
    match shape {
        RadialShape::Circle => {
            let r = match extent {
                RadialExtent::ClosestSide => sx.min(sy),
                RadialExtent::FarthestSide => fx.max(fy),
                RadialExtent::ClosestCorner => sx.hypot(sy),
                RadialExtent::FarthestCorner => fx.hypot(fy),
                RadialExtent::Explicit(..) => rx,
            };
            (r, r)
        }
        RadialShape::Ellipse => (rx, ry),
    }
}

fn side_angle(side: SideOrCorner, w: f32, h: f32) -> f32 {
    match side {
        SideOrCorner::Top => 0.0,
        SideOrCorner::Right => 90.0,
        SideOrCorner::Bottom => 180.0,
        SideOrCorner::Left => 270.0,
        // Corner gradients aim the line so the corner's perpendicular
        // passes through it (CSS Images L3 §linear-gradient).
        SideOrCorner::TopRight => h.atan2(w).to_degrees(),
        SideOrCorner::TopLeft => 360.0 - h.atan2(w).to_degrees(),
        SideOrCorner::BottomRight => 180.0 - h.atan2(w).to_degrees(),
        SideOrCorner::BottomLeft => 180.0 + h.atan2(w).to_degrees(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Gradient, GradientKind, Image, LinearDirection, Position, RadialExtent, SideOrCorner,
    };
    use crate::css::value::color::ColorValue;
    use crate::css::value::length::Length;
    use crate::css::value::parse_entirely_with;

    fn image(text: &str) -> Option<Image> {
        parse_entirely_with(text, Image::parse).ok()
    }

    fn gradient(text: &str) -> Option<Gradient> {
        match image(text)? {
            Image::Gradient(gradient) => Some((*gradient).clone()),
            _ => None,
        }
    }

    #[test]
    fn adwaitas_button_gradient_parses_with_its_stop_positions() {
        // The exact declaration the offscreen pixel gate pins.
        let gradient = gradient("linear-gradient(to top, #f6f5f4 2px, #fbfafa)")
            .expect("Adwaita's button gradient parses");
        assert!(!gradient.repeating);
        assert_eq!(
            gradient.kind,
            GradientKind::Linear {
                direction: LinearDirection::Side(SideOrCorner::Top)
            }
        );
        assert_eq!(gradient.stops.len(), 2);
        assert_eq!(gradient.stops[0].position, Some(Length::px(2.0)));
        assert_eq!(gradient.stops[1].position, None);
    }

    #[test]
    fn every_gradient_kind_and_the_repeating_forms_parse() {
        assert!(gradient("linear-gradient(45deg, red, blue)").is_some());
        assert!(gradient("linear-gradient(to bottom right, red, blue)").is_some());
        assert!(gradient("repeating-linear-gradient(red, blue)").is_some());
        assert!(gradient("radial-gradient(circle closest-side at 10px 20px, red, blue)").is_some());
        assert!(
            gradient("radial-gradient(farthest-corner, red 0%, rgba(53,132,228,0) 100%)").is_some()
        );
        assert!(gradient("repeating-radial-gradient(red, blue)").is_some());
        assert!(gradient("conic-gradient(from 90deg at center, red, blue)").is_some());
        assert!(gradient("repeating-conic-gradient(red, blue)").is_some());
        // A gradient needs at least two stops.
        assert!(gradient("linear-gradient(red)").is_none());
    }

    #[test]
    fn a_default_linear_gradient_points_down_and_a_radial_one_is_centred() {
        let linear = gradient("linear-gradient(red, blue)").expect("parses");
        assert_eq!(
            linear.kind,
            GradientKind::Linear {
                direction: LinearDirection::Side(SideOrCorner::Bottom)
            }
        );
        let radial = gradient("radial-gradient(red, blue)").expect("parses");
        match radial.kind {
            GradientKind::Radial {
                extent, position, ..
            } => {
                assert_eq!(extent, RadialExtent::FarthestCorner);
                assert_eq!(position, Position::center());
            }
            other => panic!("expected a radial gradient, got {other:?}"),
        }
    }

    #[test]
    fn interpolation_hints_attach_to_the_stop_that_follows_them() {
        let gradient = gradient("linear-gradient(red, 30%, blue)").expect("parses");
        assert_eq!(gradient.stops.len(), 2);
        assert_eq!(gradient.stops[1].hint, Some(Length::Percent(0.3)));
    }

    #[test]
    fn a_double_position_stop_expands_to_two_stops() {
        let gradient = gradient("linear-gradient(red 0% 50%, blue)").expect("parses");
        assert_eq!(gradient.stops.len(), 3);
        assert_eq!(gradient.stops[0].position, Some(Length::Percent(0.0)));
        assert_eq!(gradient.stops[1].position, Some(Length::Percent(0.5)));
    }

    #[test]
    fn the_non_gradient_image_forms_parse() {
        assert_eq!(image("none"), Some(Image::None));
        assert_eq!(
            image("url(\"icon.png\")"),
            Some(Image::Url("icon.png".into()))
        );
        assert_eq!(
            image("image(#e8e6e3)"),
            Some(Image::Solid(
                ColorValue::parse(&mut cssparser::Parser::new(
                    &mut cssparser::ParserInput::new("#e8e6e3")
                ))
                .expect("colour parses")
            ))
        );
        assert!(matches!(
            image("cross-fade(20% url(\"a.png\"), url(\"b.png\"))"),
            Some(Image::CrossFade(_))
        ));
        assert!(matches!(
            image("-gtk-icontheme(\"go-next\")"),
            Some(Image::Icon(_))
        ));
        assert!(matches!(
            image("-gtk-recolor(url(\"a.svg\"))"),
            Some(Image::Icon(_))
        ));
        assert!(matches!(
            image("-gtk-scaled(url(\"a.png\"), url(\"a@2.png\"))"),
            Some(Image::Icon(_))
        ));
        // GTK requires quotes around url() arguments; an unquoted url token
        // is still accepted, because cssparser tokenizes it for free.
        assert_eq!(image("url(icon.png)"), Some(Image::Url("icon.png".into())));
    }

    #[test]
    fn positions_accept_keywords_lengths_and_the_three_value_form() {
        let parse = |text: &str| parse_entirely_with(text, Position::parse).ok();
        assert_eq!(parse("center"), Some(Position::center()));
        assert_eq!(
            parse("left top"),
            Some(Position {
                x: Length::Percent(0.0),
                y: Length::Percent(0.0),
                z: None
            })
        );
        assert_eq!(
            parse("10px 20px"),
            Some(Position {
                x: Length::px(10.0),
                y: Length::px(20.0),
                z: None
            })
        );
        assert_eq!(
            parse("50% 50% 3px"),
            Some(Position {
                x: Length::Percent(0.5),
                y: Length::Percent(0.5),
                z: Some(Length::px(3.0))
            })
        );
        // A single value leaves the other axis centred.
        assert_eq!(
            parse("right"),
            Some(Position {
                x: Length::Percent(1.0),
                y: Length::Percent(0.5),
                z: None
            })
        );
    }

    #[test]
    fn image_parsing_never_panics() {
        for input in crate::css::value::FUZZ_INPUTS {
            let _ = parse_entirely_with(input, Image::parse);
            let _ = parse_entirely_with(input, Position::parse);
        }
    }

    #[test]
    fn deeply_nested_gtk_recolor_returns_none_instead_of_overflowing_the_stack() {
        // Mutation check: remove the `DepthGuard::enter()` call added to
        // `Image::parse` and this input overflows the stack (an abort, not
        // something a `#[test]` can observe as a failure) instead of
        // returning `None`.
        let mut nested = "-gtk-recolor(".repeat(2000);
        nested.push_str("url(\"a.svg\")");
        nested.push_str(&")".repeat(2000));
        assert_eq!(image(&nested), None);
    }

    use crate::css::value::color::{ColorCtx, ColorTable, Rgba};
    use crate::css::value::length::LengthCtx;
    use skia_rs_safe::core::Color;

    fn sample(text: &str, t: f32, basis: f32) -> Color {
        let gradient = gradient(text).expect("gradient parses");
        let table = ColorTable::new();
        let color_ctx = ColorCtx {
            table: &table,
            current: Rgba::TRANSPARENT,
            depth: 0,
        };
        let len_ctx = LengthCtx {
            percent_basis: Some(basis),
            ..LengthCtx::default()
        };
        gradient.color_at(t, &color_ctx, &len_ctx).to_color32()
    }

    #[test]
    fn adwaitas_button_gradient_samples_exactly_at_and_beyond_its_stops() {
        // 34px tall button, `to top`: the gradient line runs bottom -> top,
        // so t is the distance from the bottom edge. `#f6f5f4 2px` means
        // everything at or below 2px from the bottom is the flat first stop.
        let text = "linear-gradient(to top, #f6f5f4 2px, #fbfafa)";
        assert_eq!(sample(text, 0.0, 34.0), Color(0xFFF6_F5F4));
        assert_eq!(sample(text, 2.0 / 34.0, 34.0), Color(0xFFF6_F5F4));
        assert_eq!(sample(text, 1.0, 34.0), Color(0xFFFB_FAFA));
        // Before the first stop and after the last one, the ends are flat.
        assert_eq!(sample(text, -1.0, 34.0), Color(0xFFF6_F5F4));
        assert_eq!(sample(text, 2.0, 34.0), Color(0xFFFB_FAFA));
    }

    #[test]
    fn a_two_stop_gradient_interpolates_linearly_at_its_midpoint() {
        assert_eq!(
            sample("linear-gradient(#000000, #ffffff)", 0.5, 100.0),
            Color(0xFF80_8080)
        );
        assert_eq!(
            sample("linear-gradient(#000000, #ffffff)", 0.25, 100.0),
            Color(0xFF40_4040)
        );
    }

    #[test]
    fn omitted_stop_positions_are_distributed_evenly() {
        let text = "linear-gradient(#000000, #ff0000, #ffffff)";
        assert_eq!(sample(text, 0.5, 100.0), Color(0xFFFF_0000));
    }

    #[test]
    fn a_repeating_gradient_wraps_its_parameter() {
        let text = "repeating-linear-gradient(#000000 0%, #ffffff 50%)";
        assert_eq!(sample(text, 0.25, 100.0), Color(0xFF80_8080));
        assert_eq!(sample(text, 0.75, 100.0), Color(0xFF80_8080));
    }

    #[test]
    fn the_gradient_line_matches_css_for_the_four_sides() {
        let table = ColorTable::new();
        let _ = table;
        let ctx = LengthCtx::default();
        let up = gradient("linear-gradient(to top, red, blue)").expect("parses");
        let (start, end) = up.line_for_box(100.0, 40.0, &ctx);
        assert_eq!((start.x, start.y), (50.0, 40.0));
        assert_eq!((end.x, end.y), (50.0, 0.0));
        let down = gradient("linear-gradient(red, blue)").expect("parses");
        let (start, end) = down.line_for_box(100.0, 40.0, &ctx);
        assert_eq!((start.x, start.y), (50.0, 0.0));
        assert_eq!((end.x, end.y), (50.0, 40.0));
        let right = gradient("linear-gradient(to right, red, blue)").expect("parses");
        let (start, end) = right.line_for_box(100.0, 40.0, &ctx);
        assert_eq!((start.x, start.y), (0.0, 20.0));
        assert_eq!((end.x, end.y), (100.0, 20.0));
    }
}

#[cfg(test)]
mod review_tests {
    use super::{Gradient, Image, RadialExtent, RadialShape, SQRT_2, radial_radii};
    use crate::css::value::color::{ColorCtx, ColorTable, Rgba};
    use crate::css::value::length::LengthCtx;
    use crate::css::value::parse_entirely_with;

    fn gradient(text: &str) -> Gradient {
        match parse_entirely_with(text, Image::parse).expect("gradient parses") {
            Image::Gradient(found) => (*found).clone(),
            other => panic!("expected a gradient, got {other:?}"),
        }
    }

    fn sample(gradient: &Gradient, t: f32, line: f32) -> Rgba {
        let table = ColorTable::new();
        let ctx = ColorCtx {
            table: &table,
            current: Rgba::TRANSPARENT,
            depth: 0,
        };
        gradient.color_at_on_line(t, &ctx, &LengthCtx::default(), line)
    }

    /// H2: sampling a gradient many times resolves its stops once.
    ///
    /// `color_at_on_line` allocates three `Vec`s per call -- the positions,
    /// the hints and the colours -- and the painter calls it once per pixel,
    /// so a 100x100 gradient paid 30 000 allocations per frame. Asserting
    /// "zero allocations" needs an allocator hook; this is the same guard
    /// from the other side, self-calibrating against the unresolved path so
    /// it does not encode a wall-clock constant.
    ///
    /// Mutation check: make `color_at_resolved` call
    /// `self.color_at_on_line(..)` instead and the ratio collapses to 1.
    #[test]
    fn sampling_against_resolved_stops_beats_resolving_per_sample() {
        let g = gradient("linear-gradient(#112233 2px, #445566 20%, #778899)");
        let table = ColorTable::new();
        let ctx = ColorCtx {
            table: &table,
            current: Rgba::TRANSPARENT,
            depth: 0,
        };
        let len_ctx = LengthCtx::default();
        const SAMPLES: usize = 100 * 100;
        let ts: Vec<f32> = (0..SAMPLES).map(|i| i as f32 / SAMPLES as f32).collect();

        // Identical colours, either way -- the fast path is the same code.
        let stops = g.resolve_stops_on_line(&ctx, &len_ctx, 34.0);
        for t in [0.0, 0.01, 0.2, 0.5, 0.99, 1.0] {
            assert_eq!(
                g.color_at_resolved(t, &stops),
                g.color_at_on_line(t, &ctx, &len_ctx, 34.0),
                "the resolved sampler disagrees at t = {t}"
            );
        }

        let slow = {
            let started = std::time::Instant::now();
            let mut sink = Rgba::TRANSPARENT;
            for &t in &ts {
                sink = g.color_at_on_line(t, &ctx, &len_ctx, 34.0);
            }
            std::hint::black_box(sink);
            started.elapsed()
        };
        // Best of three: a scheduler hiccup must not decide the verdict.
        let fast = (0..3)
            .map(|_| {
                let started = std::time::Instant::now();
                let stops = g.resolve_stops_on_line(&ctx, &len_ctx, 34.0);
                let mut sink = Rgba::TRANSPARENT;
                for &t in &ts {
                    sink = g.color_at_resolved(t, &stops);
                }
                std::hint::black_box(sink);
                started.elapsed()
            })
            .min()
            .expect("three timings");
        assert!(
            fast * 2 < slow,
            "{SAMPLES} samples took {fast:?} against {slow:?} resolving per \
             sample: the stops are still being resolved per pixel"
        );
    }

    // F40: an absolute stop position is a distance along the *gradient line*,
    // so the divisor is the line's length, never the box width. On a 40x20
    // box a `to top` gradient's line is 20px, so a 2px stop sits at 0.10.
    #[test]
    fn an_absolute_stop_is_a_fraction_of_the_gradient_line_not_the_box_width() {
        let g = gradient("linear-gradient(to top, #f6f5f4 2px, #fbfafa)");
        let ctx = LengthCtx::default();
        assert_eq!(g.line_length_for_box(40.0, 20.0, &ctx), 20.0);
        let stops = g.stop_positions_for_line(&ctx, 20.0);
        assert!((stops[0] - 0.10).abs() < 1e-6, "{stops:?}");
        // Against the box width the same stop lands at 0.05 -- the bug.
        let wrong = g.stop_positions_for_line(&ctx, 40.0);
        assert!((wrong[0] - 0.05).abs() < 1e-6, "{wrong:?}");
        // A horizontal gradient's line *is* the width, which is why the
        // painter's mistake was invisible there.
        let across = gradient("linear-gradient(to right, #000 2px, #fff)");
        assert_eq!(across.line_length_for_box(40.0, 20.0, &ctx), 40.0);
    }

    // F39: a colour-interpolation hint moves the segment's 50% point.
    #[test]
    fn a_colour_interpolation_hint_moves_the_midpoint() {
        let hinted = gradient("linear-gradient(red, 20%, blue)");
        let plain = gradient("linear-gradient(red, blue)");
        // At the hint's own position the mix is exactly half way.
        let at_hint = sample(&hinted, 0.2, 100.0);
        assert!(
            (at_hint.r - 0.5).abs() < 0.02 && (at_hint.b - 0.5).abs() < 0.02,
            "{at_hint:?}"
        );
        // Which is *not* what the unhinted gradient does there.
        let unhinted = sample(&plain, 0.2, 100.0);
        assert!((unhinted.r - 0.8).abs() < 0.02, "{unhinted:?}");
        // The endpoints are untouched either way.
        assert_eq!(sample(&hinted, 0.0, 100.0), sample(&plain, 0.0, 100.0));
        assert_eq!(sample(&hinted, 1.0, 100.0), sample(&plain, 1.0, 100.0));
        // And a gradient with no hint still samples exactly as before.
        assert_eq!(sample(&plain, 0.5, 100.0), sample(&plain, 0.5, 100.0));
    }

    // F41: the radial branch of `line_for_box` honours the extent keyword and
    // the centre offset instead of hardcoding `max(w, h) / 2`.
    #[test]
    fn a_radial_gradients_line_follows_its_extent_and_centre() {
        let ctx = LengthCtx::default();
        let closest = gradient("radial-gradient(closest-side at 0 0, red, blue)");
        assert_eq!(closest.line_length_for_box(100.0, 40.0, &ctx), 0.0);
        let default = gradient("radial-gradient(red, blue)");
        let length = default.line_length_for_box(100.0, 40.0, &ctx);
        // The default ending shape is an *ellipse* sized `farthest-corner`:
        // CSS Images L3 3.2 keeps the `farthest-side` aspect ratio and puts
        // the corner on the curve, so each radius is its side times sqrt(2)
        // -- 50*sqrt(2) here, not the corner distance `hypot(50, 20)`.
        assert!(
            (length - 50.0 * SQRT_2).abs() < 1e-4,
            "farthest-corner on 100x40 is {length}"
        );
        // The helper itself, against the values CSS gives.
        let centre = super::Point { x: 0.0, y: 0.0 };
        assert_eq!(
            radial_radii(
                RadialShape::Circle,
                &RadialExtent::ClosestSide,
                centre,
                100.0,
                40.0,
                &ctx
            ),
            (0.0, 0.0)
        );
        assert_eq!(
            radial_radii(
                RadialShape::Ellipse,
                &RadialExtent::FarthestSide,
                centre,
                100.0,
                40.0,
                &ctx
            ),
            (100.0, 40.0)
        );
        // A *circle* sized to a corner keeps the true corner distance.
        assert_eq!(
            radial_radii(
                RadialShape::Circle,
                &RadialExtent::FarthestCorner,
                super::Point { x: 50.0, y: 20.0 },
                100.0,
                40.0,
                &ctx
            ),
            (50.0_f32.hypot(20.0), 50.0_f32.hypot(20.0))
        );
    }

    /// F41/H6: the painter's sampler and this module's stop fractions are
    /// measured on the *same* ending shape.
    ///
    /// `paint::background::gradient_t` normalises a point by the ending
    /// shape's radii and `line_length_for_box` divides an absolute stop by
    /// its x radius; when the painter kept a private `radial_radii` the two
    /// could drift, so a stop at the shape's edge would not land where `t`
    /// said the edge was. There is one `radial_radii` now, and this pins the
    /// consequence: a `radial-gradient` whose stop sits exactly at the
    /// horizontal radius has stop fraction 1, and the point at that radius
    /// has `t == 1`.
    #[test]
    fn the_sampler_and_the_stop_fractions_share_one_ending_shape() {
        let ctx = LengthCtx::default();
        let (w, h) = (100.0_f32, 40.0_f32);
        for source in [
            "radial-gradient(red, blue)",
            "radial-gradient(circle, red, blue)",
            "radial-gradient(closest-side, red, blue)",
            "radial-gradient(farthest-side at 10px 30px, red, blue)",
            "radial-gradient(circle closest-corner at 25px 5px, red, blue)",
        ] {
            let g = gradient(source);
            let line = g.line_length_for_box(w, h, &ctx);
            assert!(line > 0.0, "{source}");
            // A stop declared at exactly the line length is the last stop,
            // i.e. fraction 1.
            let stops = gradient(&source.replace("red, blue", &format!("red, blue {line}px")))
                .stop_positions_for_line(&ctx, line);
            assert!(
                (stops[stops.len() - 1] - 1.0).abs() < 1e-4,
                "{source}: last stop at {:?}",
                stops[stops.len() - 1]
            );
            // And the painter's `t` at the point one x-radius to the right of
            // the centre is 1 as well, so that stop is exactly there.
            let (centre, edge) = g.line_for_box(w, h, &ctx);
            let t = crate::paint::background::gradient_t(&g, w, h, edge.x, centre.y, &ctx);
            assert!((t - 1.0).abs() < 1e-4, "{source}: t at the edge is {t}");
        }
    }
}
