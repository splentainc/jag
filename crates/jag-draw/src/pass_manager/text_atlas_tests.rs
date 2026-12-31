use super::*;

#[test]
fn glyphs_that_exactly_fill_a_row_or_column_fit() {
    let mut packer = AtlasPacker::default();
    assert_eq!(packer.place_in(10, 4, 3), Some([0, 0]));
    assert_eq!(
        packer.place_in(10, 6, 3),
        Some([4, 0]),
        "exactly fills the row"
    );
    assert_eq!(
        packer.place_in(10, 10, 7),
        Some([0, 3]),
        "wraps, exactly fills the column"
    );
    assert_eq!(packer.dropped, 0);
    assert_eq!([packer.max_x, packer.max_y], [10, 10]);
}

#[test]
fn a_full_atlas_skips_and_counts_glyphs() {
    let mut packer = AtlasPacker::default();
    assert_eq!(packer.place_in(10, 10, 6), Some([0, 0]));
    assert_eq!(packer.place_in(10, 10, 5), None, "only 4 rows left");
    assert_eq!(packer.place_in(10, 11, 1), None, "wider than the atlas");
    assert_eq!(packer.place_in(10, 1, 11), None, "taller than the atlas");
    assert_eq!(packer.dropped, 3);
    // A smaller glyph that still fits below is placed.
    assert_eq!(packer.place_in(10, 5, 4), Some([0, 6]));
}

#[test]
fn uv_maps_a_placed_glyph_into_the_unit_square() {
    let size = TEXT_ATLAS_SIZE as f32;
    assert_eq!(
        AtlasPacker::uv([0, 0], TEXT_ATLAS_SIZE, TEXT_ATLAS_SIZE, TEXT_ATLAS_SIZE),
        [0.0, 0.0, 1.0, 1.0]
    );
    // The atlas grows by rows: v is relative to the rows it has now.
    assert_eq!(
        AtlasPacker::uv([8, 16], 8, 16, 64),
        [8.0 / size, 16.0 / 64.0, 16.0 / size, 32.0 / 64.0]
    );
}

#[test]
fn copy_glyph_writes_rows_at_the_atlas_stride() {
    let mut upload = Vec::new();
    // A 2x2 RGBA glyph at (1, 1).
    let data: Vec<u8> = (1..=16).collect();
    copy_glyph(&mut upload, [1, 1], 2, 2, &data);
    let stride = TEXT_ATLAS_SIZE as usize * 4;
    assert_eq!(upload.len(), 3 * stride);
    assert_eq!(&upload[stride + 4..stride + 12], &data[0..8]);
    assert_eq!(&upload[2 * stride + 4..2 * stride + 12], &data[8..16]);
    assert!(upload[..stride].iter().all(|&byte| byte == 0));
}

#[test]
fn the_upload_buffer_shrinks_after_a_run_of_small_renders() {
    // Review jag#7 D1: one text-heavy render left the buffer at its size
    // for good.
    let mut trim = UploadTrim::default();
    let mut upload = vec![0u8; 1_000_000];
    trim.after_render(&mut upload, 1_000_000);
    for _ in 1..TEXT_UPLOAD_TRIM_RENDERS {
        trim.after_render(&mut upload, 1_000);
    }
    assert_eq!(
        upload.len(),
        1_000_000,
        "kept while the big render is in the window"
    );
    for _ in 0..TEXT_UPLOAD_TRIM_RENDERS {
        trim.after_render(&mut upload, 1_000);
    }
    assert_eq!(upload.len(), 1_000);
    assert!(upload.capacity() < 2_000, "capacity {}", upload.capacity());
}

#[test]
fn a_steadily_used_upload_buffer_is_not_reallocated() {
    let mut trim = UploadTrim::default();
    let mut upload = vec![0u8; 100_000];
    let before = upload.as_ptr();
    for _ in 0..(TEXT_UPLOAD_TRIM_RENDERS * 3) {
        trim.after_render(&mut upload, 80_000);
    }
    assert_eq!(upload.len(), 100_000);
    assert_eq!(upload.as_ptr(), before);
}

fn gpu() -> (wgpu::Device, wgpu::Queue) {
    let adapter =
        pollster::block_on(wgpu::Instance::default().request_adapter(&Default::default())).unwrap();
    pollster::block_on(adapter.request_device(&Default::default())).unwrap()
}

