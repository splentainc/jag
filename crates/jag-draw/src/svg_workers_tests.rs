use super::*;
use std::sync::mpsc::channel;
use std::time::Duration;

const VIEWPORT: Rect = Rect {
    x: 0.,
    y: 0.,
    w: 100.,
    h: 100.,
};

/// Each test names its own SVGs: jobs and residency are process-wide.
fn svg(name: &str) -> PathBuf {
    PathBuf::from(format!(
        r#"inline-svg:<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10" id="{name}"/>"#
    ))
}

fn draw(path: &Path, y: f32) -> Command {
    Command::DrawSvg {
        path: path.to_path_buf(),
        origin: [0., 0.],
        max_size: [10., 10.],
        style: None,
        z: 0,
        transform: Transform2D::translate(0., y),
    }
}

fn request(commands: &[Command]) -> SvgPreparation {
    SvgPreparation::request(commands, VIEWPORT, 1., Path::to_path_buf)
}

fn key(path: &Path) -> CacheKey {
    let scale = RasterScaleKey::from_scale(1.).unwrap();
    CacheKey::new(path, scale, SvgStyle::new())
}

fn wait(preparation: &SvgPreparation) {
    let (ready, done) = channel();
    preparation.on_ready(move || ready.send(()).unwrap());
    done.recv_timeout(Duration::from_secs(20)).expect("ready");
}

fn job(path: &Path) -> Arc<Job> {
    Arc::new(Job {
        key: key(path),
        style: SvgStyle::new(),
        state: Mutex::new(State::Queued(Vec::new())),
        done: Condvar::new(),
    })
}

#[test]
fn only_visible_svgs_are_requested_once() {
    let [above, inside, below] = ["above", "inside", "below"].map(svg);
    let commands = [
        draw(&above, -10.),
        draw(&inside, -9.),
        draw(&inside, 99.),
        draw(&below, 100.),
    ];
    let first = request(&commands);
    assert_eq!(first.jobs.len(), 1);
    assert_eq!(first.jobs[0].key.path, inside);
    let second = request(&commands);
    assert!(Arc::ptr_eq(&first.jobs[0], &second.jobs[0]));
}

#[test]
fn a_raster_some_cache_holds_is_not_requested() {
    let path = svg("resident");
    let commands = [draw(&path, 0.)];
    raster_stored(&key(&path));
    raster_stored(&key(&path));
    raster_dropped(&key(&path));
    assert!(request(&commands).jobs.is_empty());
    raster_dropped(&key(&path));
    assert_eq!(request(&commands).jobs.len(), 1);
}

#[test]
fn pixels_are_handed_over_once_and_freed_with_the_last_scene() {
    let path = svg("handover");
    let preparation = request(&[draw(&path, 0.)]);
    wait(&preparation);
    assert_eq!(
        take(&key(&path)).map(|r| (r.width, r.height)),
        Some((10, 10))
    );
    assert!(take(&key(&path)).is_none());

    let path = svg("dropped");
    let preparation = request(&[draw(&path, 0.)]);
    wait(&preparation);
    drop(preparation);
    assert!(take(&key(&path)).is_none());
}

#[test]
fn nothing_requested_is_ready_at_once() {
    wait(&request(&[]));
    assert!(request(&[draw(&svg("away"), 500.)]).is_ready());
}

#[test]
fn a_failed_drawing_still_reports_ready() {
    let failed = job(Path::new("inline-svg:not an svg"));
    let preparation = SvgPreparation {
        jobs: vec![failed.clone()],
    };
    let (ready, done) = channel();
    preparation.on_ready(move || ready.send(()).unwrap());
    assert!(done.try_recv().is_err());
    failed.draw();
    done.try_recv().expect("ready after failure");
}

#[test]
fn a_panic_while_drawing_still_reports_ready() {
    let path = svg("panic");
    let failed = job(&path);
    let (ready, done) = channel();
    failed.when_done(Box::new(move || ready.send(()).unwrap()));
    failed.draw_with(|| panic!("expected by this test"));
    done.try_recv().expect("ready after a panic");
    JOBS.lock()
        .unwrap()
        .insert(key(&path), Arc::downgrade(&failed));
    assert!(take(&key(&path)).is_none());
}

#[test]
fn visibility_follows_nested_scrolling_and_the_fitted_size() {
    let [entered, left, thin] = ["entered", "left", "thin"].map(svg);
    let layer = |value| Command::PushScrollLayer {
        key: "list".into(),
        origin: [0., 0.],
        binding: crate::ScrollBinding {
            key: "list".into(),
            value,
            factor: [-1., -1.],
            basis: [1., 0., 0., 1.],
        },
    };
    let commands = vec![
        layer([0., 0.]),
        draw(&entered, 200.),
        draw(&left, 20.),
        Command::PopScrollLayer,
    ];
    let base = Transform2D::identity();
    let scene = crate::ScrollScene::new(commands.into(), base, 1., None);
    let mut outside = draw(&thin, -15.);
    if let Command::DrawSvg { max_size, .. } = &mut outside {
        // Fits as 10x10, so only the unused part of this box is visible.
        *max_size = [10., 100.];
    }
    let preparation = request(&[
        Command::DrawScrollScene {
            scene: Arc::new(scene),
            base,
            inputs: Arc::new([("list".to_owned(), [0., 180.])].into()),
        },
        outside,
    ]);
    let paths: Vec<_> = preparation.jobs.iter().map(|job| &job.key.path).collect();
    assert_eq!(paths, [&entered]);
}

#[test]
fn visibility_in_3d_layers_follows_their_projection() {
    let [entered, left, child] = ["entered-3d", "left-3d", "child-3d"].map(svg);
    let layer = |y, perspective: Matrix4, commands| {
        Command::DrawSpatialLayer(Arc::new(spatial::SpatialLayer {
            matrix: Matrix4::translation(0., y, 0.).to_array(),
            perspective: perspective.to_array(),
            preserve_3d: true,
            backface_hidden: false,
            commands,
            z: 0,
            opacity: 1.,
            clip: None,
            rounded_clip: None,
        }))
    };
    let nested = layer(0., Matrix4::identity(), vec![draw(&child, 450.)]);
    let half = Matrix4::scale(0.5, 0.5, 1.);
    let commands = [layer(
        -200.,
        half,
        vec![draw(&entered, 250.), draw(&left, 50.), nested],
    )];
    let preparation = request(&commands);
    let paths: Vec<_> = preparation.jobs.iter().map(|job| &job.key.path).collect();
    assert_eq!(paths, [&entered, &child]);
}

#[test]
fn a_queued_svg_is_left_to_the_thread_that_needs_it() {
    let path = svg("queued");
    let queued = job(&path);
    JOBS.lock()
        .unwrap()
        .insert(key(&path), Arc::downgrade(&queued));
    let preparation = SvgPreparation { jobs: vec![queued] };
    let (ready, done) = channel();
    preparation.on_ready(move || ready.send(()).unwrap());
    assert!(take(&key(&path)).is_none());
    done.try_recv().expect("ready once taken over");
    // The worker that gets to it later finds nothing left to do.
    preparation.jobs[0].draw();
    assert!(take(&key(&path)).is_none());
}
