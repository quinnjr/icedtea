//! One frame of a surface: its styles, its layout and its picture.
//!
//! The window's loop and the offscreen one both go through here, so that a test without a
//! compositor sees what is on a screen.

use super::*;
use crate::shm::{Memory, POOL_INITIAL_BUFFERS, POOL_MAX_BUFFERS, Slot, SlotPool};
use crate::view::render::{Restyled, restyle_changed};
use skia_rs_safe::canvas::Surface;

/// How much of a frame is made anew.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Painting {
    /// What may be another than it was.
    #[default]
    Changes,
    /// All of it, each time: to see whether something is wrong with the above.
    All,
    /// What may be another, and then all of it, to compare. Panics if they differ.
    Check,
}

impl Painting {
    /// As `ICEDTEA_PAINT` says: `all`, `check`, or anything else for the usual.
    #[must_use]
    pub fn from_env() -> Painting {
        match std::env::var("ICEDTEA_PAINT").as_deref() {
            Ok("all") => Painting::All,
            Ok("check") => Painting::Check,
            _ => Painting::Changes,
        }
    }
}

/// The retained tree of a surface, and what is known of its last frame.
pub(super) struct Tree<'a, Msg> {
    pub root: &'a Node,
    pub instances: &'a mut Vec<Instance<Msg>>,
    pub containers: &'a HashMap<NodeAddr, Container>,
    pub styles: &'a mut StyleMap,
    pub anims: &'a mut Animations,
    pub layout: &'a mut LayoutTree,
    pub shown: &'a mut Shown,
}

/// What a tree is styled, measured and painted with.
pub(super) struct Look<'a> {
    pub painting: Painting,
    pub sheet: &'a CompiledSheet,
    pub env: ResolveEnv,
    pub fonts: &'a mut FontDatabase,
    pub icons: &'a mut IconTheme,
    pub clock: &'a Rc<dyn Clock>,
}

impl<Msg> Runtime<Msg> {
    /// The window's tree.
    pub(super) fn tree(&mut self) -> Tree<'_, Msg> {
        self.tree_and_images().0
    }

    pub(super) fn tree_and_images(&mut self) -> (Tree<'_, Msg>, &mut ImageCache) {
        let tree = Tree {
            root: &self.root,
            instances: &mut self.instances,
            containers: &self.containers,
            styles: &mut self.styles,
            anims: &mut self.anims,
            layout: &mut self.layout,
            shown: &mut self.shown,
        };
        (tree, &mut self.images)
    }
}

impl<Msg> PopupSurface<Msg> {
    pub(super) fn tree(&mut self) -> Tree<'_, Msg> {
        Tree {
            root: &self.root,
            instances: &mut self.instances,
            containers: &self.containers,
            styles: &mut self.styles,
            anims: &mut self.anims,
            layout: &mut self.layout,
            shown: &mut self.shown,
        }
    }
}

/// What a surface shows, to tell whether it has to be laid out and painted again.
///
/// The bar need not be painted for what happens in its popup, nor the popup for
/// the clock, and neither for a message that changes nothing they show.
#[derive(Default)]
pub(super) struct Shown {
    version: (u64, u64, u64),
    size: (u32, u32),
    /// Where every node is, to tell whether a frame moved any.
    geometry: Vec<Option<crate::layout::Allocation>>,
    /// As [`FramePump::settle`] is for all of them.
    pub owed: bool,
    /// It was laid out since it was painted.
    pub unpainted: bool,
    /// The picture, of a surface that no window has.
    picture: Option<Surface>,
    /// What a compositor would have of that, to check it.
    screen: Option<Screen>,
}

/// The buffers of a window that is only made up, and the compositor that holds them.
struct Screen {
    slots: SlotPool,
    buffers: Vec<Memory>,
    /// The one that is shown.
    last: Option<usize>,
}

impl Screen {
    fn new(size: (u32, u32)) -> Screen {
        let buffers = (0..POOL_INITIAL_BUFFERS).map(|_| buffer(size)).collect();
        Screen {
            slots: SlotPool::new(POOL_INITIAL_BUFFERS, POOL_MAX_BUFFERS),
            buffers,
            last: None,
        }
    }

    /// Give back all but the one that is shown.
    fn release(&mut self) {
        for index in 0..self.slots.len() {
            if self.last != Some(index) {
                self.slots.release(index);
            }
        }
    }
}

fn buffer(size: (u32, u32)) -> Memory {
    let side = |side: u32| i32::try_from(side.max(1)).expect("a side of a picture");
    Memory::new(side(size.0), side(size.1)).expect("memory for a buffer")
}

