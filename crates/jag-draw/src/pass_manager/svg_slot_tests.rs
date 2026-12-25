use super::*;

#[test]
fn offscreen_icons_reuse_only_identical_draws_and_release_slots() {
    let adapter =
        pollster::block_on(wgpu::Instance::default().request_adapter(&Default::default())).unwrap();
    let (device, _queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let device = Arc::new(device);
    let mut manager = PassManager::new_with_color_space(
        device.clone(),
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureFormat::Rgba16Float,
        false,
    );
    let texture = |width| {
        crate::gpu_texture::create_texture_2d(
            &device,
            "offscreen icon",
            crate::gpu_texture::Texture2dSpec {
                width,
                height: 16,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
            },
        )
    };
    let icon = texture(16);
    let view = crate::gpu_texture::create_default_texture_view;
    let mut entry: SvgViewEntry = (view(&icon), [[0.; 2]; 4], 1., 1., None, None);
    let prepare = |manager: &mut PassManager, draw: &SvgViewEntry<'_>| {
        manager
            .prep_svg_offscreen(std::slice::from_ref(draw))
            .1
            .remove(0)
    };
    let original = prepare(&mut manager, &entry);
    entry.0 = view(&icon);
    let again = prepare(&mut manager, &entry);
    assert_eq!(original.0, again.0);
    assert_eq!(original.4, again.4);

    let rounded = crate::RoundedRectClipGpu {
        rect: [0., 0., 16., 16.],
        radii: [3.; 4],
        from_device: crate::RoundedRectClipGpu::DEVICE_ALIGNED,
    };
    let mut changed = vec![entry.clone(); 6];
    changed[0].0 = view(&texture(16));
    changed[1].1[2][0] = 3.;
    changed[2].2 = 2.;
    changed[3].3 = 0.5;
    changed[4].4 = Some(crate::Rect::default());
    changed[5].5 = Some(&rounded);
    for other in changed {
        let before = prepare(&mut manager, &entry);
        let after = prepare(&mut manager, &other);
        assert_ne!(before.0, after.0);
        assert_eq!(after.0, prepare(&mut manager, &other).0);
    }

    let (_, many) = manager.prep_svg_offscreen(&vec![entry.clone(); MAX_ICONS + 1]);
    assert_eq!(many.len(), MAX_ICONS + 1);
    assert_eq!(manager.svg_offscreen_slots.len(), MAX_ICONS);
    entry.0 = view(&texture(MAX_ICON_SIDE + 1));
    prepare(&mut manager, &entry);
    assert_eq!(manager.svg_offscreen_slots.len(), 1);
    assert!(manager.svg_offscreen_slots[0].is_none());
    manager.prep_svg_offscreen(&[]);
    assert!(manager.svg_offscreen_slots.is_empty());
}
