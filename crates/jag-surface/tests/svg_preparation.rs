//! SVGs of a prepared canvas are drawn by workers, with the same pixels.
use jag_draw::spatial::Matrix4;
use jag_draw::{Command, Painter, ScrollScene, SvgStyle, Transform2D, Viewport, wgpu};
use jag_surface::{Canvas, JagSurface};
use std::sync::{Arc, mpsc};
use std::time::Duration;

const SIZE: u32 = 240;

fn surface(scale: f32) -> JagSurface {
    let adapter =
        pollster::block_on(wgpu::Instance::default().request_adapter(&Default::default())).unwrap();
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let mut surface = JagSurface::new(
        Arc::new(device),
        Arc::new(queue),
        wgpu::TextureFormat::Rgba8UnormSrgb,
    );
    surface.set_logical_pixels(true);
    surface.set_dpi_scale(scale);
    surface.set_web_color_composition(true);
    surface
}

/// `color` makes the markup of each test its own cache key.
fn icon(color: &str) -> String {
    format!(
        r#"inline-svg:<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"><circle cx="12" cy="12" r="9" fill="{color}"/></svg>"#
    )
}

/// One plain SVG, one in an opacity group and one in a scaled scroll scene.
fn page(surface: &JagSurface, color: &str) -> Canvas {
    let mut canvas = surface.begin_frame(SIZE, SIZE);
    canvas.clear(jag_draw::ColorLinPremul::from_srgba_u8([255; 4]));
    let mut painter = Painter::begin_frame(Viewport {
        width: SIZE,
        height: SIZE,
    });
    painter.push_transform(Transform2D::translate(0., 900.));
    let style = SvgStyle::new();
    painter.svg_styled(icon(color), [2., 2.], [17., 17.], style, 1);
    painter.push_opacity(0.5);
    painter.svg_styled(icon(color), [30., 2.], [21., 21.], style, 2);
    painter.pop_opacity();
    painter.push_transform(Transform2D::scale(1.0371, 1.0371));
    painter.svg_styled(icon(color), [2., 40.], [31., 31.], style, 3);
    painter.pop_transform();
    painter.pop_transform();
    // The scene was captured further down and is now scrolled into view.
    let scene = ScrollScene::new(
        painter.finish().commands.into(),
        Transform2D::translate(0., 900.),
        canvas.dpi_scale(),
        None,
    );
    canvas.extend_commands(&[Command::DrawScrollScene {
        scene: Arc::new(scene),
        base: Transform2D::identity(),
        inputs: Default::default(),
    }]);
    canvas
}

fn prepare(canvas: &mut Canvas) {
    let (ready, wait) = mpsc::channel();
    let preparation = canvas.prepare_svgs();
    preparation.on_ready(move || ready.send(()).unwrap());
    wait.recv_timeout(Duration::from_secs(20)).expect("ready");
    assert!(preparation.is_ready());
}

fn drawn(surface: &mut JagSurface) -> u64 {
    surface.pass_manager().svg_cache.drawn()
}

#[test]
fn a_prepared_canvas_draws_no_svg_itself_and_has_the_same_pixels() {
    for (scale, color) in [(1., "#111"), (1.1, "#222"), (1.25, "#333"), (2., "#444")] {
        let mut expected = surface(scale);
        let canvas = page(&expected, color);
        let expected_pixels = expected.end_frame_headless(canvas).unwrap();
        assert_eq!(drawn(&mut expected), 3, "unprepared at {scale}");
        // While a cache holds the rasters, no worker is asked for them.
        drop(expected);

        let mut surface = surface(scale);
        let mut canvas = page(&surface, color);
        prepare(&mut canvas);
        let pixels = surface.end_frame_headless(canvas).unwrap();
        assert_eq!(drawn(&mut surface), 0, "prepared at {scale}");
        assert!(pixels == expected_pixels, "pixels differ at {scale}");
    }
}

#[test]
fn an_unfinished_preparation_changes_nothing() {
    let mut surface = surface(2.);
    let canvas = page(&surface, "#555");
    let expected = surface.end_frame_headless(canvas).unwrap();
    surface.pass_manager().svg_cache.set_max_bytes(0);
    let mut canvas = page(&surface, "#555");
    canvas.prepare_svgs();
    assert!(surface.end_frame_headless(canvas).unwrap() == expected);
}

#[test]
fn an_svg_that_only_the_rest_of_a_scroll_tile_shows_is_prepared() {
    let mut surface = surface(1.);
    let mut painter = Painter::begin_frame(Viewport {
        width: SIZE,
        height: SIZE,
    });
    let below = SIZE as f32 + 60.;
    painter.svg_styled(icon("#666"), [2., 2.], [24., 24.], SvgStyle::new(), 1);
    painter.svg_styled(icon("#777"), [2., below], [24., 24.], SvgStyle::new(), 2);
    let base = Transform2D::identity();
    let scene = ScrollScene::new(painter.finish().commands.into(), base, 1., None);
    let mut canvas = surface.begin_frame(SIZE, SIZE);
    canvas.extend_commands(&[Command::DrawScrollScene {
        scene: Arc::new(scene),
        base,
        inputs: Default::default(),
    }]);
    prepare(&mut canvas);
    surface.end_frame_headless(canvas).unwrap();
    assert_eq!(drawn(&mut surface), 0);
}

#[test]
fn an_svg_in_a_tilted_layer_is_prepared_with_the_same_pixels() {
    let page = |surface: &JagSurface| {
        let mut canvas = surface.begin_frame(SIZE, SIZE);
        let tilt = [
            1., 0., 0., 0., 0., 0.92, 0.39, 0., 0., -0.39, 0.92, 0., 0., 0., 0., 1.,
        ];
        canvas.push_spatial_layer(tilt, Matrix4::identity().to_array(), false, false);
        let mut painter = Painter::begin_frame(Viewport {
            width: SIZE,
            height: SIZE,
        });
        painter.svg_styled(icon("#888"), [4., 4.], [27., 27.], SvgStyle::new(), 1);
        canvas.extend_commands(&painter.finish().commands);
        canvas.pop_spatial_layer();
        canvas
    };
    let mut expected = surface(2.);
    let canvas = page(&expected);
    let expected_pixels = expected.end_frame_headless(canvas).unwrap();
    assert_eq!(drawn(&mut expected), 1);
    drop(expected);

    let mut surface = surface(2.);
    let mut canvas = page(&surface);
    prepare(&mut canvas);
    let pixels = surface.end_frame_headless(canvas).unwrap();
    assert_eq!(drawn(&mut surface), 0);
    assert!(pixels == expected_pixels);
}

#[test]
fn an_svg_queued_on_the_canvas_is_prepared_with_the_same_pixels() {
    let page = |surface: &JagSurface| {
        let mut canvas = surface.begin_frame(SIZE, SIZE);
        canvas.push_transform(Transform2D::scale(1.0371, 1.0371));
        canvas.draw_svg(icon("#999"), [4., 4.], [27., 27.], 1);
        canvas.pop_transform();
        canvas
    };
    let mut expected = surface(2.);
    let canvas = page(&expected);
    let expected_pixels = expected.end_frame_headless(canvas).unwrap();
    assert_eq!(drawn(&mut expected), 1);
    drop(expected);

    let mut surface = surface(2.);
    let mut canvas = page(&surface);
    prepare(&mut canvas);
    let pixels = surface.end_frame_headless(canvas).unwrap();
    assert_eq!(drawn(&mut surface), 0);
    assert!(pixels == expected_pixels);
}
