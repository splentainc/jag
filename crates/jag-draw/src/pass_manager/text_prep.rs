//! Text-atlas upload and per-(z, clip) text-group GPU resource preparation for
//! `render_unified`.
//!
//! Verbatim extractions of the text grouping + atlas-upload + buffer/bind-group
//! build that previously lived inline in `render_unified`. Returns fully owned
//! resource vectors so they outlive the render pass. No logic changed.

use super::{PassManager, TextQuadVtx, glyph_mask_for_atlas};
use crate::gpu_texture::upload_texture_2d;
use crate::gpu_transfer::create_transient_upload;

type TextResource = (
    i32,
    wgpu::Buffer,
    wgpu::Buffer,
    u32,
    wgpu::BindGroup,
    wgpu::Buffer,
    Option<crate::Rect>,
);

type GlyphDraw = (
    [f32; 2],
    crate::text::RasterizedGlyph,
    crate::ColorLinPremul,
    i32,
    Option<crate::Rect>,
);

/// Side of the square glyph atlas each `PassManager` owns. A render packs its
/// glyph masks from (0,0) and uploads them once, so the atlas only holds one
/// render's glyphs — at most a screen of text. On phones 2048² RGBA8 is 16 MB
/// instead of 64 MB, and web composition keeps two pass managers alive.
pub(crate) const TEXT_ATLAS_SIZE: u32 = if cfg!(any(target_os = "android", target_os = "ios")) {
    2048
} else {
    4096
};

/// Left-to-right row packing of one render's glyph masks.
#[derive(Default)]
struct AtlasPacker {
    cursor_x: u32,
    cursor_y: u32,
    row_height: u32,
    max_x: u32,
    max_y: u32,
    /// Glyphs that did not fit and were not drawn.
    dropped: u32,
}

/// Renders that overflowed the atlas, for throttling the warning.
static OVERFLOWED_RENDERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl AtlasPacker {
    /// Where a `w`×`h` glyph goes, or `None` once the atlas is full; that
    /// glyph is then skipped (and counted) rather than written past the texture.
    fn place(&mut self, w: u32, h: u32) -> Option<[u32; 2]> {
        self.place_in(TEXT_ATLAS_SIZE, w, h)
    }

    /// `place` for an atlas `size` pixels square. A glyph that exactly fills the
    /// rest of a row or column fits.
    fn place_in(&mut self, size: u32, w: u32, h: u32) -> Option<[u32; 2]> {
        if w > size || h > size {
            self.dropped += 1;
            return None;
        }
        if self.cursor_x + w > size {
            self.cursor_x = 0;
            self.cursor_y += self.row_height;
            self.row_height = 0;
        }
        if self.cursor_y + h > size {
            self.dropped += 1;
            return None;
        }
        let at = [self.cursor_x, self.cursor_y];
        self.row_height = self.row_height.max(h);
        self.max_x = self.max_x.max(at[0] + w);
        self.max_y = self.max_y.max(at[1] + h);
        self.cursor_x += w;
        Some(at)
    }

    /// Say when this render lost glyphs to a full atlas, instead of text just
    /// disappearing. The first few overflows are logged, then one in a thousand,
    /// so a page that keeps overflowing cannot flood the log.
    fn report_dropped(&self) {
        if self.dropped == 0 {
            return;
        }
        let renders = OVERFLOWED_RENDERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if renders < 5 || renders % 1000 == 0 {
            log::warn!(
                "jag text atlas ({0}x{0}) is full: {1} glyph(s) were not drawn in one render ({2} overflowing renders so far)",
                TEXT_ATLAS_SIZE,
                self.dropped,
                renders + 1,
            );
        }
    }

    fn uv(at: [u32; 2], w: u32, h: u32) -> [f32; 4] {
        let size = TEXT_ATLAS_SIZE as f32;
        [
            at[0] as f32 / size,
            at[1] as f32 / size,
            (at[0] + w) as f32 / size,
            (at[1] + h) as f32 / size,
        ]
    }
}

