//! The one colour type icons are recoloured with.

use skia_rs_safe::core::Color;

/// An unpremultiplied sRGB colour with components in `0..=1`.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Rgba {
    /// Red.
    pub r: f32,
    /// Green.
    pub g: f32,
    /// Blue.
    pub b: f32,
    /// Alpha.
    pub a: f32,
}

impl Rgba {
    /// Fully transparent black.
    pub const TRANSPARENT: Rgba = Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };

    /// Convert to skia's packed `0xAARRGGBB`, rounding each channel to the
    /// nearest byte. Round-to-nearest is load-bearing: the offscreen pixel
    /// gate compares bytes against the theme's declared hex.
    #[must_use]
    pub fn to_color32(self) -> Color {
        fn byte(value: f32) -> u8 {
            if value.is_nan() {
                return 0;
            }
            (value.clamp(0.0, 1.0) * 255.0).round() as u8
        }
        Color::from_argb(byte(self.a), byte(self.r), byte(self.g), byte(self.b))
    }

    /// Convert from skia's packed `0xAARRGGBB`.
    #[must_use]
    pub fn from_color32(color: Color) -> Rgba {
        Rgba {
            r: f32::from(color.red()) / 255.0,
            g: f32::from(color.green()) / 255.0,
            b: f32::from(color.blue()) / 255.0,
            a: f32::from(color.alpha()) / 255.0,
        }
    }

    /// Clamp every channel into `0..=1`, mapping NaN to `0`.
    #[must_use]
    pub fn clamped(self) -> Rgba {
        fn unit(value: f32) -> f32 {
            if value.is_nan() {
                0.0
            } else {
                value.clamp(0.0, 1.0)
            }
        }
        Rgba {
            r: unit(self.r),
            g: unit(self.g),
            b: unit(self.b),
            a: unit(self.a),
        }
    }

    /// Premultiplied `[r, g, b, a]` -- the space GTK interpolates colours in.
    #[must_use]
    pub fn premultiplied(self) -> [f32; 4] {
        [self.r * self.a, self.g * self.a, self.b * self.a, self.a]
    }

    /// Inverse of [`Rgba::premultiplied`].
    #[must_use]
    pub fn from_premultiplied(components: [f32; 4]) -> Rgba {
        let a = components[3];
        if a <= 0.0 {
            return Rgba::TRANSPARENT;
        }
        Rgba {
            r: components[0] / a,
            g: components[1] / a,
            b: components[2] / a,
            a,
        }
    }

    /// How well this colour shows on an opaque `background`, from 1 (not at
    /// all) to 21: WCAG's contrast ratio, of what its alpha leaves of it there.
    #[must_use]
    pub fn contrast_on(self, background: Rgba) -> f32 {
        fn luminance(channels: [f32; 3]) -> f32 {
            let [r, g, b] = channels.map(|c| {
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            });
            0.2126 * r + 0.7152 * g + 0.0722 * b
        }
        let (own, on) = (self.clamped(), background.clamped());
        let over = |own_c: f32, on_c: f32| own_c * own.a + on_c * (1.0 - own.a);
        let there = luminance([over(own.r, on.r), over(own.g, on.g), over(own.b, on.b)]);
        let behind = luminance([on.r, on.g, on.b]);
        (there.max(behind) + 0.05) / (there.min(behind) + 0.05)
    }
}

/// The least contrast a graphic has with what is behind it when it has to be
/// recognized (WCAG 2.2, 1.4.11).
pub const GRAPHIC_CONTRAST: f32 = 3.0;

#[cfg(test)]
mod tests {
    use super::Rgba;

    // Mutation check: leave out the alpha, or the gamma.
    #[test]
    fn contrast_is_what_wcag_says() {
        let grey = |v: f32, a: f32| Rgba {
            r: v,
            g: v,
            b: v,
            a,
        };
        let near = |ratio: f32, wanted: f32| assert!((ratio - wanted).abs() < 0.02, "{ratio}");
        near(grey(0.0, 1.0).contrast_on(grey(1.0, 1.0)), 21.0);
        near(grey(1.0, 1.0).contrast_on(grey(0.0, 1.0)), 21.0);
        near(grey(0.5, 0.0).contrast_on(grey(1.0, 1.0)), 1.0);
        // #767676 on white is the lightest grey with 4.5.
        let light = grey(f32::from(0x76_u8) / 255.0, 1.0);
        near(light.contrast_on(grey(1.0, 1.0)), 4.54);
        near(
            grey(0.0, 0.5).contrast_on(grey(1.0, 1.0)),
            grey(0.5, 1.0).contrast_on(grey(1.0, 1.0)),
        );
    }
}
