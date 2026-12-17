//! A backdrop blur reads only its own box: content beside it must not bleed in.
use super::*;
use crate::{Brush, ColorLinPremul, Painter, Rect, Viewport};
use std::sync::Arc;

const W: u32 = 64;
const H: u32 = 16;
/// 256-byte aligned row pitch for a 64 px wide RGBA8 readback.
const ROW_BYTES: u64 = 256;

fn black(x: f32, w: f32) -> (Rect, Brush) {
    (
        Rect {
            x,
            y: 0.,
            w,
            h: H as f32,
        },
        Brush::Solid(ColorLinPremul::from_srgba_u8([0, 0, 0, 255])),
    )
}

/// Render `shapes` under a `blur_box` and return the red channel of row 8.
fn red_row(shapes: &[(Rect, Brush)], blur_box: Rect, sigma: f32) -> Vec<u8> {
    red_row_scrolled(shapes, blur_box, sigma, [0., 0.])
}

/// `red_row` with the frame's scroll offset applied, as a scrolled page does.
fn red_row_scrolled(
    shapes: &[(Rect, Brush)],
    blur_box: Rect,
    sigma: f32,
    scroll_offset: [f32; 2],
) -> Vec<u8> {
    let adapter =
        pollster::block_on(wgpu::Instance::default().request_adapter(&Default::default())).unwrap();
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let device = Arc::new(device);
    let mut allocator = RenderAllocator::new(device.clone());
    let mut manager = PassManager::new_with_color_space(
        device.clone(),
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureFormat::Rgba16Float,
        false,
    );
    manager.set_scroll_offset(scroll_offset);
    let target = crate::gpu_texture::create_texture_2d(
        &device,
        "backdrop blur bounds",
        crate::gpu_texture::Texture2dSpec {
            width: W,
            height: H,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        },
    );
    let mut painter = Painter::begin_frame(Viewport {
        width: W,
        height: H,
    });
    for (rect, brush) in shapes {
        painter.rect(*rect, brush.clone(), 1);
    }
    let scene =
        crate::upload_display_list_unified(&mut allocator, &queue, painter.display_list()).unwrap();
    let blur = crate::BackdropBlurDraw {
        rect: blur_box,
        z: 5,
        effects: vec![crate::FilterEffect::Blur(sigma)],
        transform: crate::Transform2D::identity(),
        clip: None,
    };
    let mut encoder = device.create_command_encoder(&Default::default());
    manager.render_unified(
        &mut encoder,
        &mut allocator,
        &crate::gpu_texture::create_default_texture_view(&target),
        W,
        H,
        &scene.gpu_scene,
        &scene.solid_batches,
        &scene.transparent_gpu_scene,
        &scene.transparent_batches,
        &[],
        &[],
        &[],
        std::slice::from_ref(&blur),
        &[],
        wgpu::Color::WHITE,
        false,
        &queue,
        false,
    );
    let buffer = crate::gpu_transfer::allocate_buffer_resource(
        &device,
        "backdrop blur readback",
        ROW_BYTES * H as u64,
        wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
    );
    crate::gpu_texture::copy_texture_to_buffer_2d(
        &mut encoder,
        &target,
        &buffer,
        ROW_BYTES as u32,
        [W, H],
    );
    queue.submit([encoder.finish()]);
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, |result| result.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let mapped = buffer.slice(..).get_mapped_range().unwrap();
    let row = (H / 2) as usize * ROW_BYTES as usize;
    mapped[row..row + 4 * W as usize]
        .chunks_exact(4)
        .map(|px| px[0])
        .collect()
}

#[test]
fn content_outside_the_box_does_not_bleed_into_the_blur() {
    let blur_box = Rect {
        x: 0.,
        y: 0.,
        w: 32.,
        h: H as f32,
    };
    // Black bar starts 2 px past the box's right edge; blur sigma 4 reaches
    // 24 px, so an unbounded kernel would grey the box's right side.
    let row = red_row(&[black(34., 30.)], blur_box, 4.);
    assert!(
        row[..32].iter().all(|&r| r == 255),
        "white box picked up its neighbour: {:?}",
        &row[..32]
    );
    assert!(row[48] < 8, "the bar itself stays black: {}", row[48]);
}

#[test]
fn content_inside_the_box_is_still_blurred() {
    let blur_box = Rect {
        x: 0.,
        y: 0.,
        w: 32.,
        h: H as f32,
    };
    let row = red_row(&[black(12., 4.)], blur_box, 2.);
    // Just beside the bar the blur must land strictly between black and white.
    assert!(
        (16..128).contains(&row[17]) || (128..250).contains(&row[17]),
        "pixel beside the bar is not blurred: {:?}",
        &row[8..24]
    );
    // Reads mirror at the box edge, so the left edge stays white rather than
    // fading toward the transparent clear outside the surface.
    assert_eq!(row[0], 255, "{:?}", &row[..8]);
}

#[test]
fn the_bounds_follow_the_scroll_offset() {
    // Scrolled 16 px: the box lands at -16..16 and the bar at 18..48, so the
    // box's visible half must stay white while the bar stays black.
    let blur_box = Rect {
        x: 0.,
        y: 0.,
        w: 32.,
        h: H as f32,
    };
    let row = red_row_scrolled(&[black(34., 30.)], blur_box, 4., [-16., 0.]);
    assert!(
        row[..16].iter().all(|&r| r == 255),
        "scrolled box picked up its neighbour: {:?}",
        &row[..16]
    );
    assert!(row[32] < 8, "the scrolled bar stays black: {}", row[32]);
}
