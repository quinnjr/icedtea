//! What a switch looks like on an output, at the scales people use.

use std::time::{Duration, Instant};

use icedtea_harness::{Compositor, OutputChange, OutputManagerClient, ScreencopyClient};
use icedtea_ui::css::cascade::CompiledSheet;
use icedtea_ui::shm::pixel_rgb;
use icedtea_ui::text::FontDatabase;
use icedtea_ui::view::builders::{BoxExt, box_, switch};
use icedtea_ui::view::{App, Cmd};
use icedtea_ui::widgets::Orientation;
use icedtea_ui::window::{LayerSpec, Role, SurfaceSpec, Window};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

const SIZE: (u32, u32) = (200, 60);

fn far(a: (u8, u8, u8), b: (u8, u8, u8)) -> u32 {
    let part = |a: u8, b: u8| u32::from(a.abs_diff(b));
    part(a.0, b.0) + part(a.1, b.1) + part(a.2, b.2)
}

/// One switch that is off and, beside it, one that is on: each has a track as wide as
/// two sliders, and they are not of one colour.
///
/// With `ICEDTEA_SHOTS` set, what it looks like is put there.
// Mutation check: give the switch no room beside its slider.
#[test]
fn a_switch_has_a_track_at_every_scale() {
    for (name, css) in [
        ("light", icedtea_ui::BUNDLED_ADWAITA_LIGHT),
        ("dark", icedtea_ui::BUNDLED_ADWAITA_DARK),
    ] {
        for scale in [1.0, 1.25] {
            let compositor = Compositor::spawn();
            let _ = compositor.output_size();
            if scale != 1.0 {
                let output = &OutputManagerClient::outputs(&compositor.socket)[0].name;
                OutputManagerClient::apply(&compositor.socket, output, OutputChange::Scale(scale));
            }
            let socket_path = compositor.socket_path().to_path_buf();
            std::thread::spawn(move || {
                let edge = zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left;
                let spec = SurfaceSpec {
                    role: Role::Layer(LayerSpec {
                        layer: zwlr_layer_shell_v1::Layer::Top,
                        anchor: edge,
                        margin: [0; 4],
                        exclusive_zone: 0,
                        keyboard: zwlr_layer_surface_v1::KeyboardInteractivity::None,
                    }),
                    size: SIZE,
                    title: "switches".to_string(),
                    app_id: "org.icedtea.Switches".to_string(),
                };
                let sheet = CompiledSheet::compile(css);
                let window = Window::open_at_path(&socket_path, spec, sheet, FontDatabase::new())
                    .expect("a window");
                let _ = App::new(
                    (),
                    |(): &mut (), (): ()| Cmd::None,
                    |()| box_(Orientation::Horizontal, [switch(false), switch(true)]).spacing(20),
                )
                .run(window);
            });
            check(&compositor, &format!("switch-{name}-{scale}"), scale);
        }
    }
}

fn check(compositor: &Compositor, name: &str, scale: f64) {
    let mut screen = ScreencopyClient::spawn(&compositor.socket);
    let (w, h) = (
        (f64::from(SIZE.0) * scale) as u32,
        (f64::from(SIZE.1) * scale) as u32,
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let frame = screen.capture();
        let at = |x: u32, y: u32| {
            pixel_rgb(frame.format, &frame.bytes, frame.stride, x, y).expect("inside")
        };
        // Along the middle: page, track, page, track, page.
        // (Not at the very edge, which blends with what is behind.)
        let page = at(4, h / 2);
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for x in 4..w - 4 {
            if far(at(x, h / 2), page) < 6 {
                continue;
            }
            match runs.last_mut() {
                // A slider may be as light as the page.
                Some((_, end)) if x - *end < (10.0 * scale) as u32 => *end = x,
                _ => runs.push((x, x)),
            }
        }
        let wide = |(from, to): &(u32, u32)| f64::from(to - from + 1) / scale;
        if let [off, on] = runs[..]
            && [off, on]
                .iter()
                .all(|run| (46.0..=54.0).contains(&wide(run)))
        {
            // The slider is left when off, right when on.
            let quarter = (12.0 * scale) as u32;
            let (off, on) = (at(off.1 - quarter, h / 2), at(on.0 + quarter, h / 2));
            assert!(far(off, on) > 60, "{name}: {off:?} and {on:?}");
            if let Some(dir) = std::env::var_os("ICEDTEA_SHOTS") {
                let mut out = format!("P6 {w} {h} 255\n").into_bytes();
                for y in 0..h {
                    for x in 0..w {
                        let (r, g, b) = at(x, y);
                        out.extend([r, g, b]);
                    }
                }
                let path = std::path::Path::new(&dir).join(format!("{name}.ppm"));
                std::fs::write(path, out).expect("write the picture");
            }
            return;
        }
        assert!(Instant::now() < deadline, "{name}: {runs:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}
