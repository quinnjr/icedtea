//! Wallpaper decode, scene ordering, and the colours the scene is painted
//! with.
//!
//! Everything here is renderer-agnostic and unit-testable: `SceneLayer`,
//! `scene_order`, `decoration_strip_geometry`, `wallpaper_color` and
//! `hex_to_rgba` are pure, and `WallpaperState`/`spawn_wallpaper_decode` are
//! a worker thread and a decoded image. There is no draw call anywhere in
//! this file, and there will not be one: the compositor renders through a
//! retained scene graph that the compositor library damages and commits
//! itself, so "how a frame is drawn" is not this crate's decision to make.
//! What this crate still decides is *what colour* and *in what order*, which
//! is what remains here.

use std::os::unix::net::UnixStream;

use icedtea_contract::Rectangle;
use icedtea_registry_schema::Appearance;

use crate::decoration;
use crate::window::Window;

/// Z-order layers in a frame, back to front. Used by `scene_order` (pure,
/// tested) and mirrored by the element ordering the compositor library's
/// scene graph is built in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SceneLayer {
    Wallpaper,
    Windows,
    SnapPreview,
}

/// Returns the layers present in a frame, back to front. `Windows` is
/// omitted when there are none to draw; `SnapPreview` is present only while
/// a drag is showing a snap target.
pub fn scene_order(windows: &[&Window], snap_active: bool) -> Vec<SceneLayer> {
    let mut order = vec![SceneLayer::Wallpaper];
    if !windows.is_empty() {
        order.push(SceneLayer::Windows);
    }
    if snap_active {
        order.push(SceneLayer::SnapPreview);
    }
    order
}

/// The SSD title-bar strip's geometry, one rectangle per window, computed
/// via `crate::decoration::title_bar_rect`. Real geometry, derived from each
/// window's real position/size, for whatever scene-graph layer paints the
/// decoration strip.
///
/// These rects are **frame**-relative -- `w.geometry` is the whole frame, and
/// the strip is its top `TITLE_BAR_HEIGHT` rows. Re-review finding New-4: an
/// SSD client is now configured and mapped at
/// `decoration::content_rect(w.geometry, true)`, which starts exactly where
/// these strips end, so the two no longer overlap. Anything that changes one
/// side of that has to change the other.
pub fn decoration_strip_geometry(windows: &[&Window]) -> Vec<Rectangle> {
    windows
        .iter()
        .map(|w| decoration::title_bar_rect(w.geometry))
        .collect()
}

/// The part of an image of `size` that fills `output` without being stretched: its middle,
/// as large as there is.
///
/// Deviation 4 (design spec): there is no scaling-mode field anywhere in the
/// model or config, so this is the only behaviour. `output` has the shape that the user sees,
/// turned and scaled.
pub fn wallpaper_source(size: (u32, u32), output: Rectangle) -> wlr::FBox {
    let (width, height) = (f64::from(size.0), f64::from(size.1));
    let to = (
        f64::from(output.width.max(1)),
        f64::from(output.height.max(1)),
    );
    let scale = (width / to.0).min(height / to.1);
    let (w, h) = ((to.0 * scale).min(width), (to.1 * scale).min(height));
    wlr::FBox::new((width - w) / 2.0, (height - h) / 2.0, w, h)
}

/// The solid wallpaper color: `appearance.palette.background` converted to
/// RGBA. Used as the frame's clear color, and as the fallback until (or
/// unless) `appearance.wallpaper`'s image has finished decoding.
pub fn wallpaper_color(appearance: &Appearance) -> [f32; 4] {
    hex_to_rgba(&appearance.palette.background)
}

pub fn hex_to_rgba(hex: &str) -> [f32; 4] {
    let hex = hex.trim_start_matches('#');
    let v = u32::from_str_radix(hex, 16).unwrap_or(0x000000);
    let r = ((v >> 16) & 0xff) as f32 / 255.0;
    let g = ((v >> 8) & 0xff) as f32 / 255.0;
    let b = (v & 0xff) as f32 / 255.0;
    [r, g, b, 1.0]
}

/// Bound of 1: only the most recently decoded image matters, and the main
/// loop drains promptly on every event-loop pass. The bound exists so a
/// wedged consumer can't let a runaway producer pile up allocations, not
/// because backpressure is expected in practice.
const WALLPAPER_CHANNEL_BOUND: usize = 1;

