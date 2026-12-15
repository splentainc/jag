//! Bounded retention of isolated surfaces. Keys describe pixels in layer-local
//! coordinates; placement and group opacity remain composition properties.
use std::{collections::HashMap, sync::Arc};

use jag_draw::{Command, ExternalTextureId, SurfaceEffect, TextProvider, wgpu};

#[path = "retained_budget.rs"]
mod retained_budget;
use retained_budget::RetainedBudget;

// Tiny clip/scroll tiles still consume handles and cache bookkeeping. Charge
// at least one 4 KiB slot instead of limiting every view to 128 textures.
const MIN_ENTRY_CHARGE: u64 = 4096;

#[derive(Clone, Copy, Debug, Default)]
pub struct RetainedLayerStats {
    pub hits: u64,
    pub misses: u64,
    pub bypassed: u64,
    pub rasterized_pixels: u64,
    pub reused_pixels: u64,
    pub resident_bytes: u64,
    pub budget_usage_bytes: u64,
    pub evictions: u64,
}

pub(super) struct LayerKey {
    commands: Vec<Command>,
    effect: SurfaceEffect,
    pixels: [u32; 2],
    scale: f32,
    provider: Option<Arc<dyn TextProvider + Send + Sync>>,
    font_tag: u64,
    children: Vec<(ExternalTextureId, u64)>,
    assets: Vec<(std::path::PathBuf, jag_draw::AssetStamp)>,
}

impl PartialEq for LayerKey {
    fn eq(&self, other: &Self) -> bool {
        self.pixels == other.pixels
            && self.scale == other.scale
            && self.font_tag == other.font_tag
            && self.effect == other.effect
            && self.children == other.children
            && self.assets == other.assets
            && match (&self.provider, &other.provider) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
            && self.commands == other.commands
    }
}

struct Entry {
    key: LayerKey,
    view: Arc<wgpu::TextureView>,
    bytes: u64,
    charge: u64,
    revision: u64,
    used: u64,
}

#[derive(Default)]
pub(super) struct RetainedLayers {
    entries: HashMap<ExternalTextureId, Entry>,
    current: HashMap<ExternalTextureId, u64>,
    budget: RetainedBudget,
    resident: u64,
    budget_usage: u64,
    clock: u64,
    revision: u64,
    stats: RetainedLayerStats,
}

impl RetainedLayers {
    pub fn is_enabled(&self) -> bool {
        self.budget.bytes() != 0
    }
    pub fn external_revision(&mut self, id: ExternalTextureId, revision: u64) {
        self.current.insert(id, revision);
    }

