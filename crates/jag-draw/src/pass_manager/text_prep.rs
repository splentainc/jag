//! Text-atlas upload and per-(z, clip) text-group GPU resource preparation for
//! `render_unified`.
//!
//! Verbatim extractions of the text grouping + atlas-upload + buffer/bind-group
//! build that previously lived inline in `render_unified`. Returns fully owned
//! resource vectors so they outlive the render pass. No logic changed.

use super::text_atlas::{AtlasPacker, copy_glyph, packed_upload_len, upload_packed};
use super::{PassManager, TextQuadVtx, glyph_mask_for_atlas};
use crate::gpu_transfer::create_transient_upload;
#[path = "text_visibility.rs"]
mod visibility;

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

#[allow(clippy::type_complexity, clippy::let_and_return)]
impl PassManager {
    pub(super) fn prep_text_direct(
        &mut self,
        glyph_draws: &[GlyphDraw],
        transparent_text_z: &std::collections::HashSet<i32>,
        inv_logical: f32,
        target: [u32; 2],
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
            if !visibility::visible(
                *origin,
                [glyph.mask.width(), glyph.mask.height()],
                color.a,
                self.scroll_offset,
                inv_logical,
                target,
            ) {
                continue;
            }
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
        let text_groups = if !text_groups_by_zclip.is_empty() {
            let mut packer =
                self.prepare_text_atlas(text_groups_by_zclip.iter().flat_map(|group| {
                    group
                        .glyphs
                        .iter()
                        .map(|(_, _, glyph, _)| [glyph.mask.width(), glyph.mask.height()])
                }));
            let atlas_rows = self.text_mask_atlas.height();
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
                    let [u0, v0, u1, v1] = AtlasPacker::uv(at, w, h, atlas_rows);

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
        target: [u32; 2],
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
            if !visibility::visible(
                *origin,
                [glyph.mask.width(), glyph.mask.height()],
                color.a,
                self.scroll_offset,
                inv_logical,
                target,
            ) {
                continue;
            }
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
        let text_groups_off = if !text_groups_by_zclip_off.is_empty() {
            let mut packer =
                self.prepare_text_atlas(text_groups_by_zclip_off.iter().flat_map(|group| {
                    group
                        .glyphs
                        .iter()
                        .map(|(_, _, glyph, _)| [glyph.mask.width(), glyph.mask.height()])
                }));
            let atlas_rows = self.text_mask_atlas.height();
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
                    let [u0, v0, u1, v1] = AtlasPacker::uv(at, w, h, atlas_rows);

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
