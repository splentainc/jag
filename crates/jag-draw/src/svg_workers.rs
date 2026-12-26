//! Draws the SVGs of a finished scene on worker threads, before it is shown.
//! The thread that presents the scene then only uploads their pixels.
use super::*;
use crate::spatial::{self, Matrix4};
use crate::{Command, Rect, ScrollInputs, Transform2D};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Condvar, LazyLock, Mutex, Weak, mpsc};

static JOBS: LazyLock<Mutex<HashMap<CacheKey, Weak<Job>>>> = LazyLock::new(Default::default);
/// How many caches hold each raster. Keyed by hash: inline markup is long, and
/// a collision only means that the SVG is drawn on the presenting thread.
static RESIDENT: LazyLock<Mutex<HashMap<u64, usize>>> = LazyLock::new(Default::default);

fn hash(key: &CacheKey) -> u64 {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

pub(super) fn raster_stored(key: &CacheKey) {
    *RESIDENT.lock().unwrap().entry(hash(key)).or_default() += 1;
}

pub(super) fn raster_dropped(key: &CacheKey) {
    let mut resident = RESIDENT.lock().unwrap();
    let hash = hash(key);
    if let Some(count) = resident.get_mut(&hash) {
        *count -= 1;
        if *count == 0 {
            resident.remove(&hash);
        }
    }
}

type Listener = Box<dyn FnOnce() + Send>;

enum State {
    Queued(Vec<Listener>),
    Drawing(Vec<Listener>),
    /// Empty when drawing failed or the pixels were uploaded.
    Done(Option<SvgRaster>),
}

struct Job {
    key: CacheKey,
    style: SvgStyle,
    state: Mutex<State>,
    done: Condvar,
}

impl Job {
    fn draw(&self) {
        self.draw_with(|| {
            SvgRaster::draw(
                &self.key.path,
                self.key.scale,
                self.style,
                wgpu::Limits::default().max_texture_dimension_2d,
            )
        });
    }

    fn draw_with(&self, draw: impl FnOnce() -> Option<SvgRaster> + std::panic::UnwindSafe) {
        {
            let mut state = self.state.lock().unwrap();
            let State::Queued(listeners) = &mut *state else {
                return;
            };
            *state = State::Drawing(std::mem::take(listeners));
        }
        // A scene waits for this job, so it must finish even if resvg panics.
        let raster = std::panic::catch_unwind(draw);
        self.finish(raster.ok().flatten());
    }

    fn finish(&self, raster: Option<SvgRaster>) {
        let previous = std::mem::replace(&mut *self.state.lock().unwrap(), State::Done(raster));
        self.notify(previous);
    }

    /// Call without the state lock: listeners may ask for it.
    fn notify(&self, previous: State) {
        self.done.notify_all();
        if let State::Queued(listeners) | State::Drawing(listeners) = previous {
            listeners.into_iter().for_each(|listener| listener());
        }
    }

    fn when_done(&self, listener: Listener) {
        if let State::Queued(listeners) | State::Drawing(listeners) =
            &mut *self.state.lock().unwrap()
        {
            listeners.push(listener);
            return;
        }
        listener();
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let mut jobs = JOBS.lock().unwrap();
        // The same SVG may have been requested again since the last reference went.
        if jobs
            .get(&self.key)
            .is_some_and(|job| job.strong_count() == 0)
        {
            jobs.remove(&self.key);
        }
    }
}

/// Pixels a worker drew for `key`. Waits for one being drawn, which is quicker
/// than starting over; one still queued is left to the caller.
pub(super) fn take(key: &CacheKey) -> Option<SvgRaster> {
    let job = JOBS.lock().unwrap().get(key).and_then(Weak::upgrade)?;
    let mut state = job.state.lock().unwrap();
    if matches!(*state, State::Queued(_)) {
        // Under the same lock, or a worker could start it in between.
        let previous = std::mem::replace(&mut *state, State::Done(None));
        drop(state);
        job.notify(previous);
        return None;
    }
    while matches!(*state, State::Drawing(_)) {
        state = job.done.wait(state).unwrap();
    }
    match &mut *state {
        State::Done(raster) => raster.take(),
        State::Queued(_) | State::Drawing(_) => None,
    }
}

fn enqueue(job: &Arc<Job>) {
    static QUEUE: LazyLock<mpsc::Sender<Weak<Job>>> = LazyLock::new(|| {
        let (sender, jobs) = mpsc::channel::<Weak<Job>>();
        let jobs = Arc::new(Mutex::new(jobs));
        // Leave half of the cores to the page, compositor and GPU driver.
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2));
        for _ in 0..workers {
            let jobs = jobs.clone();
            std::thread::Builder::new()
                .name("jag-svg".into())
                .spawn(move || {
                    loop {
                        let Ok(job) = jobs.lock().unwrap().recv() else {
                            return;
                        };
                        // No scene needs it any more if this fails.
                        if let Some(job) = job.upgrade() {
                            job.draw();
                        }
                    }
                })
                .expect("start SVG worker");
        }
        sender
    });
    QUEUE.send(Arc::downgrade(job)).expect("SVG workers run");
}

