use crate::gpu_texture::{Texture2dSpec, create_texture_2d, upload_texture_2d};
use crate::scene::ColorLinPremul;
use crate::svg_fontdb::{parse_svg, render_svg_to_pixmap, svg_font_db};
use crate::svg_scale::RasterScaleKey;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[path = "svg_image_metrics.rs"]
mod image_metrics;
pub use image_metrics::SvgImageMetrics;
use image_metrics::collect_inline_images;
#[path = "svg_sizes.rs"]
mod sizes;
pub(crate) use sizes::intrinsic_svg_size;
#[path = "svg_workers.rs"]
mod workers;
pub use workers::SvgPreparation;

/// Pluggable provider for embedded SVG icon bytes.
///
/// Applications call [`set_builtin_svg_provider`] once at startup to
/// register a lookup function.  When the SVG renderer cannot find a
/// file on disk it falls back to this provider.
type SvgBytesProvider = fn(&Path) -> Option<&'static [u8]>;

static SVG_BYTES_PROVIDER: std::sync::OnceLock<SvgBytesProvider> = std::sync::OnceLock::new();

#[cfg(test)]
#[path = "svg_stroke_tests.rs"]
mod svg_stroke_tests;

/// Register a function that returns embedded SVG bytes for a given path.
///
/// Call this once at application startup so that chrome icons render even
/// when the `images/` directory is not next to the binary.
pub fn set_builtin_svg_provider(provider: fn(&Path) -> Option<&'static [u8]>) {
    let _ = SVG_BYTES_PROVIDER.set(provider);
}

fn builtin_svg_bytes(path: &Path) -> Option<&'static [u8]> {
    SVG_BYTES_PROVIDER.get().and_then(|f| f(path))
}

/// Inline markup stays in memory, including successive animation samples.
/// The raster cache bounds their lifetime just like disk-backed SVG assets.
pub(crate) fn svg_bytes(path: &Path) -> Option<Vec<u8>> {
    if let Some(markup) = path.to_str().and_then(|p| p.strip_prefix("inline-svg:")) {
        return Some(markup.as_bytes().to_vec());
    }
    std::fs::read(path)
        .ok()
        .or_else(|| builtin_svg_bytes(path).map(<[u8]>::to_vec))
}
pub(crate) fn svg_resource_dir(path: &Path) -> Option<PathBuf> {
    if path.to_str().is_some_and(|p| p.starts_with("inline-svg:")) {
        None
    } else {
        path.parent().map(Path::to_path_buf)
    }
}

/// Optional style overrides for SVG rendering
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SvgStyle {
    /// Override fill color (replaces all fill colors in the SVG)
    pub fill: Option<ColorLinPremul>,
    /// Override stroke color (replaces all stroke colors in the SVG)
    pub stroke: Option<ColorLinPremul>,
    /// Override stroke width (replaces all stroke widths in the SVG)
    pub stroke_width: Option<f32>,
}

impl SvgStyle {
    pub fn new() -> Self {
        Self {
            fill: None,
            stroke: None,
            stroke_width: None,
        }
    }

    pub fn with_stroke(mut self, color: ColorLinPremul) -> Self {
        self.stroke = Some(color);
        self
    }

    pub fn with_fill(mut self, color: ColorLinPremul) -> Self {
        self.fill = Some(color);
        self
    }

    pub fn with_stroke_width(mut self, width: f32) -> Self {
        self.stroke_width = Some(width);
        self
    }
}

impl Default for SvgStyle {
    fn default() -> Self {
        Self::new()
    }
}

/// Hash-friendly version of SvgStyle for cache keys
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SvgStyleKey {
    fill: Option<[u8; 4]>,
    stroke: Option<[u8; 4]>,
    stroke_width_bits: Option<u32>,
}

