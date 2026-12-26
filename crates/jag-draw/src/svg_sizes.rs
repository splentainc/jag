//! Intrinsic sizes of drawn SVGs, so that layout does not need their pixels.
use super::*;
use std::sync::{LazyLock, Mutex};

/// Inline markup is its own cache key, so bound the keys by their length.
const MAX_SOURCE_BYTES: usize = 4 * 1024 * 1024;

type Key = (PathBuf, Option<crate::AssetStamp>, SvgStyleKey);

#[derive(Default)]
struct SvgSizes {
    sizes: HashMap<Key, Option<(u32, u32)>>,
    source_bytes: usize,
}

static SIZES: LazyLock<Mutex<SvgSizes>> = LazyLock::new(Default::default);

/// Size in CSS pixels, from the parsed document. Drawing it just to learn the
/// size would cost a second raster for every changed SVG.
/// The style matters: without a declared size, the stroke width sets it.
pub(crate) fn intrinsic_svg_size(path: &Path, style: SvgStyle) -> Option<(u32, u32)> {
    SvgSizes::get(&SIZES, path, style)
}

impl SvgSizes {
    fn get(sizes: &Mutex<Self>, path: &Path, style: SvgStyle) -> Option<(u32, u32)> {
        let key = (
            path.to_path_buf(),
            crate::AssetStamp::read(path),
            SvgStyleKey::from(style),
        );
        if let Some(size) = sizes.lock().unwrap().sizes.get(&key) {
            return *size;
        }
        // Parse unlocked: the page and the compositor both ask for sizes.
        // A failed read is not remembered: the file may become readable.
        let data = svg_source(path, style)?;
        let size = parse_svg(&data, &svg_font_db(), svg_resource_dir(path))
            .map(|tree| intrinsic_size(&tree));
        sizes.lock().unwrap().insert(key, size);
        size
    }

    fn insert(&mut self, key: Key, size: Option<(u32, u32)>) {
        let bytes = key.0.as_os_str().len();
        if bytes > MAX_SOURCE_BYTES {
            return;
        }
        if self.source_bytes + bytes > MAX_SOURCE_BYTES {
            *self = Self::default();
        }
        if self.sizes.insert(key, size).is_none() {
            self.source_bytes += bytes;
        }
    }
}

#[cfg(test)]
#[path = "svg_sizes_tests.rs"]
mod tests;