/// A wallpaper as it came from the worker.
#[derive(Debug)]
pub struct Decoded {
    pub image: image::RgbaImage,
    /// It is as large as the file has it, and no larger one is to be had.
    pub is_whole: bool,
}

/// Decode the picture at `path`, as large as it is needed to fill each of `sizes`, or as it is if
/// it is not that large or there is no size. What is over would only take up memory: it is there
/// once for the compositor and once more for each output.
fn decode_wallpaper(path: &str, sizes: &[(u32, u32)]) -> image::ImageResult<Decoded> {
    let picture = image::open(path)?;
    let (width, height) = (picture.width(), picture.height());
    let scales = sizes.iter().map(|&(w, h)| {
        let [w, h] = [(w, width), (h, height)].map(|(to, from)| f64::from(to) / f64::from(from));
        w.max(h)
    });
    let scale = scales.reduce(f64::max).filter(|scale| *scale < 1.0);
    let Some(scale) = scale else {
        let image = picture.into_rgba8();
        return Ok(Decoded {
            image,
            is_whole: true,
        });
    };
    // One of the sides is a whole number already, give or take the last digit.
    let to = |side: u32| ((f64::from(side) * scale - 1e-6).ceil() as u32).max(1);
    // The plain mean of whole pixels takes a fifth of the time and no memory to speak of, but is
    // uneven where it is of one here and of two there.
    let picture = match scale <= 0.5 {
        true => picture.thumbnail_exact(to(width), to(height)),
        false => {
            let filter = image::imageops::FilterType::Triangle;
            picture.resize_exact(to(width), to(height), filter)
        }
    };
    Ok(Decoded {
        image: picture.into_rgba8(),
        is_whole: false,
    })
}

/// Spawns a worker thread that decodes `path` (if any) via the `image`
/// crate into an RGBA buffer for outputs of these `sizes`, in their own pixels, and ships the
/// result back over a `crossbeam_channel`. A `None` path, or a decode failure, both resolve to
/// `None` -- the solid wallpaper color remains correct in either case, and
/// the receiver always gets exactly one message either way.
///
/// Decoding a multi-megapixel image is CPU-heavy; keeping it on a worker
/// thread (per the binding threading model) keeps the caller's loop from
/// stalling on it.
///
/// `wake`, when given, is nudged (`backend::wake`) after the result is sent
/// on `tx` -- the same wake-pipe treatment `State::spawn_config_reload`
/// gives the config-reload channel, so a loop blocked in `Until::Stop`'s
/// `dispatch(-1)` sees the decode result the moment it arrives instead of
/// only once some unrelated event wakes it (or, on an otherwise idle
/// compositor, not until shutdown). `None` (no caller wires one) degrades to
/// the pre-wake-pipe behavior: the result sits on the channel until
/// something else wakes the loop.
pub fn spawn_wallpaper_decode(
    path: Option<String>,
    sizes: Vec<(u32, u32)>,
    wake: Option<UnixStream>,
) -> crossbeam_channel::Receiver<Option<Decoded>> {
    let (tx, rx) = crossbeam_channel::bounded(WALLPAPER_CHANNEL_BOUND);
    std::thread::spawn(move || {
        let start = std::time::Instant::now();
        let decoded = path.as_deref().and_then(|p| match decode_wallpaper(p, &sizes) {
            Ok(decoded) => {
                let (width, height) = decoded.image.dimensions();
                tracing::debug!(path = %p, width, height, took = ?start.elapsed(), "wallpaper decoded");
                Some(decoded)
            }
            Err(err) => {
                tracing::warn!(path = %p, "failed to decode wallpaper image: {err}");
                None
            }
        });
        let _ = tx.send(decoded);
        if let Some(wake) = wake {
            crate::backend::wake(&wake);
        }
    });
    rx
}

/// Holds the wallpaper image pipeline's state: which picture there is to be, for what sizes it was
/// asked for, and the most recently decoded buffer, if any. There is no GPU upload here -- that
/// belongs to whatever renderer the compositor library drives, which lands with task 5.
#[derive(Default)]
pub struct WallpaperState {
    decoded: Option<image::RgbaImage>,
    /// Where `decoded` is from.
    decoded_from: Option<String>,
    wanted: Option<String>,
    /// The sizes that `wanted` was last asked for in. `None` if it was not yet.
    asked: Option<Vec<(u32, u32)>>,
    /// Whether `decoded` is as large as the file has it.
    is_whole: bool,
}

