use super::PassManager;
use crate::gpu_commands::CommandEncoderExt as _;
use crate::gpu_texture::{Texture2dSpec, create_default_texture_view, create_texture_2d};
use anyhow::{Context, Result};

/// Zero-span bounds: the blur shader leaves tap coordinates untouched.
pub const UNBOUNDED_BLUR: [f32; 4] = [0.0; 4];

impl PassManager {
    pub fn mask_surface(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::TextureView,
        width: u32,
        height: u32,
        surface_origin: [f32; 2],
        surface_size: [f32; 2],
        mask: crate::MaskEffect,
    ) -> Result<wgpu::TextureView> {
        let mask_view = self
            .external_textures
            .get(&mask.texture_id)
            .context("mask texture is not registered")?;
        let texture = create_texture_2d(
            &self.device,
            "mask-filter-output",
            Texture2dSpec {
                width,
                height,
                format: self.surface_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
            },
        );
        let view = create_default_texture_view(&texture);
        let params =
            crate::pipeline::MaskFilterRenderer::params(surface_origin, surface_size, mask, false);
        let group = self
            .mask_filter
            .bind_group(&self.device, source, mask_view, params);
        let mut pass =
            encoder.begin_semantic_render_pass(crate::gpu_commands::RenderPassDescriptor {
                label: Some("mask-filter-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });
        self.mask_filter.record(&mut pass, &group);
        drop(pass);
        Ok(view)
    }

    pub fn mask_group_surface(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::TextureView,
        width: u32,
        height: u32,
        surface_origin: [f32; 2],
        surface_size: [f32; 2],
        group: &crate::MaskGroupEffect,
        text_clip: Option<&wgpu::TextureView>,
    ) -> Result<wgpu::TextureView> {
        anyhow::ensure!(!group.layers.is_empty(), "mask group has no layers");
        let mut coverages = Vec::with_capacity(group.layers.len());
        for layer in &group.layers {
            let mask_view = self
                .external_textures
                .get(&layer.mask.texture_id)
                .context("mask texture is not registered")?;
            let view = self.new_filter_target(width, height, "mask-layer-coverage");
            let params = crate::pipeline::MaskFilterRenderer::params(
                surface_origin,
                surface_size,
                layer.mask,
                true,
            );
            let bind = self
                .mask_filter
                .bind_group(&self.device, mask_view, mask_view, params);
            self.record_mask_pass(encoder, &view, &bind, false);
            let view = if layer.text_clip {
                let text_clip = text_clip.context("text-clipped mask has no glyph coverage")?;
                let clipped = self.new_filter_target(width, height, "text-clipped-mask-layer");
                let bind = self.mask_filter.composite_group(
                    &self.device,
                    &view,
                    text_clip,
                    crate::MaskComposite::Intersect,
                    true,
                );
                self.record_mask_pass(encoder, &clipped, &bind, true);
                clipped
            } else {
                view
            };
            coverages.push(view);
        }

        let mut accumulated = coverages.pop().expect("non-empty mask coverages");
        for (layer, coverage) in group.layers[..group.layers.len() - 1]
            .iter()
            .rev()
            .zip(coverages.into_iter().rev())
        {
            let view = self.new_filter_target(width, height, "mask-composite-output");
            let bind = self.mask_filter.composite_group(
                &self.device,
                &coverage,
                &accumulated,
                layer.composite,
                false,
            );
            self.record_mask_pass(encoder, &view, &bind, true);
            accumulated = view;
        }

        let view = self.new_filter_target(width, height, "mask-group-output");
        let rect = crate::Rect {
            x: surface_origin[0],
            y: surface_origin[1],
            w: surface_size[0],
            h: surface_size[1],
        };
        let params = crate::pipeline::MaskFilterRenderer::params(
            surface_origin,
            surface_size,
            crate::MaskEffect {
                texture_id: crate::ExternalTextureId(0),
                mode: crate::MaskMode::Alpha,
                rect,
                mapping: Some(crate::MaskTextureMapping {
                    inverse_transform: [1., 0., 0., 1., 0., 0.],
                    paint_rect: rect,
                    tile_rect: rect,
                    tile_step: [rect.w, rect.h],
                    repeat_axes: [false; 2],
                    flip_y: true,
                }),
            },
            false,
        );
        let bind = self
            .mask_filter
            .bind_group(&self.device, source, &accumulated, params);
        self.record_mask_pass(encoder, &view, &bind, false);
        Ok(view)
    }

    fn new_filter_target(&self, width: u32, height: u32, label: &'static str) -> wgpu::TextureView {
        let texture = create_texture_2d(
            &self.device,
            label,
            Texture2dSpec {
                width,
                height,
                format: self.surface_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
            },
        );
        create_default_texture_view(&texture)
    }

    fn record_mask_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        group: &wgpu::BindGroup,
        composite: bool,
    ) {
        let mut pass =
            encoder.begin_semantic_render_pass(crate::gpu_commands::RenderPassDescriptor {
                label: Some("mask-compositor-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });
        if composite {
            self.mask_filter.record_composite(&mut pass, group);
        } else {
            self.mask_filter.record(&mut pass, group);
        }
    }

    pub fn drop_shadow_surface(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::TextureView,
        width: u32,
        height: u32,
        shadow: crate::DropShadow,
    ) -> wgpu::TextureView {
        let physical_scale =
            crate::dpi::logical_multiplier(self.logical_pixels, self.scale_factor, self.ui_scale);
        let blurred = (shadow.blur_radius > 0.0)
            .then(|| self.blur_surface(encoder, source, width, height, shadow.blur_radius));
        let shadow_mask = blurred.as_ref().unwrap_or(source);
        let physical_shadow = crate::DropShadow {
            offset: [
                shadow.offset[0] * physical_scale,
                shadow.offset[1] * physical_scale,
            ],
            blur_radius: shadow.blur_radius * physical_scale,
            ..shadow
        };
        let texture = create_texture_2d(
            &self.device,
            "drop-shadow-filter-output",
            Texture2dSpec {
                width,
                height,
                format: self.surface_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
            },
        );
        let view = create_default_texture_view(&texture);
        let group = self.drop_shadow_filter.bind_group(
            &self.device,
            source,
            shadow_mask,
            [width, height],
            physical_shadow,
        );
        let mut pass =
            encoder.begin_semantic_render_pass(crate::gpu_commands::RenderPassDescriptor {
                label: Some("drop-shadow-filter-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });
        self.drop_shadow_filter.record(&mut pass, &group);
        drop(pass);
        view
    }

    pub fn color_filter_surface(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::TextureView,
        width: u32,
        height: u32,
        matrix: crate::ColorMatrix,
    ) -> wgpu::TextureView {
        let texture = create_texture_2d(
            &self.device,
            "color-filter-output",
            Texture2dSpec {
                width,
                height,
                format: self.surface_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
            },
        );
        let view = create_default_texture_view(&texture);
        let group = self.color_filter.bind_group(&self.device, source, matrix);
        let mut pass =
            encoder.begin_semantic_render_pass(crate::gpu_commands::RenderPassDescriptor {
                label: Some("color-filter-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });
        self.color_filter.record(&mut pass, &group);
        drop(pass);
        view
    }

    /// Apply a separable Gaussian blur over the whole surface and return the
    /// final filtered texture view. Taps past the surface edge keep the
    /// sampler's own edge behaviour.
    pub fn blur_surface(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::TextureView,
        width: u32,
        height: u32,
        sigma: f32,
    ) -> wgpu::TextureView {
        self.blur_surface_within(encoder, source, width, height, sigma, UNBOUNDED_BLUR)
    }

    /// Like [`Self::blur_surface`], but the kernel only reads inside `bounds`
    /// (uv min x, min y, max x, max y): taps that fall outside are mirrored
    /// back in, so content beyond the bounds never bleeds into the result.
    /// An empty bounds span (see [`UNBOUNDED_BLUR`]) disables the mirroring.
    pub fn blur_surface_within(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::TextureView,
        width: u32,
        height: u32,
        sigma: f32,
        bounds: [f32; 4],
    ) -> wgpu::TextureView {
        let [bx0, by0, bx1, by1] = bounds;
        let sigma = sigma
            * crate::dpi::logical_multiplier(self.logical_pixels, self.scale_factor, self.ui_scale);
        let make_target = |label| {
            create_texture_2d(
                &self.device,
                label,
                Texture2dSpec {
                    width,
                    height,
                    format: self.surface_format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                },
            )
        };
        let ping = make_target("filter-blur-ping");
        let output = make_target("filter-blur-output");
        let ping_view = create_default_texture_view(&ping);
        let output_view = create_default_texture_view(&output);
        let texel = [1.0 / width as f32, 1.0 / height as f32];
        // Every tap is mirrored into the bounds, so no pixel outside them is
        // ever read by the next pass or by the compositing quad. Rasterizing
        // only that rectangle (plus one texel so linear sampling at the edge
        // finds real data) keeps a bounded blur from paying for the whole
        // surface; a zero span means the old whole-surface blur.
        let scissor = blur_scissor(bounds, width, height);

        let horizontal = self.blur_rgba.bind_group_with_params(
            &self.device,
            source,
            &[
                1.0, 0.0, texel[0], texel[1], sigma, 0.0, 0.0, 0.0, bx0, by0, bx1, by1,
            ],
        );
        {
            let mut pass =
                encoder.begin_semantic_render_pass(crate::gpu_commands::RenderPassDescriptor {
                    label: Some("filter-blur-horizontal"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &ping_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    occlusion_query_set: None,
                    timestamp_writes: None,
                });
            if let Some([x, y, w, h]) = scissor {
                pass.set_scissor_rect(x, y, w, h);
            }
            self.blur_rgba.record(&mut pass, &horizontal);
        }

        let vertical = self.blur_rgba.bind_group_with_params(
            &self.device,
            &ping_view,
            &[
                0.0, 1.0, texel[0], texel[1], sigma, 0.0, 0.0, 0.0, bx0, by0, bx1, by1,
            ],
        );
        {
            let mut pass =
                encoder.begin_semantic_render_pass(crate::gpu_commands::RenderPassDescriptor {
                    label: Some("filter-blur-vertical"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &output_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    occlusion_query_set: None,
                    timestamp_writes: None,
                });
            if let Some([x, y, w, h]) = scissor {
                pass.set_scissor_rect(x, y, w, h);
            }
            self.blur_rgba.record(&mut pass, &vertical);
        }
        output_view
    }
}

/// Pixel rectangle `[x, y, w, h]` covering uv `bounds` on a `width`×`height`
/// target, grown by one texel on each side and clamped to the target. `None`
/// for an empty span (unbounded blur).
fn blur_scissor(bounds: [f32; 4], width: u32, height: u32) -> Option<[u32; 4]> {
    let [bx0, by0, bx1, by1] = bounds;
    if bx1 <= bx0 || by1 <= by0 {
        return None;
    }
    let lo = |v: f32, size: u32| ((v * size as f32).floor() - 1.0).max(0.0).min(size as f32) as u32;
    let hi = |v: f32, size: u32| ((v * size as f32).ceil() + 1.0).max(0.0).min(size as f32) as u32;
    let (x0, x1) = (lo(bx0, width), hi(bx1, width));
    let (y0, y1) = (lo(by0, height), hi(by1, height));
    // wgpu rejects an empty scissor; a box entirely off the target still
    // rasterizes one texel, which nothing reads.
    Some([
        x0.min(width - 1),
        y0.min(height - 1),
        (x1 - x0).max(1),
        (y1 - y0).max(1),
    ])
}