/// Read a small RGBA8 texture back as tightly packed rows.
fn read_back(device: &wgpu::Device, queue: &wgpu::Queue, texture: &wgpu::Texture) -> Vec<u8> {
    let [w, h] = [texture.width(), texture.height()];
    let padded = (w * 4).div_ceil(256) * 256;
    let buffer = crate::gpu_transfer::allocate_buffer_resource(
        device,
        "test:readback",
        u64::from(padded * h),
        wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
    );
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(h),
            },
        },
        texture.size(),
    );
    queue.submit([encoder.finish()]);
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, |result| result.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let mapped = buffer.slice(..).get_mapped_range().unwrap();
    (0..h as usize)
        .flat_map(|row| mapped[row * padded as usize..][..w as usize * 4].to_vec())
        .collect()
}

#[test]
fn upload_packed_writes_only_the_packed_region_at_the_atlas_stride() {
    let (device, queue) = gpu();
    let texture = crate::gpu_texture::create_texture_2d(
        &device,
        "test:atlas",
        crate::gpu_texture::Texture2dSpec {
            width: 8,
            height: 4,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
        },
    );
    // Two glyphs: 2x2 of 10s at (0,0) and 1x3 of 20s at (2,0). The packed
    // region is 3 wide and 3 tall; nothing outside it may be written.
    let mut packer = AtlasPacker::default();
    let mut upload = Vec::new();
    let a = packer.place_in(TEXT_ATLAS_SIZE, 2, 2).unwrap();
    copy_glyph(&mut upload, a, 2, 2, &[10; 16]);
    let b = packer.place_in(TEXT_ATLAS_SIZE, 1, 3).unwrap();
    copy_glyph(&mut upload, b, 1, 3, &[20; 12]);
    assert_eq!([packer.max_x, packer.max_y], [3, 3]);
    upload_packed(&queue, &texture, &upload, &packer);
    let pixels = read_back(&device, &queue, &texture);
    let at = |x: usize, y: usize| pixels[(y * 8 + x) * 4];
    assert_eq!([at(0, 0), at(1, 1), at(2, 0), at(2, 2)], [10, 10, 20, 20]);
    assert_eq!(at(0, 2), 0, "inside the region, no glyph");
    assert_eq!(
        [at(3, 0), at(0, 3), at(7, 3)],
        [0, 0, 0],
        "outside the region"
    );
}

#[test]
fn upload_packed_skips_an_empty_render_and_a_short_buffer() {
    let (device, queue) = gpu();
    let texture = crate::gpu_texture::create_texture_2d(
        &device,
        "test:atlas",
        crate::gpu_texture::Texture2dSpec {
            width: 4,
            height: 4,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
        },
    );
    upload_packed(&queue, &texture, &[], &AtlasPacker::default());
    let mut packer = AtlasPacker::default();
    packer.place_in(TEXT_ATLAS_SIZE, 2, 2).unwrap();
    // The buffer is shorter than the packed rows: nothing is written
    // rather than reading past it.
    upload_packed(&queue, &texture, &[7; 16], &packer);
    assert!(
        read_back(&device, &queue, &texture)
            .iter()
            .all(|&byte| byte == 0)
    );
}

#[test]
fn atlas_rows_grow_for_the_actual_packing_including_tall_rows_and_wraps() {
    assert_eq!(required_rows(std::iter::empty()), 1);
    assert_eq!(required_rows([[100, 24], [100, 80]].into_iter()), 128);
    let wide = TEXT_ATLAS_SIZE * 3 / 4;
    assert_eq!(required_rows([[wide, 200], [wide, 200]].into_iter()), 512);
    assert_eq!(
        required_rows(std::iter::repeat_n([wide, 300], 30)),
        TEXT_ATLAS_SIZE
    );
}

#[test]
fn a_packer_never_places_past_the_rows_the_atlas_has() {
    // The texture is grown from the same layout, so this only guards a
    // caller that packs different sizes than it grew for.
    let mut packer = AtlasPacker::for_rows(64);
    assert_eq!(packer.place(10, 64), Some([0, 0]));
    assert_eq!(packer.place(TEXT_ATLAS_SIZE, 1), None);
    assert_eq!(packer.dropped, 1);
    assert!(packer.max_y <= 64);
}
