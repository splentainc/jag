//! One render's glyph atlas: row packing, lazy row growth and a single upload.
//!
//! The atlas keeps a fixed width and allocates rows only as a render's visible
//! glyphs need them. UVs use the current height, so growth preserves
//! full-resolution masks. A render packs its glyph masks from (0,0) into a CPU
//! image and uploads the packed region once.
use super::PassManager;
use crate::gpu_texture::upload_texture_2d;

/// Width of the glyph atlas each `PassManager` owns, and the most rows it may
/// grow to. The atlas only holds one render's glyphs — at most a screen of
/// text. On phones a full 2048² RGBA8 atlas is 16 MB instead of 64 MB, and web
/// composition keeps two pass managers alive.
pub(crate) const TEXT_ATLAS_SIZE: u32 = if cfg!(any(target_os = "android", target_os = "ios")) {
    2048
} else {
    4096
};

/// Left-to-right row packing of one render's glyph masks.
#[derive(Default)]
pub(super) struct AtlasPacker {
    /// Rows the atlas texture has; `place` never goes past them.
    rows: u32,
    cursor_x: u32,
    cursor_y: u32,
    row_height: u32,
    pub(super) max_x: u32,
    pub(super) max_y: u32,
    /// Glyphs that did not fit and were not drawn.
    dropped: u32,
}

/// Renders that overflowed the atlas, for throttling the warning.
static OVERFLOWED_RENDERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl AtlasPacker {
    /// A packer for an atlas texture `rows` tall.
    pub(super) fn for_rows(rows: u32) -> Self {
        Self {
            rows,
            ..Self::default()
        }
    }

    /// Where a `w`×`h` glyph goes, or `None` once the atlas is full; that
    /// glyph is then skipped (and counted) rather than written past the texture.
    pub(super) fn place(&mut self, w: u32, h: u32) -> Option<[u32; 2]> {
        self.place_within(TEXT_ATLAS_SIZE, self.rows, w, h)
    }

    /// `place` for an atlas `size` pixels square.
    #[cfg(test)]
    fn place_in(&mut self, size: u32, w: u32, h: u32) -> Option<[u32; 2]> {
        self.place_within(size, size, w, h)
    }

    /// `place` for an atlas `width`×`height`. A glyph that exactly fills the
    /// rest of a row or column fits.
    fn place_within(&mut self, width: u32, height: u32, w: u32, h: u32) -> Option<[u32; 2]> {
        if w > width || h > height {
            self.dropped += 1;
            return None;
        }
        if self.cursor_x + w > width {
            self.cursor_x = 0;
            self.cursor_y += self.row_height;
            self.row_height = 0;
        }
        if self.cursor_y + h > height {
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
    pub(super) fn report_dropped(&self) {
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

    /// UVs of a placed glyph in an atlas texture `rows` tall.
    pub(super) fn uv(at: [u32; 2], w: u32, h: u32, rows: u32) -> [f32; 4] {
        let width = TEXT_ATLAS_SIZE as f32;
        let rows = rows as f32;
        [
            at[0] as f32 / width,
            at[1] as f32 / rows,
            (at[0] + w) as f32 / width,
            (at[1] + h) as f32 / rows,
        ]
    }
}

/// Rows of atlas texture these glyphs need, as a power of two. The packer
/// lays them out, so growth can never disagree with where glyphs are placed.
fn required_rows(sizes: impl Iterator<Item = [u32; 2]>) -> u32 {
    let mut packer = AtlasPacker::for_rows(TEXT_ATLAS_SIZE);
    for [w, h] in sizes {
        packer.place(w, h);
    }
    packer.max_y.max(1).next_power_of_two().min(TEXT_ATLAS_SIZE)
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
    pub(super) fn after_render(&mut self, upload: &mut Vec<u8>, used: usize) {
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
pub(super) fn packed_upload_len(packer: &AtlasPacker) -> usize {
    packer.max_y as usize * TEXT_ATLAS_SIZE as usize * 4
}

/// Copy a glyph's RGBA8 mask into the CPU-side atlas image at `at`.
pub(super) fn copy_glyph(upload: &mut Vec<u8>, at: [u32; 2], w: u32, h: u32, data: &[u8]) {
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
pub(super) fn upload_packed(
    queue: &wgpu::Queue,
    atlas: &wgpu::Texture,
    upload: &[u8],
    packer: &AtlasPacker,
) {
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

    /// Grow the atlas texture to hold glyphs of these sizes, and return a
    /// packer for it. The texture never shrinks.
    pub(super) fn prepare_text_atlas(
        &mut self,
        sizes: impl Iterator<Item = [u32; 2]>,
    ) -> AtlasPacker {
        let rows = required_rows(sizes);
        if self.text_mask_atlas.height() >= rows {
            return AtlasPacker::for_rows(self.text_mask_atlas.height());
        }
        let texture = crate::gpu_texture::create_texture_2d(
            &self.device,
            "text-mask-atlas",
            crate::gpu_texture::Texture2dSpec {
                width: TEXT_ATLAS_SIZE,
                height: rows,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::RENDER_ATTACHMENT,
            },
        );
        let view = crate::gpu_texture::create_default_texture_view(&texture);
        self.text_bind_group = crate::gpu_bindings::create_bind_group(
            &self.device,
            "text-mask-bgl",
            &self.text.tex_bgl,
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.text.sampler),
                },
            ],
        );
        self.text_mask_atlas_view = view;
        self.text_mask_atlas = texture;
        AtlasPacker::for_rows(rows)
    }
}

#[cfg(test)]
#[path = "text_atlas_tests.rs"]
mod tests;