/// Renders between checks of whether the CPU glyph buffer can shrink.
const TEXT_UPLOAD_TRIM_RENDERS: u32 = 240;

/// Shrinks the CPU glyph upload buffer after a run of renders that used much
/// less of it. The buffer grows to the farthest atlas row one render packs (up
/// to 16 MiB on phones, 64 MiB on desktop), and used to stay that size for the
/// life of the pass manager after a single text-heavy render.
#[derive(Default)]
pub(crate) struct UploadTrim {
    renders: u32,
    peak: usize,
}

impl UploadTrim {
    /// Note that a render used `used` bytes of `upload`. Every
    /// [`TEXT_UPLOAD_TRIM_RENDERS`] renders, a buffer holding more than twice
    /// the most any of them used is cut down to that peak.
    fn after_render(&mut self, upload: &mut Vec<u8>, used: usize) {
        self.peak = self.peak.max(used);
        self.renders += 1;
        if self.renders < TEXT_UPLOAD_TRIM_RENDERS {
            return;
        }
        if upload.capacity() > self.peak.saturating_mul(2) {
            upload.truncate(self.peak);
            upload.shrink_to(self.peak);
        }
        *self = Self::default();
    }
}

/// Bytes of the CPU atlas image one render's packed glyphs occupy.
fn packed_upload_len(packer: &AtlasPacker) -> usize {
    packer.max_y as usize * TEXT_ATLAS_SIZE as usize * 4
}

/// Copy a glyph's RGBA8 mask into the CPU-side atlas image at `at`.
fn copy_glyph(upload: &mut Vec<u8>, at: [u32; 2], w: u32, h: u32, data: &[u8]) {
    let stride = TEXT_ATLAS_SIZE as usize * 4;
    let glyph_row = w as usize * 4;
    let x = at[0] as usize * 4;
    let needed = (at[1] as usize + h as usize) * stride;
    if upload.len() < needed {
        upload.resize(needed, 0);
    }
    for row in 0..h as usize {
        let src = row * glyph_row;
        let dst = (at[1] as usize + row) * stride + x;
        if src + glyph_row <= data.len() {
            upload[dst..dst + glyph_row].copy_from_slice(&data[src..src + glyph_row]);
        }
    }
}

/// Upload the part of the atlas this render packed, in one write. One write
/// per glyph made wgpu allocate a staging buffer per glyph, and full-width
/// rows copied a whole atlas row for a tile holding a few words.
fn upload_packed(queue: &wgpu::Queue, atlas: &wgpu::Texture, upload: &[u8], packer: &AtlasPacker) {
    if packer.max_x == 0 || packer.max_y == 0 {
        return;
    }
    let stride = TEXT_ATLAS_SIZE as usize * 4;
    let len = packer.max_y as usize * stride;
    if upload.len() < len {
        return;
    }
    upload_texture_2d(
        queue,
        atlas,
        [0, 0],
        [packer.max_x, packer.max_y],
        stride as u32,
        &upload[..len],
    );
}

impl PassManager {
    /// Free the CPU glyph upload buffer, for a memory warning; the next render
    /// that draws text grows it again.
    pub fn release_text_upload_buffer(&mut self) {
        self.text_atlas_upload = Vec::new();
        self.text_atlas_trim = UploadTrim::default();
    }
}