impl WallpaperState {
    pub fn new() -> Self {
        Self::default()
    }

    /// There is to be the picture at `path` from now on.
    pub fn want(&mut self, path: Option<String>) {
        self.wanted = path;
        self.asked = None;
        self.is_whole = false;
    }

    /// What is to be decoded for outputs of these `sizes`, if what was asked for is not enough. It
    /// counts as asked for then.
    pub fn to_decode(&mut self, sizes: &[(u32, u32)]) -> Option<String> {
        let path = self.wanted.as_ref().filter(|_| !sizes.is_empty())?;
        let is_covered = |asked: &Vec<(u32, u32)>, (w, h): (u32, u32)| {
            asked.iter().any(|asked| asked.0 >= w && asked.1 >= h)
        };
        let is_enough = |asked| sizes.iter().all(|size| is_covered(asked, *size));
        if self.is_whole || self.asked.as_ref().is_some_and(is_enough) {
            return None;
        }
        self.asked = Some(sizes.to_vec());
        Some(path.clone())
    }

    /// What was asked for has come, or could not be had. Whether there is another image now, or
    /// none: the one there is stays if only a larger one of the same picture could not be had, as
    /// its file may be gone by now.
    pub fn arrive(&mut self, decoded: Option<Decoded>) -> bool {
        if decoded.is_none() && self.decoded.is_some() && self.decoded_from == self.wanted {
            return false;
        }
        self.is_whole = decoded.as_ref().is_some_and(|it| it.is_whole);
        self.decoded = decoded.map(|it| it.image);
        self.decoded_from.clone_from(&self.wanted);
        true
    }

    /// Record a freshly decoded image (or a failed/absent decode).
    pub fn set_decoded(&mut self, image: Option<image::RgbaImage>) {
        self.decoded = image;
    }

    /// The most recently decoded wallpaper image, if any.
    pub fn decoded(&self) -> Option<&image::RgbaImage> {
        self.decoded.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture is made as large as the outputs need it to be filled, in its own shape, and never
    /// larger than it is.
    // Mutation checks: take the smaller scale of the two sides, or the smallest of the outputs;
    // enlarge it; have it whole in any case, or say that it is.
    #[test]
    fn a_picture_is_decoded_as_large_as_it_is_needed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a.png");
        let grey = image::GrayImage::from_pixel(400, 200, image::Luma([77]));
        grey.save(&path).expect("saved");
        let path = path.to_str().expect("a path");
        let is = |sizes: &[(u32, u32)]| {
            let is = decode_wallpaper(path, sizes).expect("decoded");
            assert!(is.image.pixels().all(|it| it.0 == [77, 77, 77, 255]));
            (is.image.dimensions(), is.is_whole)
        };
        assert_eq!(is(&[(200, 100)]), ((200, 100), false));
        assert_eq!(
            is(&[(150, 100)]),
            ((200, 100), false),
            "cropped at the sides"
        );
        assert_eq!(
            is(&[(300, 100)]),
            ((300, 150), false),
            "cropped above and below"
        );
        assert_eq!(is(&[(100, 50), (200, 100), (20, 10)]), ((200, 100), false));
        assert_eq!(is(&[(400, 100)]), ((400, 200), true));
        assert_eq!(is(&[(4000, 100)]), ((400, 200), true));
        assert_eq!(is(&[]), ((400, 200), true));
        // The page of the settings has one of 1366 pixels, which has no whole number of rows here.
        assert_eq!(is(&[(133, 66)]), ((133, 67), false));
    }

    /// It is asked for once, and again only for an output that needs more of it than there is.
    // Mutation checks: ask without an output; ask each time; do not ask for a larger one; ask for
    // more than all of it; keep what was asked for with another path.
    #[test]
    fn a_picture_is_decoded_again_only_for_a_larger_output() {
        let mut state = WallpaperState::new();
        let decoded = |is_whole| {
            let image = image::RgbaImage::new(1, 1);
            Some(Decoded { image, is_whole })
        };
        assert_eq!(state.to_decode(&[(100, 100)]), None);
        state.want(Some("/a".to_string()));
        assert_eq!(state.to_decode(&[]), None);
        let a = Some("/a".to_string());
        assert_eq!(state.to_decode(&[(100, 100)]), a);
        assert_eq!(state.to_decode(&[(100, 100)]), None, "it is on its way");
        state.arrive(decoded(false));
        assert_eq!(state.to_decode(&[(100, 100), (50, 100)]), None);
        assert_eq!(state.to_decode(&[(50, 101)]), a);
        state.arrive(decoded(true));
        assert_eq!(state.to_decode(&[(9000, 9000)]), None, "there is no more");
        state.want(Some("/b".to_string()));
        assert_eq!(state.to_decode(&[(50, 50)]), Some("/b".to_string()));
        // One that cannot be decoded is not tried over and over.
        state.arrive(None);
        assert_eq!(state.to_decode(&[(50, 50)]), None);
    }

