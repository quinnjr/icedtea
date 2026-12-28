//! A client that draws for a scale, in whole cells or not.

use icedtea_harness::{Compositor, TestClient};

/// The cells of a terminal, and of a window that has none.
pub const CELL: (f64, f64) = (7.5, 13.4);
pub const NO_CELL: (f64, f64) = (0.0, 0.0);

/// A terminal, as foot is one: it has whole cells, which are whole pixels at any scale, so what it
/// makes of a size is another one with each. It draws anew when it hears of a scale, from the size
/// that it has then, and as it is told a size, which it acknowledges only with that.
pub struct Terminal {
    pub client: TestClient,
    viewport: wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport,
    has: (i32, i32),
    pub scale: f64,
    cell: (f64, f64),
    heard: usize,
}

impl Terminal {
    /// One that has drawn nothing for the scale yet.
    pub fn map(comp: &Compositor, app_id: &str, cell: (f64, f64)) -> Self {
        let mut client = TestClient::map_decorated_toplevel(&comp.socket, app_id, app_id);
        client.get_fractional_scale();
        let viewport = client.get_viewport();
        client.pump();
        client.answer_later();
        let heard = client.sizes().len();
        Terminal {
            client,
            viewport,
            has: (0, 0),
            scale: 1.0,
            cell,
            heard,
        }
    }

    pub fn open(comp: &Compositor, app_id: &str, cell: (f64, f64), size: (i32, i32)) -> Self {
        let mut it = Self::map(comp, app_id, cell);
        it.scale = it.preferred();
        it.resize(size);
        it.answer(comp, true);
        it
    }

    /// Have another size, that it was not told.
    pub fn resize(&mut self, size: (i32, i32)) {
        let pixels = self.fit(size);
        self.client.draw(pixels);
    }

    /// Have this size with a buffer of any other, as one that shows a film.
    pub fn show_film(&mut self, size: (i32, i32), buffer: (i32, i32)) {
        self.has = size;
        self.viewport.set_destination(size.0, size.1);
        self.client.draw(buffer);
    }

    pub fn preferred(&self) -> f64 {
        self.client
            .preferred_scale()
            .map_or(1.0, |it| f64::from(it) / 120.0)
    }

    /// The pixels to draw for a surface of about this size, which it has with the next drawing.
    fn fit(&mut self, (width, height): (i32, i32)) -> (i32, i32) {
        let pixels = |size: i32, cell: f64| {
            let cell = (cell * self.scale).round().max(1.0);
            ((f64::from(size) * self.scale).round() / cell).floor() * cell
        };
        let (width, height) = (pixels(width, self.cell.0), pixels(height, self.cell.1));
        let logical = |pixels: f64| (pixels / self.scale).round() as i32;
        self.has = (logical(width), logical(height));
        self.viewport.set_destination(self.has.0, self.has.1);
        (width as i32, height as i32)
    }

    /// What each side has sent has reached the other, and so has the answer to it.
    pub fn catch_up(&mut self, comp: &Compositor) {
        for _ in 0..4 {
            self.client.pump();
            let _ = comp.snapshot();
        }
        self.client.pump();
    }

    /// Acknowledge what it was told, and draw nothing yet. Returns that.
    pub fn ack(&mut self) -> Option<(i32, i32)> {
        let sizes = self.client.sizes();
        let told = *sizes[self.heard..].last()?;
        self.heard = sizes.len();
        while self.client.ack_next() > 0 {}
        Some(told)
    }

    /// Draw anew what it has, or for another scale if it was told of one.
    pub fn redraw(&mut self) {
        self.scale = self.preferred();
        let has = self.has;
        self.resize(has);
    }

    /// Draw for whatever it heard until there is no more; for another scale only if it `sees` it.
    pub fn answer(&mut self, comp: &Compositor, sees: bool) {
        for round in 0.. {
            assert!(round < 20, "it goes on for ever");
            self.catch_up(comp);
            if !self.answer_once(sees) {
                return;
            }
        }
    }

    /// Draw for what it has heard, if that is anything, and do not wait for what comes of it.
    pub fn answer_once(&mut self, sees: bool) -> bool {
        let is_new = sees && self.preferred() != self.scale;
        if is_new {
            self.scale = self.preferred();
            let pixels = self.fit(self.has);
            self.client.draw(pixels);
        }
        let sizes = self.client.sizes();
        let is_told = sizes.len() > self.heard;
        if is_told {
            self.heard = sizes.len();
            let told = *sizes.last().expect("it was told one");
            let pixels = self.fit(told);
            while self.client.answer_next(pixels) > 0 {}
        }
        is_new || is_told
    }
}
