use super::*;

const ICON: &str = concat!(
    "inline-svg:<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\">",
    "<circle cx=\"12\" cy=\"12\" r=\"10\" fill=\"#7c3aed\"/></svg>"
);

/// A card-like layer: a filled box with an icon drawn from inline markup.
fn icon_layer(surface: &mut JagSurface, offset: f32, markup: &str) -> Vec<u8> {
    surface.set_logical_pixels(true);
    surface.set_dpi_scale(1.);
    let mut canvas = surface.begin_frame(80, 80);
    canvas.clear(ColorLinPremul::from_srgba_u8([255; 4]));
    canvas.push_transform(Transform2D::translate(0., -offset));
    canvas.push_opacity(0.7);
    canvas.fill_rect(
        20.,
        30.,
        30.,
        30.,
        Brush::Solid(ColorLinPremul::from_srgba_u8([230, 230, 240, 255])),
        1,
    );
    canvas.draw_svg(markup, [23., 33.], [24., 24.], 2);
    canvas.pop_opacity();
    canvas.pop_transform();
    let pixels = surface.end_frame_headless(canvas).unwrap().2;
    surface.pass_manager().clear_external_textures();
    pixels
}

#[test]
fn a_layer_with_inline_svg_is_reused_until_its_markup_changes() {
    let (mut retained, mut fresh) = surfaces();
    icon_layer(&mut retained, 0., ICON);
    // A list scrolls: the same card at another offset must not be drawn again.
    for offset in [4., 8.] {
        let actual = icon_layer(&mut retained, offset, ICON);
        assert_eq!(actual, icon_layer(&mut fresh, offset, ICON));
        let stats = retained.retained_layer_stats();
        assert_eq!(
            stats.hits, 1,
            "inline markup should not block reuse: {stats:?}"
        );
        assert_eq!(stats.rasterized_pixels, 0);
    }
    // Another animation sample is other markup, and so other pixels.
    let changed = ICON.replace("#7c3aed", "#059669");
    let actual = icon_layer(&mut retained, 8., &changed);
    assert_eq!(actual, icon_layer(&mut fresh, 8., &changed));
    assert_ne!(actual, icon_layer(&mut fresh, 8., ICON));
    assert_eq!(retained.retained_layer_stats().misses, 1);
}
