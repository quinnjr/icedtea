//! How many pixels each surface of a window is drawn with, and how the compositor is told.

use wayland_client::protocol::{wl_output, wl_surface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

use super::{InputEvent, SurfaceTarget, WindowState};
use crate::scale::Scale;

/// What a compositor has for it, and what it has said.
#[derive(Default)]
pub(super) struct Scales {
    pub fraction_manager: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    pub viewporter: Option<wp_viewporter::WpViewporter>,
    pub output_manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    pub outputs: Vec<Output>,
    /// For a surface of which nothing was said yet: that comes only once it is on an output, and
    /// so after its first frame.
    guess: Option<Scale>,
    told: Vec<(SurfaceTarget, Told)>,
}

/// What was said of one surface.
#[derive(Clone, Copy, Default)]
struct Told {
    /// By `wp_fractional_scale_v1`, which goes before the other.
    exact: Option<Scale>,
    /// By `wl_surface.preferred_buffer_scale`, rounded up.
    whole: Option<Scale>,
}

/// An output, to guess by.
pub(super) struct Output {
    pub proxy: wl_output::WlOutput,
    name: u32,
    whole: i32,
    /// In its own pixels.
    mode: Option<(i32, i32)>,
    /// In those of surfaces.
    logical: Option<(i32, i32)>,
}

impl Output {
    pub(super) fn new(name: u32, proxy: wl_output::WlOutput) -> Output {
        Output {
            proxy,
            name,
            whole: 1,
            mode: None,
            logical: None,
        }
    }

    fn scale(&self, is_exact: bool) -> Scale {
        let exact = self.mode.zip(self.logical).filter(|_| is_exact);
        exact
            .and_then(|(mode, logical)| ratio(mode, logical))
            .unwrap_or_else(|| Scale::whole(self.whole))
    }
}

/// How many times larger a mode is than what it shows. One of the two may lie on its side, and the
/// logical size is rounded.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a scale, and `as` keeps to the range"
)]
fn ratio(mode: (i32, i32), logical: (i32, i32)) -> Option<Scale> {
    let area = |(width, height): (i32, i32)| f64::from(width) * f64::from(height);
    let ratio = (area(mode) / area(logical)).sqrt();
    (ratio.is_finite() && ratio > 0.0).then(|| Scale::from_120ths((ratio * 120.0).round() as u32))
}

impl Scales {
    /// Ask what the outputs have, for [`Self::guess`] once that has come.
    pub(super) fn ask_outputs(&self, qh: &QueueHandle<WindowState>) {
        if !self.has_exact() {
            return;
        }
        if let Some(manager) = &self.output_manager {
            for output in &self.outputs {
                manager.get_xdg_output(&output.proxy, qh, output.name);
            }
        }
    }

    /// Whether an output that comes now is of no use any more.
    pub(super) fn is_guessed(&self) -> bool {
        self.guess.is_some()
    }

    /// Expect a new surface on the output that has the most pixels: too many of them do less harm
    /// than too few. The outputs are not needed any more.
    pub(super) fn guess(&mut self) {
        let is_exact = self.has_exact();
        let outputs = std::mem::take(&mut self.outputs);
        let scales = outputs.iter().map(|output| output.scale(is_exact));
        self.guess = Some(scales.max().unwrap_or_default());
        for output in outputs {
            if output.proxy.version() >= 3 {
                output.proxy.release();
            }
        }
        if let Some(manager) = self.output_manager.take() {
            manager.destroy();
        }
    }

    /// A scale that is no whole number is of no use without a way to say how large the surface is.
    fn has_exact(&self) -> bool {
        self.fraction_manager.is_some() && self.viewporter.is_some()
    }

    /// How `target` is drawn. A popup is where the window is, as far as is known.
    pub(super) fn of(&self, target: SurfaceTarget) -> Scale {
        self.told_of(target)
            .or_else(|| self.told_of(SurfaceTarget::Window))
            .or(self.guess)
            .unwrap_or_default()
    }

    fn told_of(&self, target: SurfaceTarget) -> Option<Scale> {
        let (_, told) = self.told.iter().find(|(of, _)| *of == target)?;
        told.exact.or(told.whole)
    }

    /// Forget a surface that is gone.
    pub(super) fn forget(&mut self, target: SurfaceTarget) {
        self.told.retain(|(of, _)| *of != target);
    }

    /// Have it said what the scale of `surface` is.
    pub(super) fn listen(
        &self,
        surface: &wl_surface::WlSurface,
        target: SurfaceTarget,
        qh: &QueueHandle<WindowState>,
    ) -> Scaling {
        let manager = self.fraction_manager.as_ref().filter(|_| self.has_exact());
        Scaling {
            fraction: manager.map(|manager| manager.get_fractional_scale(surface, qh, target)),
            viewport: None,
            size: None,
            whole: 1,
        }
    }
}

impl WindowState {
    /// Note what was said of `target`, and tell the window if that is another scale.
    fn told_scale(&mut self, target: SurfaceTarget, note: impl FnOnce(&mut Told)) {
        let before = self.scales.of(target);
        let told = &mut self.scales.told;
        let at = told.iter().position(|(of, _)| *of == target);
        let at = at.unwrap_or_else(|| {
            told.push((target, Told::default()));
            told.len() - 1
        });
        note(&mut told[at].1);
        if self.scales.of(target) != before {
            let whole = self.scales.of(SurfaceTarget::Window).ceil();
            let whole = i32::try_from(whole).unwrap_or(1);
            self.events.push(InputEvent::ScaleChanged(whole));
        }
    }

    pub(super) fn told_whole_scale(&mut self, target: SurfaceTarget, factor: i32) {
        self.told_scale(target, |told| told.whole = Some(Scale::whole(factor)));
    }
}