impl Shown {
    /// It was laid out. If that moved anything, its controllers have yet to see that, and it has
    /// to be painted.
    fn laid_out(&mut self, root: &Node, layout: &LayoutTree) {
        let geometry = geometry(root, layout);
        if geometry != self.geometry {
            self.geometry = geometry;
            (self.owed, self.unpainted) = (true, true);
        }
    }
}

/// Lay the tree of `root` out on a surface of `size` px, by `styles`, into `layout`.
fn lay_out_by<Msg: Clone + 'static>(
    root: &Node,
    instances: &mut Vec<Instance<Msg>>,
    containers: &HashMap<NodeAddr, Container>,
    styles: &StyleMap,
    layout: &mut LayoutTree,
    look: &mut Look<'_>,
    size: (u32, u32),
) -> Result<(), LayoutError> {
    let mut measure = ControllerMeasure {
        instances,
        sheet: look.sheet,
        fonts: &mut *look.fonts,
        icons: &mut *look.icons,
        clock: look.clock,
        env: &look.env,
    };
    layout_tree(
        root,
        styles,
        containers,
        layout,
        &look.env,
        room(size),
        &mut measure,
    )
}

/// Where every node of the tree of `root` is.
fn geometry(root: &Node, layout: &LayoutTree) -> Vec<Option<crate::layout::Allocation>> {
    let nodes = root.descendants();
    nodes.map(|node| layout.allocation(&node)).collect()
}

impl<Msg: Clone + 'static> Tree<'_, Msg> {
    /// Bring the styles and the layout up to date for a surface of `size`, if the tree is another
    /// than at the last frame, or for a `reason` that it does not show.
    ///
    /// A frame that was only owed is not painted if it is like the last one.
    pub(super) fn lay_out(
        &mut self,
        look: &mut Look<'_>,
        size: (u32, u32),
        reason: bool,
    ) -> Result<(), LayoutError> {
        let (tree, generation, looks) = self.root.version();
        let shown = &mut *self.shown;
        let is_forced = look.painting == Painting::All;
        let is_told = reason || (shown.version.0, shown.version.2) != (tree, looks);
        let is_told = is_told || shown.size != size;
        let is_owed = std::mem::take(&mut shown.owed);
        let is_new = is_told || shown.version.1 != generation;
        if !(is_new || is_owed || is_forced) {
            return Ok(());
        }
        shown.size = size;
        let restyled = self.restyle(look);
        let is_old = is_told || restyled.is_layout_old;
        let is_other = is_told || restyled.is_other || !restyled.nodes.is_empty();
        self.shown.unpainted |= is_other || is_forced;
        // What the last layout did to the nodes is no reason for one more after this.
        self.shown.owed = is_new && is_old;
        if is_old || is_owed || is_forced {
            self.compute(look, size)?;
            self.shown.laid_out(self.root, self.layout);
        }
        // What the layout itself did to the nodes, as of a scrollbar, is in it.
        self.shown.version = self.root.version();
        Ok(())
    }

    /// Restyle the nodes, then lay them out against `size`, whether that was done or not.
    pub(super) fn lay_out_all(
        &mut self,
        look: &mut Look<'_>,
        size: (u32, u32),
    ) -> Result<(), LayoutError> {
        self.restyle(look);
        self.compute(look, size)
    }

    fn restyle(&mut self, look: &mut Look<'_>) -> Restyled {
        let (sheet, env) = (look.sheet, &look.env);
        if look.painting == Painting::All {
            self.anims.forget();
        }
        if self.anims.restyles_all(self.root, sheet, env, self.styles) {
            self.layout.drop_styles();
        }
        let now = look.clock.now();
        restyle_changed(self.root, sheet, env, self.styles, self.anims, now)
    }

    fn compute(&mut self, look: &mut Look<'_>, size: (u32, u32)) -> Result<(), LayoutError> {
        lay_out_by(
            self.root,
            self.instances,
            self.containers,
            self.styles,
            self.layout,
            look,
            size,
        )
    }

    /// Paint the surface, as it is at `now`.
    pub(super) fn paint(
        &mut self,
        look: &mut Look<'_>,
        images: &mut ImageCache,
        now: Duration,
        surface: &mut Surface,
    ) {
        surface
            .canvas()
            .clear(skia_rs_safe::core::Color::TRANSPARENT);
        self.paint_over(look, images, now, surface, (0.0, 0.0));
    }

