use super::*;

const DPR: f32 = 1.875; // a 720 px wide phone at 384 CSS px

/// A card-like layer inside a scrolled page.
fn card(surface: &mut JagSurface, scroll: f32) -> Vec<u8> {
    surface.set_logical_pixels(true);
    surface.set_dpi_scale(DPR);
    let mut canvas = surface.begin_frame(150, 150);
    canvas.clear(ColorLinPremul::from_srgba_u8([255; 4]));
    canvas.push_transform(Transform2D::translate(0., -scroll));
    canvas.push_opacity(0.7);
    canvas.fill_rect(
        10.,
        20.,
        40.,
        30.,
        Brush::Solid(ColorLinPremul::from_srgba_u8([120, 60, 200, 255])),
        1,
    );
    canvas.pop_opacity();
    canvas.pop_transform();
    let pixels = surface.end_frame_headless(canvas).unwrap().2;
    surface.pass_manager().clear_external_textures();
    pixels
}

#[test]
fn float_noise_in_a_scrolled_layers_offset_reuses_its_pixels() {
    let (mut retained, mut fresh) = surfaces();
    card(&mut retained, 8.);
    // The same scroll position, recomputed in f32, lands a few ULPs away.
    for scroll in [8.0001, 7.9999] {
        let actual = card(&mut retained, scroll);
        assert_eq!(actual, card(&mut fresh, scroll));
        let stats = retained.retained_layer_stats();
        assert_eq!(stats.hits, 1, "float noise must not redraw: {stats:?}");
        assert_eq!(stats.rasterized_pixels, 0);
    }
    // Half a device pixel is a real phase change: those pixels differ.
    let moved = 8. + 0.5 / DPR;
    let actual = card(&mut retained, moved);
    assert_eq!(actual, card(&mut fresh, moved));
    assert_eq!(retained.retained_layer_stats().misses, 1);
}