    /// The image that there is outlives its file, but not another picture that cannot be decoded.
    // Mutation checks: drop it with any failure; keep it with any; forget where it is from.
    #[test]
    fn a_picture_that_is_gone_is_still_shown() {
        let mut state = WallpaperState::new();
        let image = image::RgbaImage::new(1, 1);
        let is_whole = false;
        state.want(Some("/a".to_string()));
        assert!(state.arrive(Some(Decoded { image, is_whole })));
        assert!(!state.arrive(None) && state.decoded().is_some());
        state.want(Some("/b".to_string()));
        assert!(state.arrive(None) && state.decoded().is_none());
    }

    /// The picture keeps its shape, fills the output, and has its middle in the middle.
    // Mutation checks: take all of it; take the larger scale; start at its corner.
    #[test]
    fn a_wallpaper_is_cropped_and_not_stretched() {
        let output = |width, height| Rectangle {
            x: 50,
            y: 60,
            width,
            height,
        };
        let cases = [
            ((1920, 1080), (1920, 1080), [0.0, 0.0, 1920.0, 1080.0]),
            ((1920, 1080), (1280, 720), [0.0, 0.0, 1920.0, 1080.0]),
            // Another shape, and a turned output.
            ((400, 100), (200, 100), [100.0, 0.0, 200.0, 100.0]),
            ((100, 400), (200, 100), [0.0, 175.0, 100.0, 50.0]),
            ((1600, 900), (900, 1600), [546.875, 0.0, 506.25, 900.0]),
        ];
        for (size, (w, h), expected) in cases {
            let is = wallpaper_source(size, output(w, h));
            assert_eq!([is.x, is.y, is.width, is.height], expected, "{size:?}");
        }
    }

    fn fake_window() -> Window {
        Window {
            id: icedtea_contract::WindowId(1),
            app_id: "a".into(),
            title: "t".into(),
            pid: 1,
            workspace: 0,
            geometry: Rectangle {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
            maximized: false,
            minimized: false,
            fullscreen: false,
            focused: true,
            mapped: true,
            client_decorations_requested: None,
            attention: false,
        }
    }

    #[test]
    fn order_has_wallpaper_first_snap_last() {
        let w = fake_window();
        let order = scene_order(&[&w], true);
        assert_eq!(order[0], SceneLayer::Wallpaper);
        assert_eq!(order.last(), Some(&SceneLayer::SnapPreview));
        assert!(order.contains(&SceneLayer::Windows));
    }

    #[test]
    fn no_windows_skips_window_layer() {
        assert_eq!(
            scene_order(&[], true),
            vec![SceneLayer::Wallpaper, SceneLayer::SnapPreview]
        );
        assert_eq!(scene_order(&[], false), vec![SceneLayer::Wallpaper]);
    }

    #[test]
    fn hex_conversion() {
        assert_eq!(hex_to_rgba("#ff0000"), [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(
            hex_to_rgba("#1e1e2e"),
            [30.0 / 255.0, 30.0 / 255.0, 46.0 / 255.0, 1.0]
        );
    }

    #[test]
    fn decoration_strip_geometry_uses_title_bar_rect() {
        let w = fake_window();
        assert_eq!(
            decoration_strip_geometry(&[&w]),
            vec![decoration::title_bar_rect(w.geometry)]
        );
    }

    #[test]
    fn decoration_strip_geometry_is_empty_with_no_windows() {
        assert_eq!(decoration_strip_geometry(&[]), Vec::<Rectangle>::new());
    }

    #[test]
    fn wallpaper_state_starts_empty_and_records_a_decode() {
        let mut w = WallpaperState::new();
        assert!(w.decoded().is_none());
        let image = image::RgbaImage::new(1, 1);
        w.set_decoded(Some(image.clone()));
        assert_eq!(w.decoded(), Some(&image));
    }
}