    /// Paint it over what is on `surface`, with its top left corner at `origin`.
    pub(super) fn paint_over(
        &mut self,
        look: &mut Look<'_>,
        images: &mut ImageCache,
        now: Duration,
        surface: &mut Surface,
        origin: (f32, f32),
    ) {
        let mut cx = PaintCx {
            env: &look.env,
            colors: &look.sheet.colors,
            fonts: &mut *look.fonts,
            images,
            icons: &mut *look.icons,
            text: None,
        };
        #[cfg(test)]
        PAINTS.with(|n| n.set(n.get() + 1));
        let mut painter = ControllerPainter {
            instances: &mut *self.instances,
        };
        paint_tree(
            &mut surface.canvas(),
            self.root,
            self.styles,
            self.layout,
            self.anims,
            now,
            origin,
            &mut cx,
            &mut painter,
        );
    }

    /// Bring the picture that is kept without a window up to date, and check it if that is asked
    /// for. A compositor that `holds` its buffers gives none back meanwhile.
    pub(super) fn draw(
        &mut self,
        look: &mut Look<'_>,
        images: &mut ImageCache,
        now: Duration,
        holds: bool,
    ) -> Result<(), AppError> {
        let size = self.shown.size;
        let mut picture = match self.shown.picture.take() {
            Some(picture) if is_of(&picture, size) => picture,
            _ => {
                self.shown.unpainted = true;
                self.shown.screen = (look.painting == Painting::Check).then(|| Screen::new(size));
                new_picture(size).ok_or(SurfaceError::Render("offscreen raster surface"))?
            }
        };
        let mut screen = self.shown.screen.take();
        if let Some(screen) = screen.as_mut().filter(|_| !holds) {
            screen.release();
        }
        if self.shown.unpainted {
            let slot = screen.as_mut().map(|screen| screen.slots.acquire());
            // None is free: this frame is skipped.
            if slot != Some(None) {
                self.paint(look, images, now, &mut picture);
                self.shown.unpainted = false;
            }
            if let (Some(screen), Some(Some(slot))) = (&mut screen, slot) {
                let index = match slot {
                    Slot::Existing(index) => index,
                    Slot::New(index) => {
                        screen.buffers.push(buffer(size));
                        index
                    }
                };
                let memory = &mut screen.buffers[index];
                memory.upload(&picture).map_err(SurfaceError::Shm)?;
                screen.last = Some(index);
            }
        }
        if look.painting == Painting::Check {
            let shown = screen.as_ref().and_then(|screen| {
                let memory = &screen.buffers[screen.last?];
                Some(memory.read().expect("the memory of a buffer"))
            });
            let shown = (&picture, shown.as_deref());
            self.check(look, images, now, shown, &|| false)?;
        }
        (self.shown.picture, self.shown.screen) = (Some(picture), screen);
        Ok(())
    }

    /// The picture of a surface that no window has.
    pub(super) fn picture(&self) -> Option<&Surface> {
        self.shown.picture.as_ref()
    }

    /// Make the frame from nothing, and panic if that is another than what there is: the styles,
    /// the layout, and, once it was painted, the `picture` and the `buffer` it was copied to.
    /// Nothing of it is kept, so that what is wrong stays so.
    ///
    /// An icon can come at any time, and be in the one and not yet in the other. The next frame is
    /// for it, so `has_other_icons` is asked before a pixel counts.
    pub(super) fn check(
        &mut self,
        look: &mut Look<'_>,
        images: &mut ImageCache,
        now: Duration,
        (picture, buffer): (&Surface, Option<&[u8]>),
        has_other_icons: &dyn Fn() -> bool,
    ) -> Result<(), LayoutError> {
        // The layout has changed a node, and a frame that shows it is owed.
        if !self.anims.is_current(self.root) {
            return Ok(());
        }
        let (mut styles, mut anims) = (StyleMap::new(), Animations::new());
        restyle_tree(
            self.root,
            look.sheet,
            &look.env,
            &mut styles,
            &mut anims,
            now,
        );
        assert_eq!(styles.len(), self.styles.len(), "nodes with a style");
        for node in std::iter::once(self.root.clone()).chain(self.root.descendants()) {
            let addr = crate::view::render::node_addr(&node);
            let (is, want) = (self.styles.get(&addr), styles.get(&addr));
            for prop in crate::css::registry::longhands() {
                let of = |style: Option<&Rc<crate::css::computed::ComputedStyle>>| {
                    style.map(|style| (style.raw(prop).clone(), style.is_specified(prop)))
                };
                assert_eq!(of(is), of(want), "{prop:?} of {node:?}");
            }
        }

        let is = geometry(self.root, self.layout);
        let displayed = |layout: &LayoutTree| -> Vec<bool> {
            let nodes = self.root.descendants();
            nodes.map(|node| layout.is_displayed(&node)).collect()
        };
        let mut layout = self.layout.fresh();
        lay_out_by(
            self.root,
            self.instances,
            self.containers,
            &styles,
            &mut layout,
            look,
            self.shown.size,
        )?;
        let want = geometry(self.root, &layout);
        for ((is, want), node) in is.iter().zip(&want).zip(self.root.descendants()) {
            assert_eq!(is, want, "where {node:?} is");
        }
        assert_eq!(
            displayed(self.layout),
            displayed(&layout),
            "what is displayed"
        );

        if self.shown.unpainted {
            return Ok(());
        }
        let mut want = new_picture(self.shown.size).expect("as large as the other");
        self.paint(look, images, now, &mut want);
        if picture.pixels() != want.pixels() && has_other_icons() {
            return Ok(());
        }
        self.compare("the picture", picture.pixels(), want.pixels());
        if let Some(buffer) = buffer {
            let mut bytes = vec![0; want.pixels().len()];
            crate::shm::skia_rgba_to_shm_argb(want.pixels(), &mut bytes);
            self.compare("the buffer", buffer, &bytes);
        }
        Ok(())
    }