#[allow(clippy::type_complexity, clippy::let_and_return)]
impl PassManager {
    pub(super) fn prep_text_direct(
        &mut self,
        glyph_draws: &[GlyphDraw],
        transparent_text_z: &std::collections::HashSet<i32>,
        inv_logical: f32,
        queue: &wgpu::Queue,
    ) -> Vec<TextResource> {
        // Group text by (z-index, clip rect) for proper depth rendering
        // and per-clip-region scissor rects.
        //
        // We use a Vec of groups instead of a HashMap because Option<Rect>
        // (with f32 fields) cannot be hashed. Groups with the same (z, clip)
        // are merged by scanning linearly.
        struct TextGroup<'a> {
            z: i32,
            clip: Option<crate::Rect>,
            glyphs: Vec<(
                usize,
                [f32; 2],
                &'a crate::text::RasterizedGlyph,
                &'a crate::ColorLinPremul,
            )>,
        }
        let mut text_groups_by_zclip: Vec<TextGroup<'_>> = Vec::new();
        for (idx, (origin, glyph, color, z, clip)) in glyph_draws.iter().enumerate() {
            // Try to merge with an existing group at the same (z, clip).
            let found = text_groups_by_zclip
                .iter_mut()
                .find(|g| g.z == *z && g.clip == *clip);
            if let Some(group) = found {
                group.glyphs.push((idx, *origin, glyph, color));
            } else {
                text_groups_by_zclip.push(TextGroup {
                    z: *z,
                    clip: *clip,
                    glyphs: vec![(idx, *origin, glyph, color)],
                });
            }
        }
        // eprintln!("🎨 Grouped text into {} z-index groups", text_by_z.len());

