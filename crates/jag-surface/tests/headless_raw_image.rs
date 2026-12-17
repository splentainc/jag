//! Offscreen frames paint raw pixel draws (video frames), as window frames do.
use jag_draw::{ColorLinPremul, wgpu};
use jag_surface::JagSurface;
use std::sync::Arc;

#[test]
fn headless_frame_paints_raw_image_pixels() {
    let adapter =
        pollster::block_on(wgpu::Instance::default().request_adapter(&Default::default())).unwrap();
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let mut surface = JagSurface::new(
        Arc::new(device),
        Arc::new(queue),
        wgpu::TextureFormat::Bgra8UnormSrgb,
    );
    let mut canvas = surface.begin_frame(8, 4);
    canvas.clear(ColorLinPremul::from_srgba_u8([255, 255, 255, 255]));
    // A 2x2 opaque BGRA source: blue 255, green 0, red 0.
    let blue_bgra = [255u8, 0, 0, 255].repeat(4);
    canvas.draw_raw_image(blue_bgra, 2, 2, [0.0, 0.0], [4.0, 4.0], 1);

    let (width, height, rgba) = surface.end_frame_headless(canvas).unwrap();
    assert_eq!((width, height), (8, 4));
    let pixel = |x: usize, y: usize| &rgba[(y * 8 + x) * 4..][..4];
    assert_eq!(pixel(1, 1), [0, 0, 255, 255], "inside the raw image");
    assert_eq!(pixel(6, 1), [255, 255, 255, 255], "outside the raw image");
}

#[test]
fn raw_frames_follow_nested_opacity_and_reveal_cached_pixels() {
    let adapter =
        pollster::block_on(wgpu::Instance::default().request_adapter(&Default::default())).unwrap();
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let mut surface = JagSurface::new(
        Arc::new(device),
        Arc::new(queue),
        wgpu::TextureFormat::Bgra8UnormSrgb,
    );
    surface.set_web_color_composition(true);
    for (alpha, expected) in [(0., 255u8), (0.5, 191), (1., 0)] {
        let mut canvas = surface.begin_frame(8, 4);
        canvas.clear(ColorLinPremul::from_srgba_u8([255; 4]));
        canvas.push_opacity(alpha);
        canvas.push_opacity(alpha);
        let pixels = if alpha == 0. {
            [255, 0, 0, 255].repeat(4)
        } else {
            Vec::new()
        };
        canvas.draw_raw_image(pixels, 2, 2, [0., 0.], [4., 4.], 1);
        canvas.pop_opacity();
        canvas.pop_opacity();
        canvas.draw_raw_image([0, 0, 255, 255].repeat(4), 2, 2, [4., 0.], [4., 4.], 2);
        let (_, _, rgba) = surface.end_frame_headless(canvas).unwrap();
        let left = &rgba[36..40];
        assert!(
            left[0].abs_diff(expected) <= 1 && left[1].abs_diff(expected) <= 1,
            "opacity {alpha} squared, got {left:?}"
        );
        assert_eq!(&left[2..], &[255, 255]);
        assert_eq!(&rgba[56..60], &[255, 0, 0, 255], "independent sibling");
    }
}