    pub fn begin_frame(&mut self) {
        self.budget.begin_frame();
        self.current.clear();
        self.stats = Default::default();
        // Eviction otherwise only runs on insert, so a budget that came down
        // would keep its old residency until something new was rasterized.
        let budget = self.budget.bytes();
        while self.budget_usage > budget {
            let Some(old_id) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(id, _)| *id)
            else {
                break;
            };
            let old = self.entries.remove(&old_id).unwrap();
            self.resident -= old.bytes;
            self.budget_usage -= old.charge;
        }
    }

    pub fn clear(&mut self) {
        self.budget.clear();
        self.entries.clear();
        self.current.clear();
        self.resident = 0;
        self.budget_usage = 0;
    }

    pub fn set_budget(&mut self, bytes: u64) {
        self.budget.set(bytes);
        self.clear();
    }

    pub fn stats(&self) -> RetainedLayerStats {
        RetainedLayerStats {
            resident_bytes: self.resident,
            budget_usage_bytes: self.budget_usage,
            ..self.stats
        }
    }

    /// Clips have already been localized to the render target. Keep fractional
    /// device-pixel phase in the key, so reuse never blurs text or SVG edges,
    /// but only to [`device_phase`]'s precision.
    pub fn key(
        &self,
        commands: &[Command],
        effect: &SurfaceEffect,
        origin: [f32; 2],
        pixels: [u32; 2],
        scale: f32,
        provider: Option<&Arc<dyn TextProvider + Send + Sync>>,
    ) -> Option<LayerKey> {
        if self.budget.bytes() == 0 || commands.len() > 4096 {
            return None;
        }
        let mut children = Vec::new();
        let effect = match effect {
            SurfaceEffect::Opacity(_) => SurfaceEffect::Opacity(1.0),
            SurfaceEffect::Blur(_)
            | SurfaceEffect::ColorMatrix(_)
            | SurfaceEffect::DropShadow(_) => effect.clone(),
            SurfaceEffect::Mask(mask) => {
                children.push((mask.texture_id, *self.current.get(&mask.texture_id)?));
                SurfaceEffect::Mask(local_mask(*mask, origin))
            }
            SurfaceEffect::MaskGroup(group) => {
                let mut group = group.clone();
                for layer in &mut group.layers {
                    children.push((
                        layer.mask.texture_id,
                        *self.current.get(&layer.mask.texture_id)?,
                    ));
                    layer.mask = local_mask(layer.mask, origin);
                }
                SurfaceEffect::MaskGroup(group)
            }
        };
        // Clips have already been localized, and every draw carries its full
        // transform. The structural transform stack has no remaining pixel
        // meaning here. Including it invalidates fixed-position opacity layers
        // whenever their scrolling ancestor moves, despite identical pixels.
        let mut commands: Vec<_> = commands
            .iter()
            .filter(|command| {
                !matches!(
                    command,
                    Command::PushTransform(_)
                        | Command::PopTransform
                        | Command::HitRegionRect { .. }
                        | Command::HitRegionRoundedRect { .. }
                        | Command::HitRegionEllipse { .. }
                )
            })
            .cloned()
            .collect();
        let mut has_text = false;
        let mut assets = Vec::new();
        for command in &mut commands {
            let transform = match command {
                Command::DrawSvg {
                    path, transform, ..
                }
                | Command::DrawImage {
                    path, transform, ..
                } => {
                    // Inline markup is its own content and the command carries all
                    // of it, so another animation sample is another key. Only a
                    // file can change behind an unchanged command.
                    if !is_inline_svg(path) {
                        let path = crate::resolve_asset_path(path);
                        assets.push((path.clone(), jag_draw::AssetStamp::read(&path)?));
                    }
                    transform
                }
                Command::DrawText {
                    transform,
                    dynamic: false,
                    ..
                }
                | Command::DrawHyperlink { transform, .. } => {
                    has_text = true;
                    transform
                }
                Command::DrawRect {
                    rect, transform, ..
                }
                | Command::StrokeRect {
                    rect, transform, ..
                }
                | Command::DrawRoundedRect {
                    rrect: jag_draw::RoundedRect { rect, .. },
                    transform,
                    ..
                }
                | Command::StrokeRoundedRect {
                    rrect: jag_draw::RoundedRect { rect, .. },
                    transform,
                    ..
                } => {
                    // A scrollbar thumb's own rect carries the same noise.
                    if transform.m[..4] == [1.0, 0.0, 0.0, 1.0] {
                        rect.x = device_phase(rect.x, scale);
                        rect.y = device_phase(rect.y, scale);
                    }
                    transform
                }
                Command::DrawEllipse { transform, .. }
                | Command::FillPath { transform, .. }
                | Command::StrokePath { transform, .. }
                | Command::BoxShadow { transform, .. }
                | Command::HitRegionRect { transform, .. }
                | Command::HitRegionRoundedRect { transform, .. }
                | Command::HitRegionEllipse { transform, .. }
                | Command::PushTransform(transform) => transform,
                Command::DrawExternalTexture {
                    texture_id,
                    transform,
                    rect,
                    ..
                } => {
                    // Only a child produced by this compositor in this frame
                    // has a trustworthy revision. Video/canvas textures bypass.
                    children.push((*texture_id, *self.current.get(texture_id)?));
                    if transform.m[..4] == [1.0, 0.0, 0.0, 1.0] {
                        rect.x = device_phase(rect.x + transform.m[4] - origin[0], scale);
                        rect.y = device_phase(rect.y + transform.m[5] - origin[1], scale);
                        transform.m[4] = 0.0;
                        transform.m[5] = 0.0;
                        continue;
                    }
                    transform
                }
                Command::PushClip(clip) => {
                    // Localized scissors cannot affect pixels outside this
                    // render target. A larger ancestor clip moves in local
                    // coordinates during scroll, but must not invalidate an
                    // otherwise unchanged, fully visible layer.
                    let right = (clip.0.x + clip.0.w).clamp(0.0, pixels[0] as f32);
                    let bottom = (clip.0.y + clip.0.h).clamp(0.0, pixels[1] as f32);
                    clip.0.x = clip.0.x.clamp(0.0, pixels[0] as f32);
                    clip.0.y = clip.0.y.clamp(0.0, pixels[1] as f32);
                    clip.0.w = (right - clip.0.x).max(0.0);
                    clip.0.h = (bottom - clip.0.y).max(0.0);
                    continue;
                }
                Command::PopClip | Command::PopTransform | Command::ScrollClipRadii(_) => continue,
                Command::DrawCompositeTile {
                    texture_id, rect, ..
                } => {
                    children.push((*texture_id, *self.current.get(texture_id)?));
                    rect.x = device_phase(rect.x - origin[0], scale);
                    rect.y = device_phase(rect.y - origin[1], scale);
                    continue;
                }
                Command::DrawProjectedTexture {
                    texture_id,
                    bounds,
                    quad,
                    ..
                } => {
                    children.push((*texture_id, *self.current.get(texture_id)?));
                    bounds.x -= origin[0];
                    bounds.y -= origin[1];
                    for point in quad {
                        point[0] -= origin[0] * point[3];
                        point[1] -= origin[1] * point[3];
                    }
                    continue;
                }
                // File-backed images/SVGs need decode/asset revisions before
                // they can be retained. Never freeze async loads or HMR assets.
                _ => return None,
            };
            transform.m[4] = device_phase(transform.m[4] - origin[0], scale);
            transform.m[5] = device_phase(transform.m[5] - origin[1], scale);
        }
        let provider = if has_text { provider.cloned() } else { None };
        let font_tag = provider.as_ref().map_or(0, |p| p.cache_tag());
        Some(LayerKey {
            commands,
            effect,
            pixels,
            scale,
            provider,
            font_tag,
            children,
            assets,
        })
    }

    pub fn lookup(
        &mut self,
        id: ExternalTextureId,
        key: &LayerKey,
    ) -> Option<Arc<wgpu::TextureView>> {
        let entry = self.entries.get_mut(&id)?;
        if entry.key != *key {
            return None;
        }
        self.budget.observe(id, entry.charge);
        self.clock += 1;
        entry.used = self.clock;
        self.current.insert(id, entry.revision);
        self.stats.hits += 1;
        self.stats.reused_pixels += u64::from(key.pixels[0]) * u64::from(key.pixels[1]);
        Some(entry.view.clone())
    }

    pub fn rasterized(&mut self, eligible: bool, pixels: [u32; 2]) {
        if eligible {
            self.stats.misses += 1;
        } else {
            self.stats.bypassed += 1;
        }
        self.stats.rasterized_pixels += u64::from(pixels[0]) * u64::from(pixels[1]);
    }

    pub fn insert(
        &mut self,
        id: ExternalTextureId,
        key: LayerKey,
        view: Arc<wgpu::TextureView>,
        bytes: u64,
    ) {
        if let Some(old) = self.entries.remove(&id) {
            self.resident -= old.bytes;
            self.budget_usage -= old.charge;
        }
        self.current.remove(&id);
        let charge = bytes.max(MIN_ENTRY_CHARGE);
        self.budget.observe(id, charge);
        let budget = self.budget.bytes();
        if charge > budget {
            return;
        }
        while self.budget_usage > budget - charge {
            let Some(old_id) = self
                .entries
                .iter()
                // A frame which exceeds the budget must still reuse its
                // resident subset. Evicting tiles already used this frame
                // makes a sequential scan redraw the entire set every time.
                .filter(|(id, _)| !self.current.contains_key(id))
                .min_by_key(|(_, e)| e.used)
                .map(|(id, _)| *id)
            else {
                return;
            };
            let old = self.entries.remove(&old_id).unwrap();
            self.resident -= old.bytes;
            self.budget_usage -= old.charge;
            self.stats.evictions += 1;
        }
        self.clock += 1;
        self.revision += 1;
        self.current.insert(id, self.revision);
        self.resident += bytes;
        self.budget_usage += charge;
        self.entries.insert(
            id,
            Entry {
                key,
                view,
                bytes,
                charge,
                revision: self.revision,
                used: self.clock,
            },
        );
    }
}

