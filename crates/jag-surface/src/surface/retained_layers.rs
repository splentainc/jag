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
    /// Pixel revisions of sampled textures, in draw order. Their ids are only
    /// frame-local names, so the commands and effect carry a cleared id.
    children: Vec<u64>,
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

const CLEARED_ID: ExternalTextureId = ExternalTextureId(0);

struct Entry {
    key: LayerKey,
    view: Arc<wgpu::TextureView>,
    bytes: u64,
    charge: u64,
    used: u64,
}

#[derive(Default)]
pub(super) struct RetainedLayers {
    /// Pixels by revision. Ids shift when a layer appears or disappears, so
    /// lookup matches content and `owners` is only the first guess.
    entries: HashMap<u64, Entry>,
    owners: HashMap<ExternalTextureId, u64>,
    /// Revisions an id moved away from; dropped unless another id used them.
    superseded: Vec<u64>,
    frame_start: u64,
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
        for revision in std::mem::take(&mut self.superseded) {
            if !self.used_this_frame(revision) {
                self.remove(revision);
            }
        }
        self.frame_start = self.clock;
        self.budget.begin_frame();
        // Content lookup still finds pixels whose id was not drawn last frame.
        self.owners.retain(|id, _| self.current.contains_key(id));
        self.current.clear();
        self.stats = Default::default();
    }

    pub fn clear(&mut self) {
        self.budget.clear();
        self.entries.clear();
        self.owners.clear();
        self.superseded.clear();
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
    /// device-pixel phase in the key, so reuse never blurs text or SVG edges.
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
                children.push(*self.current.get(&mask.texture_id)?);
                let mut mask = local_mask(*mask, origin);
                mask.texture_id = CLEARED_ID;
                SurfaceEffect::Mask(mask)
            }
            SurfaceEffect::MaskGroup(group) => {
                let mut group = group.clone();
                for layer in &mut group.layers {
                    children.push(*self.current.get(&layer.mask.texture_id)?);
                    layer.mask = local_mask(layer.mask, origin);
                    layer.mask.texture_id = CLEARED_ID;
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
                // The command itself carries the complete source. No file stamp
                // exists for inline XML. Exclude external resources and fonts.
                Command::DrawSvg {
                    path, transform, ..
                } if path.to_str().is_some_and(|s| {
                    s.starts_with("inline-svg:")
                        && !s.contains("href")
                        && !s.contains("<text")
                        && !s.contains("<image")
                }) =>
                {
                    transform
                }
                Command::DrawSvg {
                    path, transform, ..
                }
                | Command::DrawImage {
                    path, transform, ..
                } => {
                    let path = crate::resolve_asset_path(path);
                    assets.push((path.clone(), jag_draw::AssetStamp::read(&path)?));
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
                Command::DrawRect { transform, .. }
                | Command::DrawRoundedRect { transform, .. }
                | Command::StrokeRect { transform, .. }
                | Command::StrokeRoundedRect { transform, .. }
                | Command::DrawEllipse { transform, .. }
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
                    children.push(*self.current.get(texture_id)?);
                    *texture_id = CLEARED_ID;
                    if transform.m[..4] == [1.0, 0.0, 0.0, 1.0] {
                        rect.x += transform.m[4] - origin[0];
                        rect.y += transform.m[5] - origin[1];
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
                    children.push(*self.current.get(texture_id)?);
                    *texture_id = CLEARED_ID;
                    rect.x -= origin[0];
                    rect.y -= origin[1];
                    continue;
                }
                Command::DrawProjectedTexture {
                    texture_id,
                    bounds,
                    quad,
                    ..
                } => {
                    children.push(*self.current.get(texture_id)?);
                    *texture_id = CLEARED_ID;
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
            transform.m[4] -= origin[0];
            transform.m[5] -= origin[1];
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
        let matches = |revision: &u64| self.entries.get(revision).is_some_and(|e| e.key == *key);
        let revision = self
            .owners
            .get(&id)
            .copied()
            .filter(matches)
            .or_else(|| self.entries.keys().copied().find(matches))?;
        self.own(id, revision);
        self.clock += 1;
        let entry = self.entries.get_mut(&revision)?;
        self.budget.observe(id, entry.charge);
        entry.used = self.clock;
        self.current.insert(id, revision);
        self.stats.hits += 1;
        self.stats.reused_pixels += u64::from(key.pixels[0]) * u64::from(key.pixels[1]);
        Some(entry.view.clone())
    }

    fn own(&mut self, id: ExternalTextureId, revision: u64) {
        if let Some(old) = self.owners.insert(id, revision)
            && old != revision
        {
            self.superseded.push(old);
        }
    }

    fn used_this_frame(&self, revision: u64) -> bool {
        self.entries
            .get(&revision)
            .is_some_and(|e| e.used > self.frame_start)
    }

    fn remove(&mut self, revision: u64) {
        if let Some(old) = self.entries.remove(&revision) {
            self.resident -= old.bytes;
            self.budget_usage -= old.charge;
        }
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
        self.current.remove(&id);
        let charge = bytes.max(MIN_ENTRY_CHARGE);
        self.budget.observe(id, charge);
        let budget = self.budget.bytes();
        if charge > budget {
            return;
        }
        // This id's previous pixels are replaced, so they go before live layers.
        self.superseded.extend(self.owners.remove(&id));
        while self.budget_usage > budget - charge {
            if let Some(index) = self
                .superseded
                .iter()
                .position(|revision| !self.used_this_frame(*revision))
            {
                let old = self.superseded.swap_remove(index);
                self.remove(old);
                continue;
            }
            let Some(old) = self
                .entries
                .iter()
                // A frame which exceeds the budget must still reuse its
                // resident subset. Evicting tiles already used this frame
                // makes a sequential scan redraw the entire set every time.
                .filter(|(_, e)| e.used <= self.frame_start)
                .min_by_key(|(_, e)| e.used)
                .map(|(revision, _)| *revision)
            else {
                return;
            };
            self.remove(old);
            self.stats.evictions += 1;
        }
        self.clock += 1;
        self.revision += 1;
        self.owners.insert(id, self.revision);
        self.current.insert(id, self.revision);
        self.resident += bytes;
        self.budget_usage += charge;
        self.entries.insert(
            self.revision,
            Entry {
                key,
                view,
                bytes,
                charge,
                used: self.clock,
            },
        );
    }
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

#[test]
fn inline_artwork_reuses_only_identical_self_contained_sources() {
    let mut layers = RetainedLayers::default();
    layers.set_budget(1024 * 1024);
    let key = |source: &str| {
        layers.key(
            &[Command::DrawSvg {
                path: format!("inline-svg:<svg>{source}</svg>").into(),
                origin: [0.; 2],
                max_size: [24.; 2],
                style: None,
                z: 0,
                transform: jag_draw::Transform2D::translate(0., 0.),
            }],
            &SurfaceEffect::Opacity(1.),
            [0.; 2],
            [24; 2],
            1.,
            None,
        )
    };
    let first = key("<rect/>").unwrap();
    assert!(first == key("<rect/>").unwrap());
    assert!(first != key("<circle/>").unwrap());
    assert!(key("<image href='a.png'/>").is_none());
}