impl From<SvgStyle> for SvgStyleKey {
    fn from(style: SvgStyle) -> Self {
        Self {
            fill: style.fill.map(|c| {
                let rgba = c.to_srgba_u8();
                [rgba[0], rgba[1], rgba[2], rgba[3]]
            }),
            stroke: style.stroke.map(|c| {
                let rgba = c.to_srgba_u8();
                [rgba[0], rgba[1], rgba[2], rgba[3]]
            }),
            stroke_width_bits: style.stroke_width.map(|w| w.to_bits()),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct CacheKey {
    path: PathBuf,
    stamp: Option<crate::AssetStamp>,
    scale: RasterScaleKey,
    style: SvgStyleKey,
}

impl CacheKey {
    fn new(path: &Path, scale: RasterScaleKey, style: SvgStyle) -> Self {
        Self {
            path: path.to_path_buf(),
            stamp: crate::AssetStamp::read(path),
            scale,
            style: style.into(),
        }
    }
}

type OffscreenIntrinsicSizes = HashMap<(PathBuf, crate::AssetStamp), Option<(u32, u32)>>;

struct CacheEntry {
    tex: std::sync::Arc<wgpu::Texture>,
    width: u32,
    height: u32,
    intrinsic_size: (u32, u32),
    images: HashMap<String, SvgImageMetrics>,
    last_tick: u64,
    bytes: usize,
}

/// Simple SVG rasterization cache backed by usvg+resvg, with LRU eviction.
///
/// Notes:
/// - Animated SVG (SMIL/CSS/JS) is not supported; files are rasterized as-is.
/// - External resources referenced by relative hrefs are resolved from the SVG's directory.
pub struct SvgRasterCache {
    device: Arc<wgpu::Device>,
    // LRU state
    map: HashMap<CacheKey, CacheEntry>,
    offscreen_sizes: OffscreenIntrinsicSizes,
    lru: VecDeque<CacheKey>,
    current_tick: u64,
    // guardrails
    max_bytes: usize,
    total_bytes: usize,
    max_tex_size: u32,
    drawn: u64,
}

impl SvgRasterCache {
    pub fn new(device: Arc<wgpu::Device>) -> Self {
        // Conservative default budget: 128 MiB for cached rasters
        let max_bytes = 128 * 1024 * 1024;
        let limits = device.limits();
        let max_tex_size = limits.max_texture_dimension_2d;
        Self {
            device,
            map: HashMap::new(),
            offscreen_sizes: HashMap::new(),
            drawn: 0,
            lru: VecDeque::new(),
            current_tick: 0,
            max_bytes,
            total_bytes: 0,
            max_tex_size,
        }
    }

    pub fn set_max_bytes(&mut self, bytes: usize) {
        self.max_bytes = bytes;
        self.evict_if_needed();
    }

    fn touch(&mut self, key: &CacheKey) {
        self.current_tick = self.current_tick.wrapping_add(1);
        if let Some(entry) = self.map.get_mut(key) {
            entry.last_tick = self.current_tick;
        }
        // update LRU order: move key to back
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            let k = self.lru.remove(pos).unwrap();
            self.lru.push_back(k);
        }
    }

    fn insert(&mut self, key: CacheKey, entry: CacheEntry) {
        self.current_tick = self.current_tick.wrapping_add(1);
        self.total_bytes += entry.bytes;
        workers::raster_stored(&key);
        self.map.insert(key.clone(), entry);
        self.lru.push_back(key);
        self.evict_if_needed();
    }

    fn evict_if_needed(&mut self) {
        while self.total_bytes > self.max_bytes {
            if let Some(old_key) = self.lru.pop_front() {
                if let Some(entry) = self.map.remove(&old_key) {
                    workers::raster_dropped(&old_key);
                    self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
                    // dropping `entry.tex` releases GPU memory eventually
                }
            } else {
                break;
            }
        }
    }

    fn cached(&self, path: &Path) -> Option<&CacheEntry> {
        let stamp = crate::AssetStamp::read(path);
        let style = SvgStyleKey::from(SvgStyle::default());
        self.map.iter().find_map(|(key, entry)| {
            (key.path == path && key.stamp == stamp && key.style == style).then_some(entry)
        })
    }

    /// Intrinsic size of the current file after a successful unstyled rasterization.
    pub fn cached_intrinsic_size(&self, path: &Path) -> Option<(u32, u32)> {
        self.cached(path).map(|entry| entry.intrinsic_size)
    }

    /// Bounds and intrinsic size of an image accepted by the inline SVG rasterizer.
    pub fn cached_inline_image(
        &self,
        path: &Path,
        id: &str,
    ) -> Option<((u32, u32), SvgImageMetrics)> {
        let entry = self.cached(path)?;
        Some((entry.intrinsic_size, *entry.images.get(id)?))
    }

    /// Parse a clipped SVG's intrinsic size without drawing it or following its image references.
    pub fn offscreen_intrinsic_size(&mut self, path: &Path) -> Option<(u32, u32)> {
        if let Some(size) = self.cached_intrinsic_size(path) {
            return Some(size);
        }
        let key = (path.to_owned(), crate::AssetStamp::read(path)?);
        if let Some(size) = self.offscreen_sizes.get(&key) {
            return *size;
        }
        let options = usvg::Options {
            image_href_resolver: usvg::ImageHrefResolver {
                resolve_data: Box::new(|_, _, _| None),
                resolve_string: Box::new(|_, _| None),
            },
            ..Default::default()
        };
        let size = std::fs::read(path)
            .ok()
            .and_then(|data| usvg::Tree::from_data(&data, &options).ok())
            .map(|tree| intrinsic_size(&tree));
        if self.offscreen_sizes.len() >= 256 {
            self.offscreen_sizes.clear();
        }
        self.offscreen_sizes.insert(key, size);
        size
    }

    /// SVGs drawn by this cache's own thread, not by a worker beforehand.
    pub fn drawn(&self) -> u64 {
        self.drawn
    }

    /// Rasterize (or fetch from cache) an SVG file to an RGBA8 sRGB texture for a given scale.
    /// Returns a cloneable `wgpu::Texture` and its dimensions.
    /// Optional style parameter allows overriding fill, stroke, and stroke-width.
    pub fn get_or_rasterize(
        &mut self,
        path: &Path,
        scale: f32,
        style: SvgStyle,
        queue: &wgpu::Queue,
    ) -> Option<(std::sync::Arc<wgpu::Texture>, u32, u32)> {
        let scale_b = RasterScaleKey::from_scale(scale)?;
        let key = CacheKey::new(path, scale_b, style);
        if self.map.contains_key(&key) {
            self.touch(&key);
            let e = self.map.get(&key).unwrap();
            return Some((e.tex.clone(), e.width, e.height));
        }

        let raster = match workers::take(&key) {
            Some(raster) => raster,
            None => {
                self.drawn += 1;
                SvgRaster::draw(path, scale_b, style, self.max_tex_size)?
            }
        };
        let (w, h) = (raster.width, raster.height);
        if w.max(h) > self.max_tex_size {
            return None;
        }

        let tex = create_texture_2d(
            &self.device,
            "svg-raster",
            Texture2dSpec {
                width: w,
                height: h,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            },
        );
        upload_texture_2d(queue, &tex, [0, 0], [w, h], w * 4, &raster.rgba);

        let bytes = (w as usize) * (h as usize) * 4;
        let tex_arc = Arc::new(tex);
        let entry = CacheEntry {
            tex: tex_arc.clone(),
            width: w,
            height: h,
            intrinsic_size: raster.intrinsic_size,
            images: raster.images,
            last_tick: self.current_tick,
            bytes,
        };
        self.insert(key, entry);
        Some((tex_arc, w, h))
    }
}

impl Drop for SvgRasterCache {
    fn drop(&mut self) {
        self.map.keys().for_each(workers::raster_dropped);
    }
}

/// Pixels ready to upload, with what the document says about itself.
struct SvgRaster {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    intrinsic_size: (u32, u32),
    images: HashMap<String, SvgImageMetrics>,
}

impl SvgRaster {
    fn draw(path: &Path, scale: RasterScaleKey, style: SvgStyle, max_size: u32) -> Option<Self> {
        let data = svg_source(path, style)?;
        // `<text>` glyphs resolve through the shared SVG font database (system
        // fonts plus any host-registered fallback) so chart labels render even
        // where system fonts are absent.
        let (pixmap, tree) = render_svg_to_pixmap(
            &data,
            scale.as_f32(),
            &svg_font_db(),
            svg_resource_dir(path),
            max_size,
        )?;
        let mut images = HashMap::new();
        if path.to_str().is_some_and(|source| {
            source.starts_with("inline-svg:") && source.contains("elementtiming")
        }) {
            collect_inline_images(tree.root(), &mut images);
        }
        Some(Self {
            // tiny-skia premultiplies in sRGB space. The GPU samples this sRGB
            // texture in linear light, so first undo that premultiplication, then
            // premultiply in linear light and encode for the texture. This also
            // makes bilinear filtering preserve color across transparent edges.
            rgba: crate::svg_pixels::rgba(pixmap.pixels()),
            width: pixmap.width(),
            height: pixmap.height(),
            intrinsic_size: intrinsic_size(&tree),
            images,
        })
    }
}

/// SVG data with its style overrides. Prefer the actual file on disk when it
/// exists, falling back to built-in embedded bytes for chrome icons that may
/// not have a corresponding file (e.g. bare "icon.svg" names).
fn svg_source(path: &Path, style: SvgStyle) -> Option<Vec<u8>> {
    let data = svg_bytes(path)?;
    if style.fill.is_some() || style.stroke.is_some() || style.stroke_width.is_some() {
        return apply_style_overrides_to_xml(&data, style);
    }
    Some(data)
}

fn intrinsic_size(tree: &usvg::Tree) -> (u32, u32) {
    let size = tree.size().to_int_size();
    (size.width().max(1), size.height().max(1))
}

/// Apply style overrides by modifying the SVG XML
/// This replaces stroke="currentColor", fill colors, and stroke-width attributes
fn apply_style_overrides_to_xml(data: &[u8], style: SvgStyle) -> Option<Vec<u8>> {
    let mut svg_str = String::from_utf8(data.to_vec()).ok()?;

    // Replace stroke color
    if let Some(stroke_color) = style.stroke {
        let rgba = stroke_color.to_srgba_u8();
        let hex_color = format!("#{:02x}{:02x}{:02x}", rgba[0], rgba[1], rgba[2]);

        // Replace stroke="currentColor" with the actual color
        svg_str = svg_str.replace(
            "stroke=\"currentColor\"",
            &format!("stroke=\"{}\"", hex_color),
        );
        svg_str = svg_str.replace("stroke='currentColor'", &format!("stroke='{}'", hex_color));
    }

    // Replace ALL fill colors with the override color.
    // Two steps: (1) set fill on the root <svg> element so paths without
    // an explicit fill attribute inherit it (SVG defaults to black),
    // and (2) replace all existing fill="..." values (except "none").
    if let Some(fill_color) = style.fill {
        let rgba = fill_color.to_srgba_u8();
        let hex_color = format!("#{:02x}{:02x}{:02x}", rgba[0], rgba[1], rgba[2]);

        // Step 1: Inject fill on the root <svg> element for inheritance.
        // This handles paths that have no explicit fill attribute (SVG
        // defaults to black). Only inject if the <svg> tag doesn't already
        // have a fill attribute — otherwise we'd create a duplicate.
        if let Some(svg_start) = svg_str.find("<svg ") {
            let tag_end = svg_str[svg_start..].find('>').unwrap_or(svg_str.len());
            let svg_tag = &svg_str[svg_start..svg_start + tag_end];
            if !svg_tag.contains("fill=") {
                svg_str.insert_str(svg_start + 5, &format!("fill=\"{}\" ", hex_color));
            }
        }

        // Step 2: Replace all explicit fill="..." values (except "none").
        let mut result = String::new();
        let mut remaining = svg_str.as_str();

        while let Some(start) = remaining.find("fill=\"") {
            result.push_str(&remaining[..start]);
            let after_attr = &remaining[start + 6..]; // skip `fill="`
            if let Some(end_pos) = after_attr.find('"') {
                let old_val = &after_attr[..end_pos];
                if old_val == "none" {
                    result.push_str("fill=\"none\"");
                } else {
                    result.push_str(&format!("fill=\"{}\"", hex_color));
                }
                remaining = &after_attr[end_pos + 1..]; // skip past closing quote
            } else {
                result.push_str("fill=\"");
                result.push_str(after_attr);
                break;
            }
        }
        result.push_str(remaining);
        svg_str = result;
    }

    // Replace stroke-width - handle all occurrences
    if let Some(width) = style.stroke_width {
        // Replace all stroke-width attributes
        let mut result = String::new();
        let mut remaining = svg_str.as_str();

        while let Some(start) = remaining.find("stroke-width=\"") {
            // Add everything before stroke-width
            result.push_str(&remaining[..start]);
            result.push_str("stroke-width=\"");

            // Find the end quote
            let after_attr = &remaining[start + 14..];
            if let Some(end_pos) = after_attr.find('"') {
                // Add the new width value
                result.push_str(&width.to_string());
                // Continue from after the closing quote
                remaining = &after_attr[end_pos..];
            } else {
                // Malformed SVG, just copy the rest
                result.push_str(after_attr);
                break;
            }
        }
        // Add any remaining content
        result.push_str(remaining);
        svg_str = result;
    }

    Some(svg_str.into_bytes())
}
