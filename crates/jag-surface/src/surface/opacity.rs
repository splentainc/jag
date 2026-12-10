use std::sync::Arc;

use anyhow::Result;

use jag_draw::{Command, DisplayList, ExternalTextureId, Rect, Transform2D, Viewport, wgpu};

use super::JagSurface;

pub(super) const SYNTHETIC_EXTERNAL_TEXTURE_ID_START: u64 = 0x7000_0000_0000_0000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LayerGeometry {
    pub origin: [f32; 2],
    pub logical_size: [f32; 2],
    pub pixel_size: [u32; 2],
}

/// Where a retained-layer lookup left an effect group.
pub(super) enum EffectGroupLookup {
    /// Retained pixels, already registered with the current pass.
    Hit(ExternalTextureId),
    /// Localized commands to rasterize under the returned texture id.
    Miss(Box<PreparedEffectGroup>),
}

pub(super) struct PreparedEffectGroup {
    commands: Vec<Command>,
    tex_id: ExternalTextureId,
    retained_key: Option<super::retained_layers::LayerKey>,
}

fn layer_geometry(bounds: Rect, viewport: Viewport, scale: f32) -> Option<LayerGeometry> {
    if !scale.is_finite()
        || scale <= 0.0
        || !bounds.x.is_finite()
        || !bounds.y.is_finite()
        || !bounds.w.is_finite()
        || !bounds.h.is_finite()
        || bounds.w <= 0.0
        || bounds.h <= 0.0
    {
        return None;
    }
    let x0 = (bounds.x * scale).floor().clamp(0.0, viewport.width as f32) as u32;
    let y0 = (bounds.y * scale)
        .floor()
        .clamp(0.0, viewport.height as f32) as u32;
    let x1 = ((bounds.x + bounds.w) * scale)
        .ceil()
        .clamp(0.0, viewport.width as f32) as u32;
    let y1 = ((bounds.y + bounds.h) * scale)
        .ceil()
        .clamp(0.0, viewport.height as f32) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(LayerGeometry {
        origin: [x0 as f32 / scale, y0 as f32 / scale],
        logical_size: [(x1 - x0) as f32 / scale, (y1 - y0) as f32 / scale],
        pixel_size: [x1 - x0, y1 - y0],
    })
}

/// Rewrite a group's clip rects into the layer texture's own coordinate space.
///
/// Display-list clips are authored in logical (scene) units, but they are
/// consumed as a scissor rect against the layer's device-pixel render target.
/// Translating alone would leave the rect a `scale` factor too small, so each
/// clip is both moved to the layer origin and converted to device pixels.
fn localize_clips(commands: &mut [Command], origin: [f32; 2], scale: f32) {
    let mut transforms = vec![Transform2D::identity()];
    for command in commands {
        if let Command::DrawExternalTexture {
            clip: Some(clip), ..
        } = command
        {
            clip.x -= origin[0] * scale;
            clip.y -= origin[1] * scale;
        }
        match command {
            Command::PushTransform(transform) => transforms.push(*transform),
            Command::PopTransform => {
                if transforms.len() > 1 {
                    transforms.pop();
                }
            }
            Command::PushClip(clip) => {
                clip.0 = transformed_rect_bounds(clip.0, *transforms.last().unwrap());
                clip.0.x = (clip.0.x - origin[0]) * scale;
                clip.0.y = (clip.0.y - origin[1]) * scale;
                clip.0.w *= scale;
                clip.0.h *= scale;
            }
            Command::DrawCompositeTile {
                rounded_clip: Some(clip),
                ..
            }
            | Command::DrawExternalTexture {
                rounded_clip: Some(clip),
                ..
            } => {
                clip.rect[0] -= origin[0] * scale;
                clip.rect[1] -= origin[1] * scale;
            }
            _ => {}
        }
    }
}

pub(super) fn transformed_rect_bounds(rect: Rect, transform: Transform2D) -> Rect {
    let [a, b, c, d, e, f] = transform.m;
    let points = [
        [rect.x, rect.y],
        [rect.x + rect.w, rect.y],
        [rect.x, rect.y + rect.h],
        [rect.x + rect.w, rect.y + rect.h],
    ]
    .map(|[x, y]| [a * x + c * y + e, b * x + d * y + f]);
    let min_x = points
        .iter()
        .map(|point| point[0])
        .fold(f32::INFINITY, f32::min);
    let max_x = points
        .iter()
        .map(|point| point[0])
        .fold(f32::NEG_INFINITY, f32::max);
    let min_y = points
        .iter()
        .map(|point| point[1])
        .fold(f32::INFINITY, f32::min);
    let max_y = points
        .iter()
        .map(|point| point[1])
        .fold(f32::NEG_INFINITY, f32::max);
    Rect {
        x: min_x,
        y: min_y,
        w: max_x - min_x,
        h: max_y - min_y,
    }
}

