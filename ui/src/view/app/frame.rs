//! One frame of a surface: its styles, its layout and its picture.
//!
//! The window's loop and the offscreen one both go through here, so that a test without a
//! compositor sees what is on a screen.

use super::*;
use crate::css::computed::ComputedStyle;
use crate::damage::{Damage, Lacks};
use crate::layout::{Rect, is_viewport_chrome};
use crate::scale::with_painting;
use crate::shm::{Memory, POOL_INITIAL_BUFFERS, POOL_MAX_BUFFERS, Slot, SlotPool};
use crate::view::render::{Restyled, drawn, has_effect, paint_tree_part, restyle_changed};
use crate::window::node_addr;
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
    /// The time that the frame is of. The clock is on by the time that it is painted.
    pub now: Duration,
}

impl<Msg> Runtime<Msg> {
    /// Have all of it painted at `scale`, without a window that has one for each surface.
    pub(super) fn set_scale(&mut self, scale: Scale) {
        self.shown.set_scale(scale);
        for popup in &mut self.popups {
            popup.shown.set_scale(scale);
        }
    }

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
    /// In pixels of its own, as it is laid out.
    size: (u32, u32),
    /// How many pixels of the buffer there are to one of those.
    scale: Scale,
    /// Where every node is, to tell whether a frame moved any.
    geometry: Vec<Option<crate::layout::Allocation>>,
    /// As [`FramePump::settle`] is for all of them.
    pub owed: bool,
    /// What is another than on the picture, in pixels of that.
    pub damage: Damage,
    /// Something has moved by itself since then, and that is not in `damage` yet.
    pub moving_since: Option<Duration>,
    /// Where what moves by itself was drawn last.
    moving: Damage,
    /// How many images had come late when all was painted.
    images: u64,
    /// The picture, of a surface that no window has.
    picture: Option<Surface>,
    /// What a compositor would have of that, to check it.
    screen: Option<Screen>,
}

/// The buffers of a window that is only made up, and the compositor that holds them.
struct Screen {
    slots: SlotPool,
    buffers: Vec<Memory>,
    lacks: Lacks,
    /// The one that is shown.
    last: Option<usize>,
}