/// What a surface has for its scale, and what of it the compositor knows.
pub(crate) struct Scaling {
    fraction: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    /// Only there once it is needed.
    viewport: Option<wp_viewport::WpViewport>,
    /// What the viewport makes the buffer, if anything.
    size: Option<(i32, i32)>,
    /// The scale of the buffer.
    whole: i32,
}

impl Scaling {
    /// Say that the next buffer of `surface` is one of `scale` for `size`. To be sent with it.
    pub(super) fn apply(
        &mut self,
        surface: &wl_surface::WlSurface,
        scales: &Scales,
        size: (u32, u32),
        scale: Scale,
        qh: &QueueHandle<WindowState>,
    ) {
        // By the one, or by the other: a viewport is measured after the scale of the buffer.
        let is_exact = self.fraction.is_some();
        let whole = if is_exact { 1 } else { whole_of(scale) };
        if whole != self.whole && surface.version() >= 3 {
            surface.set_buffer_scale(whole);
            self.whole = whole;
        }
        let side = |side: u32| i32::try_from(side.max(1)).unwrap_or(i32::MAX);
        let wanted = (is_exact && !scale.is_one()).then(|| (side(size.0), side(size.1)));
        if wanted == self.size {
            return;
        }
        if self.viewport.is_none() {
            let viewporter = scales.viewporter.as_ref();
            self.viewport = viewporter.map(|all| all.get_viewport(surface, qh, ()));
        }
        if let Some(viewport) = &self.viewport {
            // That is how to unset it.
            let (width, height) = wanted.unwrap_or((-1, -1));
            viewport.set_destination(width, height);
            self.size = wanted;
        }
    }
}

fn whole_of(scale: Scale) -> i32 {
    i32::try_from(scale.ceil()).unwrap_or(1)
}

impl Drop for Scaling {
    fn drop(&mut self) {
        if let Some(viewport) = &self.viewport {
            viewport.destroy();
        }
        if let Some(fraction) = &self.fraction {
            fraction.destroy();
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, SurfaceTarget> for WindowState {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        target: &SurfaceTarget,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && scale > 0
        {
            let scale = Scale::from_120ths(scale);
            state.told_scale(*target, |told| told.exact = Some(scale));
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for WindowState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut outputs = state.scales.outputs.iter_mut();
        let Some(output) = outputs.find(|output| output.name == *name) else {
            return;
        };
        match event {
            wl_output::Event::Scale { factor } => output.whole = factor.max(1),
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } if flags
                .into_result()
                .is_ok_and(|flags| flags.contains(wl_output::Mode::Current)) =>
            {
                output.mode = Some((width, height));
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for WindowState {
    fn event(
        state: &mut Self,
        proxy: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::LogicalSize { width, height } = event {
            let mut outputs = state.scales.outputs.iter_mut();
            if let Some(output) = outputs.find(|output| output.name == *name) {
                output.logical = Some((width, height));
            }
            // That was all there is to know. What else is under way for it goes nowhere.
            proxy.destroy();
        }
    }
}

delegate_noop!(WindowState: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(WindowState: ignore wp_viewporter::WpViewporter);
delegate_noop!(WindowState: ignore wp_viewport::WpViewport);
delegate_noop!(WindowState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    /// What an output shows is rounded to whole pixels, and can lie on its side.
    // Mutation checks: compare only the widths; leave out the rounding.
    #[test]
    fn the_scale_of_an_output_is_told_from_its_sizes() {
        for (mode, logical, scale) in [
            ((1920, 1080), (1920, 1080), 120),
            ((1680, 1050), (1344, 840), 150),
            ((1920, 1080), (1097, 617), 210),
            ((1366, 768), (1093, 614), 150),
            ((1366, 768), (781, 439), 210),
            ((1920, 1080), (720, 1280), 180),
            ((3840, 2160), (1920, 1080), 240),
        ] {
            let is = ratio(mode, logical).map(Scale::as_120ths);
            assert_eq!(is, Some(scale), "{mode:?} as {logical:?}");
        }
        assert_eq!(ratio((1920, 1080), (0, 0)), None);
        assert_eq!(ratio((0, 0), (1920, 1080)), None);
    }

    /// The exact scale goes before the whole one, whichever comes first, and a popup is taken to
    /// be where the window is until more is known.
    // Mutation checks: take the whole one first; give a popup the guess.
    #[test]
    fn the_exact_scale_is_what_counts() {
        let popup = SurfaceTarget::Popup(crate::window::popup::PopupKey::from_raw(7));
        let mut state = WindowState::new_for_test();
        state.scales.guess = Some(Scale::whole(3));
        assert_eq!(state.scales.of(SurfaceTarget::Window), Scale::whole(3));
        state.told_whole_scale(SurfaceTarget::Window, 2);
        assert_eq!(state.scales.of(SurfaceTarget::Window), Scale::whole(2));
        let exact = Scale::from_120ths(150);
        state.told_scale(SurfaceTarget::Window, |told| told.exact = Some(exact));
        state.told_whole_scale(SurfaceTarget::Window, 3);
        assert_eq!(state.scales.of(SurfaceTarget::Window), exact);
        assert_eq!(state.scales.of(popup), exact);
        state.told_whole_scale(popup, 1);
        assert_eq!(state.scales.of(popup), Scale::ONE);
        state.scales.forget(popup);
        assert_eq!(state.scales.of(popup), exact);
        // One for each time that something was drawn at another scale.
        let told = state.events.iter();
        let told = told.filter(|event| matches!(event, InputEvent::ScaleChanged(_)));
        assert_eq!(told.count(), 3);
    }
}