        // Prepare text rendering data before render pass
        let text_groups = if !glyph_draws.is_empty() {
            let mut packer = AtlasPacker::default();
            let mut all_text_groups: Vec<(i32, Option<crate::Rect>, Vec<TextQuadVtx>)> = Vec::new();

            // Process each (z-index, clip) group
            for tg in text_groups_by_zclip.iter() {
                let z_index = &tg.z;
                let glyphs = &tg.glyphs;
                let mut vertices: Vec<TextQuadVtx> = Vec::new();
                let force_grayscale = transparent_text_z.contains(z_index);
                // eprintln!("      🔠 Processing z={} with {} glyphs", z_index, glyphs.len());

                let mut local_idx = 0;
                for (_idx, origin, glyph, color) in glyphs.iter() {
                    let (w, h, data) = glyph_mask_for_atlas(&glyph.mask, force_grayscale);
                    if local_idx == 0 {
                        // eprintln!("        🔤 First glyph: origin=[{:.1}, {:.1}], size=[{}, {}], color=[{:.3}, {:.3}, {:.3}, {:.3}]",
                        //     origin[0], origin[1], w, h, color.r, color.g, color.b, color.a);
                    }
                    local_idx += 1;

                    let Some(at) = packer.place(w, h) else {
                        continue;
                    };
                    copy_glyph(&mut self.text_atlas_upload, at, w, h, data.as_ref());
                    let [u0, v0, u1, v1] = AtlasPacker::uv(at, w, h);

                    // Glyph masks are rasterized at *physical* pixel size. To avoid
                    // scaling them again during composition, convert their size into
                    // logical scene units so that the subsequent logical->device
                    // scaling in the viewport transform maps them 1:1 to the atlas.
                    let quad_w = (w as f32) * inv_logical;
                    let quad_h = (h as f32) * inv_logical;

                    if local_idx == 1 {
                        // eprintln!("        📐 Atlas pos: cursor=({}, {}), uv=[{:.4}, {:.4}] to [{:.4}, {:.4}]",
                        //     at[0], at[1], u0, v0, u1, v1);
                    }

                    vertices.extend_from_slice(&[
                        TextQuadVtx {
                            pos: [origin[0], origin[1]],
                            uv: [u0, v0],
                            color: [color.r, color.g, color.b, color.a],
                        },
                        TextQuadVtx {
                            pos: [origin[0] + quad_w, origin[1]],
                            uv: [u1, v0],
                            color: [color.r, color.g, color.b, color.a],
                        },
                        TextQuadVtx {
                            pos: [origin[0] + quad_w, origin[1] + quad_h],
                            uv: [u1, v1],
                            color: [color.r, color.g, color.b, color.a],
                        },
                        TextQuadVtx {
                            pos: [origin[0], origin[1] + quad_h],
                            uv: [u0, v1],
                            color: [color.r, color.g, color.b, color.a],
                        },
                    ]);
                }

                // Store vertices for this (z-index, clip) group
                if !vertices.is_empty() {
                    all_text_groups.push((*z_index, tg.clip, vertices));
                }
            }

            packer.report_dropped();
            upload_packed(
                queue,
                &self.text_mask_atlas,
                &self.text_atlas_upload,
                &packer,
            );
            self.text_atlas_trim
                .after_render(&mut self.text_atlas_upload, packed_upload_len(&packer));

            // Create buffers and bind groups for each text group
            // eprintln!("🔧 all_text_groups.len() = {}", all_text_groups.len());
            let mut text_resources: Vec<(
                i32,
                wgpu::Buffer,
                wgpu::Buffer,
                u32,
                wgpu::BindGroup,
                wgpu::Buffer,
                Option<crate::Rect>,
            )> = Vec::new();
            for (z_index, clip, vertices) in all_text_groups {
                // eprintln!(
                //     "  🛠️  Creating resources for z={}, vertices={}",
                //     z_index,
                //     vertices.len()
                // );
                let quad_count = vertices.len() / 4;
                let mut indices: Vec<u16> = Vec::with_capacity(quad_count * 6);
                for i in 0..quad_count {
                    let base = (i * 4) as u16;
                    indices.extend_from_slice(&[
                        base,
                        base + 1,
                        base + 2,
                        base,
                        base + 2,
                        base + 3,
                    ]);
                }

                let vbuf = create_transient_upload(
                    &self.device,
                    "text-vertex-buffer-group",
                    bytemuck::cast_slice(&vertices),
                    wgpu::BufferUsages::VERTEX,
                );
                let ibuf = create_transient_upload(
                    &self.device,
                    "text-index-buffer-group",
                    bytemuck::cast_slice(&indices),
                    wgpu::BufferUsages::INDEX,
                );

                // Create z bind group for this text group
                // Pass z_index as float directly - shader will convert to depth
                // eprintln!("    💎 z={} (passing as z-index to shader)", z_index);
                let (z_bg, z_buf) = self.create_group_z_bind_group(z_index as f32);

                text_resources.push((z_index, vbuf, ibuf, indices.len() as u32, z_bg, z_buf, clip));
            }

            // Store atlas usage for next frame's clearing
            self.prev_atlas_max_x = packer.max_x;
            self.prev_atlas_max_y = packer.max_y;

            text_resources
        } else {
            Vec::new()
        };
        text_groups
    }

    pub(super) fn prep_text_offscreen(
        &mut self,
        glyph_draws: &[GlyphDraw],
        transparent_text_z: &std::collections::HashSet<i32>,
        inv_logical: f32,
        queue: &wgpu::Queue,
    ) -> Vec<TextResource> {
        // Group text by (z-index, clip) for proper depth rendering (offscreen path)
        struct TextGroupOff<'a> {
            z: i32,
            clip: Option<crate::Rect>,
            glyphs: Vec<(
                usize,
                [f32; 2],
                &'a crate::text::RasterizedGlyph,
                &'a crate::ColorLinPremul,
            )>,
        }
        let mut text_groups_by_zclip_off: Vec<TextGroupOff<'_>> = Vec::new();
        for (idx, (origin, glyph, color, z, clip)) in glyph_draws.iter().enumerate() {
            let found = text_groups_by_zclip_off
                .iter_mut()
                .find(|g| g.z == *z && g.clip == *clip);
            if let Some(group) = found {
                group.glyphs.push((idx, *origin, glyph, color));
            } else {
                text_groups_by_zclip_off.push(TextGroupOff {
                    z: *z,
                    clip: *clip,
                    glyphs: vec![(idx, *origin, glyph, color)],
                });
            }
        }

        // Prepare text rendering data (same as direct path)
        let text_groups_off = if !glyph_draws.is_empty() {
            let mut packer = AtlasPacker::default();
            let mut all_text_groups: Vec<(i32, Option<crate::Rect>, Vec<TextQuadVtx>)> = Vec::new();

            // Process each (z-index, clip) group
            for tg in text_groups_by_zclip_off.iter() {
                let z_index = &tg.z;
                let glyphs = &tg.glyphs;
                let mut vertices: Vec<TextQuadVtx> = Vec::new();
                let force_grayscale = transparent_text_z.contains(z_index);

                for (_idx, origin, glyph, color) in glyphs.iter() {
                    let (w, h, data) = glyph_mask_for_atlas(&glyph.mask, force_grayscale);

                    let Some(at) = packer.place(w, h) else {
                        continue;
                    };
                    copy_glyph(&mut self.text_atlas_upload, at, w, h, data.as_ref());
                    let [u0, v0, u1, v1] = AtlasPacker::uv(at, w, h);

                    // Convert glyph bitmap size from physical pixels into logical
                    // scene units so that the viewport scale maps them back to
                    // physical pixels without additional filtering.
                    let quad_w = (w as f32) * inv_logical;
                    let quad_h = (h as f32) * inv_logical;

                    vertices.extend_from_slice(&[
                        TextQuadVtx {
                            pos: [origin[0], origin[1]],
                            uv: [u0, v0],
                            color: [color.r, color.g, color.b, color.a],
                        },
                        TextQuadVtx {
                            pos: [origin[0] + quad_w, origin[1]],
                            uv: [u1, v0],
                            color: [color.r, color.g, color.b, color.a],
                        },
                        TextQuadVtx {
                            pos: [origin[0] + quad_w, origin[1] + quad_h],
                            uv: [u1, v1],
                            color: [color.r, color.g, color.b, color.a],
                        },
                        TextQuadVtx {
                            pos: [origin[0], origin[1] + quad_h],
                            uv: [u0, v1],
                            color: [color.r, color.g, color.b, color.a],
                        },
                    ]);
                }

                // Store vertices for this (z-index, clip) group
                if !vertices.is_empty() {
                    all_text_groups.push((*z_index, tg.clip, vertices));
                }
            }

            packer.report_dropped();
            upload_packed(
                queue,
                &self.text_mask_atlas,
                &self.text_atlas_upload,
                &packer,
            );
            self.text_atlas_trim
                .after_render(&mut self.text_atlas_upload, packed_upload_len(&packer));

            // Create buffers and bind groups for each text group
            let mut text_resources: Vec<(
                i32,
                wgpu::Buffer,
                wgpu::Buffer,
                u32,
                wgpu::BindGroup,
                wgpu::Buffer,
                Option<crate::Rect>,
            )> = Vec::new();
            for (z_index, clip, vertices) in all_text_groups {
                let quad_count = vertices.len() / 4;
                let mut indices: Vec<u16> = Vec::with_capacity(quad_count * 6);
                for i in 0..quad_count {
                    let base = (i * 4) as u16;
                    indices.extend_from_slice(&[
                        base,
                        base + 1,
                        base + 2,
                        base,
                        base + 2,
                        base + 3,
                    ]);
                }

                let vbuf = create_transient_upload(
                    &self.device,
                    "text-vertex-buffer-group-off",
                    bytemuck::cast_slice(&vertices),
                    wgpu::BufferUsages::VERTEX,
                );
                let ibuf = create_transient_upload(
                    &self.device,
                    "text-index-buffer-group-off",
                    bytemuck::cast_slice(&indices),
                    wgpu::BufferUsages::INDEX,
                );

                // Create z bind group for this text group
                // Pass z_index as float directly - shader will convert to depth
                let (z_bg, z_buf) = self.create_group_z_bind_group(z_index as f32);

                text_resources.push((z_index, vbuf, ibuf, indices.len() as u32, z_bg, z_buf, clip));
            }

            // Store atlas usage for next frame's clearing
            self.prev_atlas_max_x = packer.max_x;
            self.prev_atlas_max_y = packer.max_y;

            text_resources
        } else {
            Vec::new()
        };
        text_groups_off
    }
}

#[cfg(test)]
mod tests {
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
            AtlasPacker::uv([0, 0], TEXT_ATLAS_SIZE, TEXT_ATLAS_SIZE),
            [0.0, 0.0, 1.0, 1.0]
        );
        assert_eq!(
            AtlasPacker::uv([8, 16], 8, 16),
            [8.0 / size, 16.0 / size, 16.0 / size, 32.0 / size]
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
            pollster::block_on(wgpu::Instance::default().request_adapter(&Default::default()))
                .unwrap();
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
}