/// A layer-local offset, to 1/16 of a device pixel.
///
/// Scroll tiles hold page content, but its offsets are recomputed in f32 from
/// each frame's scroll position, so an unchanged tile comes back a few ULPs
/// away (-272.5333 one frame, -272.5334 the next). Compared exactly, a finger
/// scroll, which lands on a new sub-pixel position every frame, missed nearly
/// every tile and redrew a screenful of pixels per frame. A phase difference
/// below 1/16 of a device pixel is invisible; anything larger still redraws.
fn device_phase(offset: f32, scale: f32) -> f32 {
    let steps = scale * 16.0;
    (offset * steps).round() / steps
}

/// SVG drawn from markup held in the command's path, not from a file.
fn is_inline_svg(path: &std::path::Path) -> bool {
    path.to_str()
        .is_some_and(|path| path.starts_with("inline-svg:"))
}

// Convert the world-to-local sampling transform into surface-local coordinates.
// Every sampling input and the immutable texture revision participates in reuse.
fn local_mask(mut mask: jag_draw::MaskEffect, origin: [f32; 2]) -> jag_draw::MaskEffect {
    mask.rect.x -= origin[0];
    mask.rect.y -= origin[1];
    if let Some(mapping) = &mut mask.mapping {
        let [a, b, c, d, e, f] = mapping.inverse_transform;
        mapping.inverse_transform = [
            a,
            b,
            c,
            d,
            e + a * origin[0] + c * origin[1],
            f + b * origin[0] + d * origin[1],
        ];
    }
    mask
}