impl JagSurface {
    pub(super) fn reset_synthetic_external_texture_ids(&mut self) {
        // Effect layers are rebuilt as part of a full frame. Reusing the same
        // deterministic ID range replaces last frame's texture views instead
        // of retaining one new registration per effect per repaint. Cached
        // scroll-only frames do not enter this path and keep their views.
        self.next_synthetic_external_texture_id = SYNTHETIC_EXTERNAL_TEXTURE_ID_START;
        self.allocator.begin_frame();
        self.retained_layers.begin_frame();
        self.scroll_tiles.begin_frame();
        self.pass.clear_compositor_textures();
        self.pass.begin_composite_frame();
    }

    fn allocate_synthetic_external_texture_id(&mut self) -> ExternalTextureId {
        let id = ExternalTextureId(self.next_synthetic_external_texture_id);
        self.next_synthetic_external_texture_id =
            self.next_synthetic_external_texture_id.wrapping_add(1);
        id
    }

    fn effect_group_z(commands: &[Command]) -> Option<i32> {
        commands.iter().filter_map(Command::z_index).min()
    }

    /// Localize a group's clips and look its pixels up in the retained layers.
    ///
    /// This runs before any pass setup. A hit needs none: on a scrolling page
    /// nearly every group hits, and preparing the float pass for each one cost
    /// more than drawing the frame.
    pub(super) fn lookup_effect_group_layer(
        &mut self,
        geometry: LayerGeometry,
        mut commands: Vec<Command>,
        effect: &jag_draw::SurfaceEffect,
        text_provider: Option<&Arc<dyn jag_draw::TextProvider + Send + Sync>>,
        logical_scale: f32,
        stable_id: Option<ExternalTextureId>,
    ) -> EffectGroupLookup {
        localize_clips(&mut commands, geometry.origin, logical_scale);
        let tex_id = stable_id.unwrap_or_else(|| self.allocate_synthetic_external_texture_id());
        let images_ready = commands.iter().all(|command| match command {
            Command::DrawImage { path, .. } => {
                self.pass.is_image_ready(&crate::resolve_asset_path(path))
            }
            _ => true,
        });
        let retained_key = images_ready
            .then(|| {
                self.retained_layers.key(
                    &commands,
                    effect,
                    geometry.origin,
                    geometry.pixel_size,
                    logical_scale,
                    text_provider,
                )
            })
            .flatten();
        if let Some(key) = &retained_key
            && let Some(view) = self.retained_layers.lookup(tex_id, key)
        {
            self.pass.register_shared_external_texture(tex_id, view);
            return EffectGroupLookup::Hit(tex_id);
        }
        EffectGroupLookup::Miss(Box::new(PreparedEffectGroup {
            commands,
            tex_id,
            retained_key,
        }))
    }