    /// Panic if a pixel is another.
    fn compare(&self, what: &str, is: &[u8], want: &[u8]) {
        assert_eq!(is.len(), want.len(), "the size of {what}");
        let pixels = is.as_chunks::<4>().0.iter();
        let differ = pixels.zip(want.as_chunks::<4>().0).enumerate();
        let differ: Vec<_> = differ.filter(|(_, (is, want))| is != want).collect();
        let Some((first, (is, want))) = differ.first() else {
            return;
        };
        let width = self.shown.size.0 as usize;
        let at = |index: usize| (index % width, index / width);
        let (x, y) = at(*first);
        #[allow(clippy::cast_precision_loss, reason = "a pixel of a surface")]
        let point = (x as f32 + 0.5, y as f32 + 0.5);
        let under: Vec<_> = self
            .root
            .descendants()
            .filter(|node| {
                let alloc = self.layout.allocation(node);
                alloc.is_some_and(|alloc| holds(alloc.border_box, point))
            })
            .collect();
        panic!(
            "{} pixels of {what} are another, from {:?} to {:?}: the first is {is:?} and not {want:?}, on {under:?}",
            differ.len(),
            (x, y),
            differ.last().map(|(last, _)| at(*last)),
        );
    }
}

fn holds(rect: crate::layout::Rect, (x, y): (f32, f32)) -> bool {
    rect.x <= x && x < rect.right() && rect.y <= y && y < rect.bottom()
}

fn is_of(picture: &Surface, size: (u32, u32)) -> bool {
    picture.pixels().len() == size.0.max(1) as usize * size.1.max(1) as usize * 4
}

fn new_picture(size: (u32, u32)) -> Option<Surface> {
    let side = |side: u32| i32::try_from(side.max(1)).ok();
    Surface::new_raster_n32_premul(side(size.0)?, side(size.1)?)
}

/// Bring the styles and the layout of all surfaces up to date, of the window with `size` px.
pub(super) fn lay_out_surfaces<Msg: Clone + 'static>(
    rt: &mut Runtime<Msg>,
    look: &mut Look<'_>,
    clipboard: &mut Clipboard,
    size: (u32, u32),
) -> Result<(), LayoutError> {
    let reason = std::mem::take(&mut rt.touched);
    rt.tree().lay_out(look, size, reason)?;
    if rehover(rt, look.fonts, look.icons, clipboard, look.clock) {
        // The controllers have not seen what the first one moved: that is after this frame.
        let is_owed = rt.shown.owed;
        let reason = std::mem::take(&mut rt.touched);
        rt.tree().lay_out(look, size, reason)?;
        rt.shown.owed |= is_owed;
    }
    for popup in &mut rt.popups {
        let reason = std::mem::take(&mut popup.touched);
        let size = popup.size;
        popup.tree().lay_out(look, size, reason)?;
    }
    Ok(())
}

/// A copy of `picture`, which is of `size` px.
pub(super) fn copy(picture: &Surface, size: (u32, u32)) -> Result<Surface, SurfaceError> {
    let mut copy = new_picture(size).ok_or(SurfaceError::Render("offscreen raster surface"))?;
    copy.pixels_mut().copy_from_slice(picture.pixels());
    Ok(copy)
}

#[cfg(test)]
thread_local! {
    /// How many times a surface has been painted.
    pub(super) static PAINTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[allow(
    clippy::cast_precision_loss,
    reason = "a surface is never 2^24 px on a side"
)]
fn room(size: (u32, u32)) -> (Option<f32>, Option<f32>) {
    (Some(size.0 as f32), Some(size.1 as f32))
}
