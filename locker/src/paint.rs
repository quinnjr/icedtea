//! The plain look: a field with a dot for each character, whose colour says how it stands. It needs
//! no font, picture or theme, and so nothing that could keep the user from their session.

use crate::flow::{Flow, Notice};

pub const WIDTH: i32 = 320;
pub const HEIGHT: i32 = 48;

/// What is behind it, as 0xRRGGBB.
pub const BACKGROUND: u32 = 0x1a_1a_1a;
const INSIDE: u32 = 0x11_11_11;
const DOT: u32 = 0xf2_f2_f2;
const CAPS_LOCK: u32 = 0xf5_c2_4a;

const RADIUS: f32 = 8.0;
const BORDER: f32 = 2.0;
const DOT_RADIUS: f32 = 4.0;
const DOT_STEP: f32 = 14.0;
const MARGIN: f32 = 20.0;
/// As many as fit in front of the mark for Caps Lock.
const MOST_DOTS: usize = 18;

/// The colour of the field's border.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tone {
    /// Nobody is there.
    Idle,
    Ready,
    Busy,
    /// PAM has a question of its own.
    Asked,
    Wrong,
    /// It could not be checked, or not even asked.
    Failed,
}

impl Tone {
    fn color(self) -> u32 {
        match self {
            Self::Idle => 0x44_44_44,
            Self::Ready => 0x4c_9b_e8,
            Self::Busy => 0x80_80_80,
            Self::Asked => 0xa9_7b_e8,
            Self::Wrong => 0xe5_53_53,
            Self::Failed => 0xe8_9b_3c,
        }
    }
}

/// All that a picture depends on. How many characters there are is nobody's business, so it cannot
/// be printed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct View {
    dots: usize,
    tone: Tone,
    is_caps_lock_on: bool,
}

impl View {
    pub fn of(flow: &Flow, is_caps_lock_on: bool) -> Self {
        let tone = match flow.notice() {
            _ if !flow.is_awake() => Tone::Idle,
            _ if flow.prompt().is_some() => Tone::Asked,
            _ if flow.is_busy() => Tone::Busy,
            Some(Notice::Wrong | Notice::Full) => Tone::Wrong,
            Some(Notice::Failed | Notice::Barred | Notice::Stuck) => Tone::Failed,
            Some(Notice::TypeIt | Notice::TypeAgain) | None => Tone::Ready,
        };
        Self {
            dots: flow.dots().min(MOST_DOTS),
            tone,
            is_caps_lock_on: is_caps_lock_on && flow.is_awake(),
        }
    }

    /// Its pixels, as wl_shm's `argb8888` has them.
    pub fn paint(self) -> Vec<u8> {
        let (width, height) = (WIDTH as f32, HEIGHT as f32);
        let mut pixels = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
                let edge = distance_to_box(x, y, width, height);
                let mut color = blend([0.0; 4], self.tone.color(), -edge);
                color = blend(color, INSIDE, -edge - BORDER);
                for dot in 0..self.dots {
                    let across = x - MARGIN - dot as f32 * DOT_STEP;
                    let far = across.hypot(y - height / 2.0);
                    color = blend(color, DOT, DOT_RADIUS - far);
                }
                if self.is_caps_lock_on {
                    // An arrow that points up.
                    let (across, down) = ((x - width + MARGIN).abs(), y - height / 2.0);
                    let head = (down + 8.0 - across).min(-down) * 0.7;
                    let shaft = (2.5 - across).min(down + 1.0).min(8.0 - down);
                    color = blend(color, CAPS_LOCK, head.max(shaft));
                }
                pixels.extend(color.map(|part| (part * 255.0).round() as u8));
            }
        }
        pixels
    }
}

/// How far a point is outside the field.
fn distance_to_box(x: f32, y: f32, width: f32, height: f32) -> f32 {
    let across = (x - width / 2.0).abs() - width / 2.0 + RADIUS;
    let down = (y - height / 2.0).abs() - height / 2.0 + RADIUS;
    across.max(0.0).hypot(down.max(0.0)) + across.max(down).min(0.0) - RADIUS
}

/// Put `color` on `below`, for a point that is so many pixels inside of what has it. Both are
/// blue, green, red and alpha, multiplied by that.
fn blend(below: [f32; 4], color: u32, inside: f32) -> [f32; 4] {
    let cover = (inside + 0.5).clamp(0.0, 1.0);
    let [blue, green, red, _] = color.to_le_bytes().map(|part| f32::from(part) / 255.0);
    let above = [blue, green, red, 1.0];
    std::array::from_fn(|part| above[part] * cover + below[part] * (1.0 - cover))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(dots: usize, tone: Tone, is_caps_lock_on: bool) -> View {
        View {
            dots,
            tone,
            is_caps_lock_on,
        }
    }

    fn at(pixels: &[u8], x: i32, y: i32) -> u32 {
        let start = ((y * WIDTH + x) * 4) as usize;
        u32::from_le_bytes(pixels[start..start + 4].try_into().expect("a pixel"))
    }

    #[test]
    fn each_character_has_a_dot_as_long_as_there_is_room() {
        let empty = view(0, Tone::Ready, false).paint();
        assert_eq!(empty.len(), (WIDTH * HEIGHT * 4) as usize);
        assert_eq!(at(&empty, 0, 0), 0, "round corners");
        assert_eq!(at(&empty, WIDTH / 2, 0), 0xff00_0000 | Tone::Ready.color());
        for dots in 0..=MOST_DOTS {
            let pixels = view(dots, Tone::Ready, false).paint();
            let is_dot = |dot: &i32| at(&pixels, 20 + dot * 14, HEIGHT / 2) == 0xff00_0000 | DOT;
            assert_eq!((0..MOST_DOTS as i32 + 1).filter(is_dot).count(), dots);
        }
    }

    #[test]
    fn whatever_the_user_has_to_know_looks_different() {
        let mut seen = Vec::new();
        for tone in [
            Tone::Idle,
            Tone::Ready,
            Tone::Busy,
            Tone::Asked,
            Tone::Wrong,
            Tone::Failed,
        ] {
            for is_caps_lock_on in [false, true] {
                let pixels = view(3, tone, is_caps_lock_on).paint();
                assert!(!seen.contains(&pixels), "{tone:?}");
                seen.push(pixels);
            }
        }
    }
}