    pub(super) fn rasterize_effect_group_layer(
        &mut self,
        geometry: LayerGeometry,
        prepared: PreparedEffectGroup,
        effect: jag_draw::SurfaceEffect,
        text_provider: Option<&Arc<dyn jag_draw::TextProvider + Send + Sync>>,
    ) -> Result<ExternalTextureId> {
        let PreparedEffectGroup {
            commands,
            tex_id,
            retained_key,
        } = prepared;
        let needs_text_clip = matches!(
            &effect,
            jag_draw::SurfaceEffect::MaskGroup(group)
                if group.layers.iter().any(|layer| layer.text_clip)
        );
        self.retained_layers
            .rasterized(retained_key.is_some(), geometry.pixel_size);
        let backdrop_draws = commands
            .iter()
            .filter_map(|command| match command {
                Command::BackdropFilter(draw) => {
                    let mut draw = draw.clone();
                    if let Some(clip) = &mut draw.clip {
                        clip.x -= geometry.origin[0];
                        clip.y -= geometry.origin[1];
                    }
                    Some(draw)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let group_list = DisplayList {
            viewport: Viewport {
                width: geometry.pixel_size[0],
                height: geometry.pixel_size[1],
            },
            commands,
        };

        let device_scale =
            jag_draw::logical_multiplier(self.logical_pixels, self.dpi_scale, self.ui_scale);
        let group_scene = jag_draw::upload_display_list_unified_with_scale(
            &mut self.allocator,
            &self.queue,
            &group_list,
            device_scale,
        )?;
        let group_glyphs =
            self.build_glyph_draws_from_text_draws(&group_scene.text_draws, text_provider);

        let mut group_svgs: Vec<_> = group_scene
            .svg_draws
            .iter()
            .map(|draw| {
                // Extraction has already transformed the origin. Keep that
                // translation once, while preserving the linear transform for
                // the quad geometry and physical SVG raster resolution.
                let mut transform = draw.transform;
                transform.m[4] = draw.origin[0];
                transform.m[5] = draw.origin[1];
                (
                    crate::resolve_asset_path(&draw.path),
                    [0.0, 0.0],
                    draw.size,
                    draw.style,
                    draw.z,
                    draw.opacity,
                    transform,
                    None, // no clip for opacity group internals
                    None, // no rounded clip for opacity group internals
                )
            })
            .collect();
        group_svgs.sort_by_key(|(_, _, _, _, z, _, _, _, _)| *z);

        let mut group_images: Vec<(
            std::path::PathBuf,
            [f32; 2],
            [f32; 2],
            i32,
            f32,
            Option<jag_draw::Rect>,
            Option<jag_draw::RoundedRectClipGpu>,
        )> = Vec::new();
        for draw in &group_scene.image_draws {
            let resolved_path = crate::resolve_asset_path(&draw.path);
            if let Some((_, image_width, image_height)) =
                self.pass.try_get_image_view(&resolved_path)
            {
                let (origin, size) = super::calculate_image_fit(
                    draw.origin,
                    draw.size,
                    image_width as f32,
                    image_height as f32,
                    draw.fit,
                );
                group_images.push((
                    resolved_path,
                    origin,
                    size,
                    draw.z,
                    draw.opacity,
                    None,
                    None,
                ));
            } else {
                self.pending_image_loads |= self.pass.request_image_load(&resolved_path);
            }
        }
        group_images.sort_by_key(|(_, _, _, z, _, _, _)| *z);

        let width = geometry.pixel_size[0];
        let height = geometry.pixel_size[1];
        let texture = crate::gpu_texture::create_texture_2d(
            &self.device,
            "effect-group-layer",
            crate::gpu_texture::Texture2dSpec {
                width,
                height,
                format: self.surface_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
            },
        );
        let layer_view = crate::gpu_texture::create_default_texture_view(&texture);

        let mut encoder = crate::gpu_commands::create_command_encoder(
            &self.device,
            crate::gpu_commands::CommandEncoderDescriptor {
                label: Some("effect-group-encoder"),
            },
        );
        // Shift world coordinates into this bounded layer's local pixel-aligned origin.
        let saved_scroll = self.pass.scroll_offset();
        self.pass
            .set_scroll_offset([-geometry.origin[0], -geometry.origin[1]]);
        self.pass
            .set_shadow_instances(&group_scene.shadow_instances);
        self.pass.render_unified(
            &mut encoder,
            &mut self.allocator,
            &layer_view,
            width,
            height,
            &group_scene.gpu_scene,
            &group_scene.solid_batches,
            &group_scene.transparent_gpu_scene,
            &group_scene.transparent_batches,
            &group_glyphs,
            &group_svgs,
            &group_images,
            &backdrop_draws,
            &group_scene.external_texture_draws,
            wgpu::Color::TRANSPARENT,
            backdrop_draws.is_empty(),
            &self.queue,
            false,
        );
        let text_clip_view = needs_text_clip.then(|| {
            self.render_mask_text_coverage(&mut encoder, width, height, &group_scene, &group_glyphs)
        });
        self.pass.set_scroll_offset(saved_scroll);
        self.pass.set_shadow_instances(&[]);
        let layer_view = match effect {
            jag_draw::SurfaceEffect::Opacity(_) => layer_view,
            jag_draw::SurfaceEffect::Blur(radius) => {
                self.pass
                    .blur_surface(&mut encoder, &layer_view, width, height, radius)
            }
            jag_draw::SurfaceEffect::ColorMatrix(matrix) => {
                self.pass
                    .color_filter_surface(&mut encoder, &layer_view, width, height, matrix)
            }
            jag_draw::SurfaceEffect::DropShadow(shadow) => {
                self.pass
                    .drop_shadow_surface(&mut encoder, &layer_view, width, height, shadow)
            }
            jag_draw::SurfaceEffect::Mask(mask) => self.pass.mask_surface(
                &mut encoder,
                &layer_view,
                width,
                height,
                geometry.origin,
                geometry.logical_size,
                mask,
            )?,
            jag_draw::SurfaceEffect::MaskGroup(group) => self.pass.mask_group_surface(
                &mut encoder,
                &layer_view,
                width,
                height,
                geometry.origin,
                geometry.logical_size,
                &group,
                text_clip_view.as_ref(),
            )?,
        };
        crate::gpu_commands::submit_command_encoder(&self.queue, encoder);

        let layer_view = Arc::new(layer_view);
        if let Some(key) = retained_key {
            let bytes_per_pixel = self.surface_format.block_copy_size(None).unwrap_or(16);
            let bytes = u64::from(width) * u64::from(height) * u64::from(bytes_per_pixel);
            self.retained_layers
                .insert(tex_id, key, layer_view.clone(), bytes);
        }
        self.pass
            .register_shared_external_texture(tex_id, layer_view);
        Ok(tex_id)
    }
}

#[cfg(test)]
#[path = "opacity_tests.rs"]
mod opacity_tests;

#[path = "effect_groups.rs"]
mod effect_groups;
