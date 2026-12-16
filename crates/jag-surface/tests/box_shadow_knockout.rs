//! An outer shadow with `knockout` cuts its owner out in the shader: a
//! transparent owner shows the page beneath it, at any DPR and under any
//! affine transform, with no mask texture or filter group.

use jag_draw::{
    BoxShadowSpec, ColorLinPremul, Command, Rect, RoundedRadii, RoundedRect, Transform2D, wgpu,
};
use jag_surface::JagSurface;
use std::sync::Arc;

fn surface() -> JagSurface {
    let adapter =
        pollster::block_on(wgpu::Instance::default().request_adapter(&Default::default()))
            .expect("GPU adapter");
    let (device, queue) =
        pollster::block_on(adapter.request_device(&Default::default())).expect("GPU device");
    let mut surface = JagSurface::new(
        Arc::new(device),
        Arc::new(queue),
        wgpu::TextureFormat::Rgba8UnormSrgb,
    );
    surface.set_logical_pixels(true);
    surface
}

const OWNER: RoundedRect = RoundedRect {
    rect: Rect {
        x: 50.0,
        y: 40.0,
        w: 100.0,
        h: 40.0,
    },
    radii: RoundedRadii {
        tl: 12.0,
        tr: 12.0,
        br: 12.0,
        bl: 12.0,
    },
};

/// Paint a dark blurred shadow under a transparent owner and read it back.
fn render(surface: &mut JagSurface, scale: f32, transform: Transform2D, knockout: bool) -> Frame {
    surface.set_dpi_scale(scale);
    let mut canvas = surface.begin_frame((200.0 * scale) as u32, (140.0 * scale) as u32);
    canvas.clear(ColorLinPremul::from_srgba_u8([255; 4]));
    canvas.push_transform(transform);
    canvas.box_shadow(
        OWNER,
        BoxShadowSpec {
            offset: [0.0, 6.0],
            spread: 2.0,
            blur_radius: 12.0,
            color: ColorLinPremul::from_srgba_u8([0, 0, 0, 200]),
            knockout,
        },
        1,
    );
    canvas.pop_transform();
    assert!(
        !canvas
            .display_list()
            .commands
            .iter()
            .any(|command| matches!(command, Command::PushFilter(_))),
        "a knocked-out shadow needs no filter group"
    );
    let (width, _, pixels) = surface.end_frame_headless(canvas).expect("headless frame");
    Frame {
        width,
        scale,
        pixels,
    }
}

struct Frame {
    width: u32,
    scale: f32,
    pixels: Vec<u8>,
}

impl Frame {
    /// Darkest channel at a logical point: 255 is untouched white.
    fn at(&self, [x, y]: [f32; 2]) -> u8 {
        let i = (((y * self.scale) as u32 * self.width + (x * self.scale) as u32) * 4) as usize;
        self.pixels[i..i + 3].iter().copied().min().unwrap()
    }
}

#[test]
fn a_knocked_out_shadow_leaves_its_transparent_owner_clear() {
    let mut surface = surface();
    for scale in [1.0, 2.0, 3.0] {
        let cut = render(&mut surface, scale, Transform2D::identity(), true);
        let full = render(&mut surface, scale, Transform2D::identity(), false);
        for point in [[100.0, 60.0], [56.0, 46.0], [144.0, 74.0], [100.0, 78.0]] {
            assert_eq!(
                cut.at(point),
                255,
                "owner interior at {point:?}, DPR {scale}"
            );
            assert!(
                full.at(point) < 250,
                "shadow core under {point:?}, DPR {scale}"
            );
        }
        // The shadow outside the owner is untouched by the knockout.
        for point in [[100.0, 88.0], [44.0, 66.0], [156.0, 66.0]] {
            let (a, b) = (cut.at(point), full.at(point));
            assert!(a < 250, "penumbra at {point:?}, DPR {scale}: {a}");
            assert!(
                a.abs_diff(b) <= 1,
                "penumbra changed at {point:?}: {a} vs {b}"
            );
        }
        // Inside the rounded corner's cut-away the shadow still shows.
        assert!(
            cut.at([51.0, 41.0]) < 255,
            "corner outside the arc, DPR {scale}"
        );
    }
}

#[test]
fn the_knockout_follows_a_rotated_owner() {
    let mut surface = surface();
    let turn = Transform2D::rotate_around(0.5, 100.0, 60.0);
    let map = |[x, y]: [f32; 2]| {
        let [a, b, c, d, e, f] = turn.m;
        [a * x + c * y + e, b * x + d * y + f]
    };
    for scale in [1.0, 2.0] {
        let cut = render(&mut surface, scale, turn, true);
        let full = render(&mut surface, scale, turn, false);
        // Points well inside the rotated owner, mapped to the page.
        for local in [[100.0, 60.0], [64.0, 52.0], [136.0, 68.0], [100.0, 74.0]] {
            let point = map(local);
            assert_eq!(
                cut.at(point),
                255,
                "rotated interior {local:?}, DPR {scale}"
            );
            assert!(full.at(point) < 250, "rotated core {local:?}, DPR {scale}");
        }
        // Just past the owner's rotated bottom edge the shadow remains.
        let below = map([100.0, 86.0]);
        assert!(cut.at(below) < 250, "rotated penumbra, DPR {scale}");
    }
}
