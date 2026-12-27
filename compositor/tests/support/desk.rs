//! A real pointer on a real compositor, and windows to take with it.

use icedtea_compositor::dbus::DbCommand;
use icedtea_contract::{Rectangle, WindowId, WindowInfo};
use icedtea_harness::{Compositor, TestClient, VirtualPointerClient};

pub const LEFT: u32 = 0x110;

pub struct Desk {
    pub pointer: VirtualPointerClient,
    pub comp: Compositor,
    pub size: (i32, i32),
}

impl Desk {
    pub fn new() -> Self {
        let comp = Compositor::spawn();
        Desk {
            pointer: VirtualPointerClient::spawn(&comp.socket),
            size: comp.output_size(),
            comp,
        }
    }

    pub fn go(&mut self, (x, y): (i32, i32)) {
        let (width, height) = (self.size.0 as u32, self.size.1 as u32);
        self.pointer
            .motion_absolute(f64::from(x), f64::from(y), width, height);
        self.settle();
    }

    pub fn button(&mut self, button: u32, is_down: bool) {
        self.pointer.button(button, is_down);
        self.settle();
    }

    pub fn settle(&mut self) {
        self.pointer.frame();
        self.pointer.pump();
        self.comp.settle();
    }

    /// Press the left button there, go on by `by`, and let go.
    pub fn drag(&mut self, at: (i32, i32), by: (i32, i32)) {
        self.go(at);
        self.button(LEFT, true);
        self.go((at.0 + by.0, at.1 + by.1));
        self.button(LEFT, false);
    }

    pub fn window(&self, app_id: &str) -> WindowInfo {
        let windows = self.comp.snapshot().windows;
        let mut windows = windows.into_iter().filter(|w| w.app_id == app_id);
        windows.next().expect("no such window")
    }

    pub fn frame(&self, app_id: &str) -> Rectangle {
        self.window(app_id).geometry
    }

    pub fn id(&self, app_id: &str) -> WindowId {
        self.window(app_id).id
    }

    pub fn send(&mut self, command: DbCommand) {
        self.comp.send(command);
        self.comp.settle();
    }

    /// Have the top left corner of the window be there, by its title bar.
    pub fn place(&mut self, app_id: &str, (x, y): (i32, i32)) {
        let at = self.frame(app_id);
        self.drag((at.x + 100, at.y + 10), (x - at.x, y - at.y));
        let now = self.frame(app_id);
        assert_eq!((now.x, now.y), (x, y), "it is placed");
    }

    pub fn map(&mut self, app_id: &str) -> TestClient {
        let window = TestClient::map_decorated_toplevel(&self.comp.socket, app_id, app_id);
        self.comp.settle();
        window
    }
}

pub fn rectangle(x: i32, y: i32, width: i32, height: i32) -> Rectangle {
    Rectangle {
        x,
        y,
        width,
        height,
    }
}

/// The middle of each side, just outside, and then the corners.
pub fn spots(at: Rectangle) -> [((i32, i32), &'static str); 8] {
    let (right, bottom) = (at.x + at.width, at.y + at.height);
    let (across, down) = (at.x + at.width / 2, at.y + at.height / 2);
    [
        ((across, at.y - 1), "NResize"),
        ((across, bottom), "SResize"),
        ((at.x - 1, down), "WResize"),
        ((right, down), "EResize"),
        ((at.x - 3, at.y - 3), "NwResize"),
        ((right + 2, at.y - 3), "NeResize"),
        ((at.x - 3, bottom + 2), "SwResize"),
        ((right + 2, bottom + 2), "SeResize"),
    ]
}
