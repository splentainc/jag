use super::*;
use crate::svg_fontdb::render_svg_to_pixmap;

fn inline(markup: &str) -> PathBuf {
    PathBuf::from(format!("inline-svg:{markup}"))
}

#[test]
fn size_matches_the_drawn_size_at_scale_one() {
    let svg = |attributes: &str| {
        inline(&format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" {attributes}><path d="M2 3h40v9" stroke="#f00" stroke-width="2"/></svg>"##
        ))
    };
    let sizes = Mutex::new(SvgSizes::default());
    for path in [
        svg(r#"width="24" height="18""#),
        svg(r#"width="1103.2" height="551.6" viewBox="0 0 1200 600""#),
        svg(r#"viewBox="0 0 0.4 7""#),
        svg(""),
    ] {
        for style in [SvgStyle::new(), SvgStyle::new().with_stroke_width(11.)] {
            let data = svg_source(&path, style).unwrap();
            let (pixels, _) = render_svg_to_pixmap(&data, 1., &svg_font_db(), None, 4096).unwrap();
            let drawn = Some((pixels.width(), pixels.height()));
            assert_eq!(
                SvgSizes::get(&sizes, &path, style),
                drawn,
                "{path:?} {style:?}"
            );
        }
    }
    assert_eq!(
        SvgSizes::get(&sizes, &inline("not svg"), SvgStyle::new()),
        None
    );
}

#[test]
fn an_edited_file_is_measured_again() {
    let path = std::env::temp_dir().join(format!("jag-svg-size-{}.svg", std::process::id()));
    let sizes = Mutex::new(SvgSizes::default());
    for width in [7, 1234] {
        let svg =
            format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="5"/>"#);
        std::fs::write(&path, svg).unwrap();
        assert_eq!(
            SvgSizes::get(&sizes, &path, SvgStyle::new()),
            Some((width, 5))
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn remembered_sources_are_bounded() {
    let sizes = Mutex::new(SvgSizes::default());
    let padding = " ".repeat(MAX_SOURCE_BYTES / 10);
    for width in 1..=25 {
        let path = inline(&format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="5">{padding}</svg>"#
        ));
        assert_eq!(
            SvgSizes::get(&sizes, &path, SvgStyle::new()),
            Some((width, 5))
        );
        let sizes = sizes.lock().unwrap();
        assert_eq!(
            sizes.source_bytes,
            sizes.sizes.keys().map(|k| k.0.as_os_str().len()).sum()
        );
        assert!(sizes.source_bytes <= MAX_SOURCE_BYTES);
    }
}

#[test]
fn a_known_size_is_not_parsed_again() {
    let path = inline(r#"<svg xmlns="http://www.w3.org/2000/svg" width="3" height="5"/>"#);
    let key = (path.clone(), None, SvgStyleKey::from(SvgStyle::new()));
    let sizes = Mutex::new(SvgSizes::default());
    sizes.lock().unwrap().insert(key, Some((70, 80)));
    assert_eq!(
        SvgSizes::get(&sizes, &path, SvgStyle::new()),
        Some((70, 80))
    );
}

#[test]
fn oversized_sources_and_failed_reads_are_not_remembered() {
    let sizes = Mutex::new(SvgSizes::default());
    let padding = " ".repeat(MAX_SOURCE_BYTES);
    let huge = inline(&format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="3" height="5">{padding}</svg>"#
    ));
    assert_eq!(SvgSizes::get(&sizes, &huge, SvgStyle::new()), Some((3, 5)));
    assert_eq!(
        SvgSizes::get(&sizes, Path::new("missing.svg"), SvgStyle::new()),
        None
    );
    assert!(sizes.lock().unwrap().sizes.is_empty());
}

#[test]
fn drawing_an_svg_rasterizes_it_once() {
    let adapter =
        pollster::block_on(wgpu::Instance::default().request_adapter(&Default::default())).unwrap();
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let device = Arc::new(device);
    let mut allocator = crate::RenderAllocator::new(device.clone());
    // Rgba8Unorm would switch the coverage that text tests check, process-wide.
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let target = create_texture_2d(
        &device,
        "one raster per svg",
        Texture2dSpec {
            width: 48,
            height: 48,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        },
    );
    let icon = inline(r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"/>"#);
    let draws = [(
        icon,
        [0.; 2],
        [36.; 2],
        None,
        0,
        1.,
        crate::Transform2D::identity(),
        None,
        None,
    )];
    let empty = crate::Painter::begin_frame(crate::Viewport {
        width: 48,
        height: 48,
    })
    .finish();
    let scene = crate::upload_display_list_unified(&mut allocator, &queue, &empty).unwrap();
    for direct in [false, true] {
        let mut manager = crate::PassManager::new(device.clone(), format);
        for _ in 0..2 {
            let mut encoder = device.create_command_encoder(&Default::default());
            manager.render_unified(
                &mut encoder,
                &mut allocator,
                &crate::gpu_texture::create_default_texture_view(&target),
                48,
                48,
                &scene.gpu_scene,
                &[],
                &scene.transparent_gpu_scene,
                &[],
                &[],
                &draws,
                &[],
                &[],
                &[],
                wgpu::Color::WHITE,
                direct,
                &queue,
                false,
            );
            queue.submit([encoder.finish()]);
        }
        let rasters: Vec<_> = manager.svg_cache.map.values().collect();
        assert_eq!(rasters.len(), 1, "direct {direct}");
        assert_eq!((rasters[0].width, rasters[0].height), (36, 36));
    }
}