impl Screen {
    fn new(size: (u32, u32)) -> Screen {
        let buffers = (0..POOL_INITIAL_BUFFERS).map(|_| buffer(size)).collect();
        Screen {
            slots: SlotPool::new(POOL_INITIAL_BUFFERS, POOL_MAX_BUFFERS),
            buffers,
            lacks: Lacks::default(),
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
    /// Have it painted at `scale` from now on.
    pub(super) fn set_scale(&mut self, scale: Scale) {
        if self.scale != scale {
            (self.scale, self.damage) = (scale, Damage::All);
            // Where it was, in the pixels of the old picture.
            self.moving = Damage::default();
        }
    }

    pub(super) fn scale(&self) -> Scale {
        self.scale
    }

    /// The size of its picture.
    pub(super) fn picture_size(&self) -> (u32, u32) {
        self.scale.buffer_size(self.size)
    }

    /// Whether an image has come since all was painted, which may be on more than what has it now.
    pub(super) fn is_late(&self, images: &ImageCache) -> bool {
        self.images != images.late()
    }

    /// Have all painted again if it [is late](Self::is_late).
    pub(super) fn heed_late(&mut self, images: &ImageCache) {
        if self.is_late(images) {
            self.damage = Damage::All;
        }
    }

    /// It was laid out. If that moved anything, its controllers have yet to see that, and it has
    /// to be painted.
    fn laid_out(&mut self, root: &Node, layout: &LayoutTree) {
        let geometry = geometry(root, layout);
        if geometry != self.geometry {
            self.geometry = geometry;
            // The next may lay out something else by what this one has moved. No test has a view
            // that needs a third in a row: this is for one that does.
            (self.owed, self.damage) = (true, Damage::All);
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

fn all_nodes(root: &Node) -> impl Iterator<Item = Node> {
    std::iter::once(root.clone()).chain(root.descendants())
}

/// Where every node of the tree of `root` is.
fn geometry(root: &Node, layout: &LayoutTree) -> Vec<Option<crate::layout::Allocation>> {
    all_nodes(root)
        .map(|node| layout.allocation(&node))
        .collect()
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
        let moving_since = shown.moving_since.take();
        if !(is_new || is_owed || is_forced) {
            if moving_since.is_some() {
                self.damage_moved(&Restyled::default(), look, moving_since);
                self.keep_moving(look);
            }
            return Ok(());
        }
        shown.size = size;
        let restyled = self.restyle(look);
        let is_old = is_told || restyled.is_layout_old;
        if is_old || restyled.is_other || is_forced {
            self.shown.damage = Damage::All;
        }
        self.damage_moved(&restyled, look, moving_since);
        // What the last layout did to the nodes is no reason for one more after this.
        self.shown.owed = is_new && is_old;
        if is_old || is_owed || is_forced {
            self.compute(look, size)?;
            self.shown.laid_out(self.root, self.layout);
        }
        // Only now is each where it is painted.
        self.keep_moving(look);
        // What the layout itself did to the nodes, as of a scrollbar, is in it. Without it the
        // picture is the same, and only the next look at it is for nothing.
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
        restyle_changed(
            self.root,
            sheet,
            env,
            self.styles,
            Some(&mut *self.layout),
            self.anims,
            look.now,
        )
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

    /// What was `restyled`, and what has moved by itself `since` then, is painted anew: where it
    /// was drawn, and where it is.
    fn damage_moved(&mut self, restyled: &Restyled, look: &mut Look<'_>, since: Option<Duration>) {
        // Asked of all before any is sampled, as `drawn` does with what a node is in: that forgets
        // what is over.
        let has_moved =
            |node: &Node| since.is_some_and(|since| self.anims.has_moved(node, since, look.now));
        let moved: Vec<Node> = all_nodes(self.root).filter(has_moved).collect();
        if moved.is_empty() && restyled.nodes.is_empty() {
            return;
        }
        let mut damage = self.shown.moving.clone();
        let restyled = restyled.nodes.iter();
        let restyled = restyled.map(|(node, old)| (node, old.as_deref()));
        for (node, old) in restyled.chain(moved.iter().map(|node| (node, None))) {
            if damage == Damage::All || self.shown.damage == Damage::All {
                break;
            }
            damage.add(&self.drawn(node, old, look));
        }
        self.shown.damage.add(&damage);
    }

    /// Keep where all that moves by itself is drawn now, for when it is somewhere else.
    fn keep_moving(&mut self, look: &mut Look<'_>) {
        let mut moving = Damage::default();
        for node in all_nodes(self.root) {
            let state = self.anims.get(&node);
            if state.is_some_and(|state| state.is_active(look.now)) {
                moving.add(&self.drawn(&node, None, look));
            }
        }
        self.shown.moving = moving;
    }

    /// Where `node` is drawn, and was with the style `old`. That is anywhere if it is not painted
    /// as it is where it is, or something that it is in is not.
    fn drawn(&mut self, node: &Node, old: Option<&ComputedStyle>, look: &mut Look<'_>) -> Damage {
        let scale = self.shown.scale;
        // What it is in, from the inside out, and which of these clip it to what.
        let (mut around, mut clips) = (Vec::new(), Vec::new());
        let mut at = Some(node.clone());
        let mut inner: Option<Node> = None;
        while let Some(it) = at {
            let overrides = self.anims.sample(&it, look.now);
            let style = self.styles.get(&node_addr(&it));
            if style.is_some_and(|style| has_effect(&style.with_overrides(&overrides))) {
                return Damage::All;
            }
            // The bars of a scroller are over what it clips.
            let is_clipped = inner.is_some_and(|inner| !is_viewport_chrome(&inner));
            if let Some(view) = self.layout.viewport_clip(&it).filter(|_| is_clipped) {
                clips.push((around.len(), view));
            }
            around.push(self.layout.allocation(&it));
            // It is painted over all, whatever it is in.
            if self.layout.is_layer(&it) {
                break;
            }
            at = it.parent();
            inner = Some(it);
        }
        if old.is_some_and(has_effect) {
            return Damage::All;
        }
        // As painting clips it: the edge of a border is not where its share of the pixels ends.
        let clips = clips.into_iter().map(|(index, view)| {
            let boxes = around[index..].iter().rev().copied().flatten();
            crate::scale::inside_all(scale, boxes, view)
        });
        let clip = clips.reduce(|clip, view| clip.intersection(&view));
        let mut damage = Damage::default();
        let Some(alloc) = self.layout.allocation(node) else {
            return damage;
        };
        let lengths = look.env.base_length_ctx();
        let overrides = self.anims.sample(node, look.now);
        let style = self.styles.get(&node_addr(node));
        let Some(style) = style.map(|style| style.with_overrides(&overrides)) else {
            return damage;
        };
        // One with another font is laid out again, and then everything is painted.
        let content = ink(self.instances, node, alloc.content_box, &style, look.fonts);
        for style in std::iter::once(&*style).chain(old) {
            let rect = drawn(style, &alloc, content, &lengths, scale);
            let rect = clip.map_or(rect, |clip| clip.intersection(&rect));
            damage.add_rect(rect, self.shown.picture_size());
        }
        damage
    }

    /// Paint what `damage` has of the surface, as it is at `now`. The rest is there.
    pub(super) fn paint(
        &mut self,
        look: &mut Look<'_>,
        images: &mut ImageCache,
        now: Duration,
        surface: &mut Surface,
        damage: &Damage,
    ) {
        match damage {
            Damage::All => {
                self.shown.images = images.late();
                surface
                    .canvas()
                    .clear(skia_rs_safe::core::Color::TRANSPARENT);
                self.paint_over(look, images, now, surface, (0.0, 0.0));
            }
            Damage::Parts(parts) => {
                let width = i32::try_from(self.shown.picture_size().0).unwrap_or(i32::MAX);
                for part in parts {
                    for y in part.top..part.bottom {
                        surface.pixels_mut()[part.row(y, width)].fill(0);
                    }
                    self.paint_part(look, images, now, surface, (0.0, 0.0), Some(part.to_rect()));
                }
            }
        }
        if self.shown.is_late(images) {
            (self.shown.damage, self.shown.owed) = (Damage::All, true);
        }
    }

    /// Paint it over what is on `surface`, with its top left corner at `origin`, which is not in
    /// pixels of the picture but in its own.
    pub(super) fn paint_over(
        &mut self,
        look: &mut Look<'_>,
        images: &mut ImageCache,
        now: Duration,
        surface: &mut Surface,
        origin: (f32, f32),
    ) {
        self.paint_part(look, images, now, surface, origin, None);
    }

    fn paint_part(
        &mut self,
        look: &mut Look<'_>,
        images: &mut ImageCache,
        now: Duration,
        surface: &mut Surface,
        origin: (f32, f32),
        part: Option<Rect>,
    ) {
        let mut cx = PaintCx {
            env: &look.env,
            colors: &look.sheet.colors,
            fonts: &mut *look.fonts,
            images,
            icons: &mut *look.icons,
            text: None,
        };
        PAINTS.with(|n| n.set(n.get() + 1));
        PIXELS.with(|n| n.set(n.get() + pixels(part, self.shown.picture_size())));
        let mut painter = ControllerPainter {
            instances: &mut *self.instances,
        };
        let mut canvas = surface.canvas();
        if let Some(part) = part {
            let within = skia_rs_safe::canvas::ClipOp::Intersect;
            canvas.clip_rect(&part.to_skia(), within, false);
        }
        let scale = self.shown.scale;
        // Another surface may have had another.
        cx.icons.set_exact_scale(scale.as_120ths());
        with_painting(scale, || {
            crate::scale::scale_canvas(&mut canvas);
            paint_tree_part(
                &mut canvas,
                self.root,
                self.styles,
                self.layout,
                self.anims,
                now,
                origin,
                &mut cx,
                &mut painter,
                part,
            )
        });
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
        let size = self.shown.picture_size();
        let mut picture = match self.shown.picture.take() {
            Some(picture) if is_of(&picture, size) => picture,
            _ => {
                self.shown.damage = Damage::All;
                self.shown.screen = (look.painting == Painting::Check).then(|| Screen::new(size));
                new_picture(size).ok_or(SurfaceError::Render("offscreen raster surface"))?
            }
        };
        self.shown.heed_late(images);
        let mut screen = self.shown.screen.take();
        if let Some(screen) = screen.as_mut().filter(|_| !holds) {
            screen.release();
        }
        if !self.shown.damage.is_empty() {
            let mut damage = Damage::default();
            let slot = screen.as_mut().map(|screen| screen.slots.acquire());
            // None is free: this frame is skipped.
            if slot != Some(None) {
                damage = std::mem::take(&mut self.shown.damage);
                self.paint(look, images, now, &mut picture, &damage);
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
                let written = memory.upload_lacking(&picture, &damage, &mut screen.lacks, index);
                written.map_err(SurfaceError::Shm)?;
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
        for node in all_nodes(self.root) {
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
        for ((is, want), node) in is.iter().zip(&want).zip(all_nodes(self.root)) {
            assert_eq!(is, want, "where {node:?} is");
        }
        assert_eq!(
            displayed(self.layout),
            displayed(&layout),
            "what is displayed"
        );

        if !self.shown.damage.is_empty() {
            return Ok(());
        }
        let mut want = new_picture(self.shown.picture_size()).expect("as large as the other");
        self.paint(look, images, now, &mut want, &Damage::All);
        // This has found an image, and a frame with it is owed now.
        if self.shown.is_late(images) {
            return Ok(());
        }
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
        let width = self.shown.picture_size().0 as usize;
        let at = |index: usize| (index % width, index / width);
        let (x, y) = at(*first);
        #[allow(clippy::cast_precision_loss, reason = "a pixel of a surface")]
        let point = {
            let scale = self.shown.scale.factor();
            ((x as f32 + 0.5) / scale, (y as f32 + 0.5) / scale)
        };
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

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a part is of whole pixels of the surface"
)]
fn pixels(part: Option<Rect>, size: (u32, u32)) -> usize {
    let all = size.0 as usize * size.1 as usize;
    part.map_or(all, |part| (part.width * part.height) as usize)
}

thread_local! {
    /// How many times a surface has been painted.
    pub(super) static PAINTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many pixels those had.
    pub(super) static PIXELS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[allow(
    clippy::cast_precision_loss,
    reason = "a surface is never 2^24 px on a side"
)]
fn room(size: (u32, u32)) -> (Option<f32>, Option<f32>) {
    (Some(size.0 as f32), Some(size.1 as f32))
}
