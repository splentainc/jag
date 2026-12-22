use super::*;

/// Three opacity layers, optionally preceded by one that shifts their ids.
fn frame(surface: &mut JagSurface, leading: bool) -> Vec<u8> {
    let mut canvas = surface.begin_frame(96, 96);
    canvas.clear(ColorLinPremul::from_srgba_u8([255; 4]));
    let layers = [
        (leading, 72.0, [200, 0, 0, 255]),
        (true, 0.0, [0, 200, 0, 255]),
        (true, 24.0, [0, 0, 200, 255]),
        (true, 48.0, [90, 90, 0, 255]),
    ];
    for (z, (visible, x, color)) in layers.into_iter().enumerate() {
        if !visible {
            continue;
        }
        canvas.push_opacity(0.8);
        canvas.fill_rect(
            x,
            0.0,
            20.0,
            20.0,
            Brush::Solid(ColorLinPremul::from_srgba_u8(color)),
            z as i32,
        );
        canvas.pop_opacity();
    }
    let pixels = surface.end_frame_headless(canvas).unwrap().2;
    surface.pass_manager().clear_external_textures();
    pixels
}

#[test]
fn a_layer_appearing_or_disappearing_keeps_the_others_retained() {
    let (mut retained, mut fresh) = surfaces();
    frame(&mut retained, false);
    for (leading, misses) in [(true, 1), (true, 0), (false, 0), (false, 0)] {
        assert_eq!(frame(&mut retained, leading), frame(&mut fresh, leading));
        let stats = retained.retained_layer_stats();
        assert_eq!(stats.misses, misses, "leading={leading} {stats:?}");
        assert_eq!(stats.hits, 3 + u64::from(leading) - misses, "{stats:?}");
    }
}

#[test]
fn replaced_pixels_are_released_after_the_frame() {
    let (mut retained, _) = surfaces();
    let mut resident = Vec::new();
    for shade in 0..5u8 {
        let mut canvas = retained.begin_frame(96, 96);
        canvas.push_opacity(0.8);
        canvas.fill_rect(
            0.0,
            0.0,
            20.0,
            20.0,
            Brush::Solid(ColorLinPremul::from_srgba_u8([shade * 40, 0, 0, 255])),
            0,
        );
        canvas.pop_opacity();
        retained.end_frame_headless(canvas).unwrap();
        retained.pass_manager().clear_external_textures();
        resident.push(retained.retained_layer_stats().resident_bytes);
    }
    // At most the current pixels and the ones they just replaced.
    assert_eq!(resident[1], resident[0] * 2, "{resident:?}");
    assert!(
        resident[2..].iter().all(|b| *b == resident[1]),
        "{resident:?}"
    );
}