/// Keeps the requested rasters alive until the scene that needs them is gone.
#[derive(Clone, Default)]
pub struct SvgPreparation {
    jobs: Vec<Arc<Job>>,
}

impl SvgPreparation {
    /// Request the SVGs in `commands` that `viewport` shows and no cache holds.
    /// `resolve` maps a command's path to the one that will be drawn.
    pub fn request(
        commands: &[Command],
        viewport: Rect,
        scale_factor: f32,
        resolve: fn(&Path) -> PathBuf,
    ) -> Self {
        let mut request = Request {
            viewport,
            scale_factor,
            resolve,
            jobs: Vec::new(),
        };
        request.add(commands, &ScrollInputs::new(), [0.; 2], Matrix4::identity());
        Self { jobs: request.jobs }
    }

    pub fn is_ready(&self) -> bool {
        self.jobs
            .iter()
            .all(|job| matches!(*job.state.lock().unwrap(), State::Done(_)))
    }

    /// Call `ready` once every requested SVG is drawn or has failed. It may run
    /// on a worker, or right away on this thread.
    pub fn on_ready(&self, ready: impl FnOnce() + Send + 'static) {
        // The extra count keeps `ready` from running before all are registered.
        let pending = Arc::new(Mutex::new((self.jobs.len() + 1, Some(ready))));
        let done = move || {
            let ready = {
                let mut pending = pending.lock().unwrap();
                pending.0 -= 1;
                if pending.0 == 0 {
                    pending.1.take()
                } else {
                    None
                }
            };
            if let Some(ready) = ready {
                ready();
            }
        };
        for job in &self.jobs {
            job.when_done(Box::new(done.clone()));
        }
        done();
    }
}

struct Request {
    viewport: Rect,
    scale_factor: f32,
    resolve: fn(&Path) -> PathBuf,
    jobs: Vec<Arc<Job>>,
}

