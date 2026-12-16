//! Metrics attached to decoded image children of an inline SVG texture.
use std::collections::HashMap;

use super::intrinsic_size;

#[derive(Clone, Copy)]
pub struct SvgImageMetrics {
    pub bounds: [f32; 4],
    pub natural_size: (u32, u32),
}

pub(super) fn collect_inline_images(
    group: &usvg::Group,
    result: &mut HashMap<String, SvgImageMetrics>,
) {
    if group.opacity().get() <= 0. || group.clip_path().is_some() || group.mask().is_some() {
        return;
    }
    // usvg stores the author ID on the positioning group around the image.
    if let [usvg::Node::Image(image)] = group.children()
        && image.is_visible()
        && !group.id().is_empty()
        && let Some(metrics) = inline_image_metrics(image)
    {
        result.insert(group.id().to_owned(), metrics);
    }
    for child in group.children() {
        if let usvg::Node::Group(group) = child {
            collect_inline_images(group, result);
        }
    }
}

fn inline_image_metrics(image: &usvg::Image) -> Option<SvgImageMetrics> {
    let natural_size = match image.kind() {
        usvg::ImageKind::SVG(tree) => intrinsic_size(tree),
        usvg::ImageKind::PNG(bytes)
        | usvg::ImageKind::JPEG(bytes)
        | usvg::ImageKind::GIF(bytes) => {
            let decoded = image::load_from_memory(bytes).ok()?;
            (decoded.width(), decoded.height())
        }
    };
    let bounds = image.bounding_box().transform(image.abs_transform())?;
    Some(SvgImageMetrics {
        bounds: [bounds.x(), bounds.y(), bounds.width(), bounds.height()],
        natural_size,
    })
}