impl Request {
    /// `plane` projects the commands, moved by `offset`, into the viewport.
    fn add(
        &mut self,
        commands: &[Command],
        inputs: &ScrollInputs,
        offset: [f32; 2],
        plane: Matrix4,
    ) {
        let mut offsets = vec![offset];
        for command in commands {
            let offset = *offsets.last().expect("the outer offset stays");
            match command {
                Command::PushScrollLayer { binding, .. } => {
                    let moved = binding.moved(inputs);
                    offsets.push([offset[0] + moved[0], offset[1] + moved[1]]);
                }
                Command::PopScrollLayer if offsets.len() > 1 => {
                    offsets.pop();
                }
                Command::DrawScrollScene {
                    scene,
                    base,
                    inputs,
                } => {
                    let offset = [
                        offset[0] + base.m[4] - scene.base.m[4],
                        offset[1] + base.m[5] - scene.base.m[5],
                    ];
                    self.add(&scene.commands, inputs, offset, plane);
                }
                // Layers are drawn flat before they are projected, so only
                // visibility depends on the projection. Live scroll inputs move
                // a layer as a whole.
                Command::DrawSpatialLayer(layer) => {
                    let moved = spatial::affine(Transform2D::translate(offset[0], offset[1]));
                    let plane = [moved, Matrix4::from_array(layer.matrix)]
                        .into_iter()
                        .fold(plane, spatial::multiply);
                    let children = spatial::multiply(plane, Matrix4::from_array(layer.perspective));
                    for command in &layer.commands {
                        let is_child = matches!(command, Command::DrawSpatialLayer(_));
                        let plane = if is_child { children } else { plane };
                        self.add(
                            std::slice::from_ref(command),
                            &ScrollInputs::new(),
                            [0.; 2],
                            plane,
                        );
                    }
                }
                Command::DrawSvg {
                    path,
                    origin,
                    max_size,
                    style,
                    transform,
                    ..
                } => {
                    let mut transform = *transform;
                    transform.m[4] += offset[0];
                    transform.m[5] += offset[1];
                    // Checked before the size is known, to parse only a few.
                    if self.shows(*origin, *max_size, transform, plane) {
                        let path = (self.resolve)(path);
                        self.add_svg(
                            &path,
                            *origin,
                            *max_size,
                            style.unwrap_or_default(),
                            transform,
                            plane,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn shows(
        &self,
        origin: [f32; 2],
        size: [f32; 2],
        transform: Transform2D,
        plane: Matrix4,
    ) -> bool {
        let rect = Rect {
            x: origin[0],
            y: origin[1],
            w: size[0],
            h: size[1],
        };
        let matrix = spatial::multiply(plane, spatial::affine(transform));
        let viewport = self.viewport;
        spatial::bounds(&spatial::quad(matrix, rect)).is_some_and(|svg| {
            svg.x < viewport.x + viewport.w
                && svg.x + svg.w > viewport.x
                && svg.y < viewport.y + viewport.h
                && svg.y + svg.h > viewport.y
        })
    }

    fn add_svg(
        &mut self,
        path: &Path,
        origin: [f32; 2],
        max_size: [f32; 2],
        style: SvgStyle,
        transform: Transform2D,
        plane: Matrix4,
    ) {
        let Some((w, h)) = intrinsic_svg_size(path, style) else {
            return;
        };
        let size = [w as f32, h as f32];
        let logical = crate::dpi::logical_multiplier(true, self.scale_factor, 1.);
        // Rounded as the render pass does: keys are exact.
        let device_scale = (1. / logical).recip();
        let Some(plan) = crate::svg_scale::svg_raster_plan(size, max_size, device_scale, transform)
        else {
            return;
        };
        let drawn = size.map(|side| side * plan.layout_scale);
        if let Some(scale) = RasterScaleKey::from_scale(plan.raster_scale)
            && self.shows(origin, drawn, transform, plane)
        {
            self.add_job(CacheKey::new(path, scale, style), style);
        }
    }

    fn add_job(&mut self, key: CacheKey, style: SvgStyle) {
        if RESIDENT.lock().unwrap().contains_key(&hash(&key))
            || self.jobs.iter().any(|job| job.key == key)
        {
            return;
        }
        let mut jobs = JOBS.lock().unwrap();
        if let Some(job) = jobs.get(&key).and_then(Weak::upgrade) {
            self.jobs.push(job);
            return;
        }
        let job = Arc::new(Job {
            key: key.clone(),
            style,
            state: Mutex::new(State::Queued(Vec::new())),
            done: Condvar::new(),
        });
        jobs.insert(key, Arc::downgrade(&job));
        drop(jobs);
        enqueue(&job);
        self.jobs.push(job);
    }
}

#[cfg(test)]
#[path = "svg_workers_tests.rs"]
mod tests;
