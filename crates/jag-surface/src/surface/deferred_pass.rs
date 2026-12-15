//! Recording a Canvas does not require shaders, atlases or GPU render passes.
//! Materialize those resources only when a host actually uses the GPU facade,
//! or ahead of time on a worker when the host knows it will ([`DeferredPass::prewarm`]).
use jag_draw::{PassManager, wgpu};
use std::{
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex, OnceLock, PoisonError},
    thread::JoinHandle,
};

type PassColor = Option<(wgpu::TextureFormat, bool)>;

pub(super) struct DeferredPass {
    device: Arc<wgpu::Device>,
    target: wgpu::TextureFormat,
    color: PassColor,
    value: OnceLock<PassManager>,
    /// A worker building `value` ahead of its first use. Taken (and joined)
    /// by whichever use comes first; `get`/`get_mut` still report `None`
    /// until then, as they would before any use.
    warming: Mutex<Option<JoinHandle<PassManager>>>,
}
impl DeferredPass {
    pub fn new(device: Arc<wgpu::Device>, target: wgpu::TextureFormat) -> Self {
        Self::build(device, target, None)
    }
    pub fn with_color_space(
        device: Arc<wgpu::Device>,
        target: wgpu::TextureFormat,
        offscreen: wgpu::TextureFormat,
        web: bool,
    ) -> Self {
        Self::build(device, target, Some((offscreen, web)))
    }
    fn build(device: Arc<wgpu::Device>, target: wgpu::TextureFormat, color: PassColor) -> Self {
        Self {
            device,
            target,
            color,
            value: OnceLock::new(),
            warming: Mutex::new(None),
        }
    }
    pub fn get(&self) -> Option<&PassManager> {
        self.value.get()
    }
    pub fn get_mut(&mut self) -> Option<&mut PassManager> {
        self.value.get_mut()
    }
    /// Start compiling this pass's shaders and pipelines on a worker thread.
    /// Pipeline creation is most of a first frame's cost on mobile GPUs
    /// (about 0.45 s per pass on a Mali-G57), and a host can overlap it with
    /// page preparation. The first use then waits for the worker instead of
    /// compiling. No-op when the pass already exists or is warming.
    pub fn prewarm(&mut self) {
        if self.value.get().is_some() {
            return;
        }
        let warming = self
            .warming
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if warming.is_some() {
            return;
        }
        let (device, target, color) = (self.device.clone(), self.target, self.color);
        match std::thread::Builder::new()
            .name("jag-pass-warmup".to_string())
            .spawn(move || create(&device, target, color))
        {
            Ok(handle) => *warming = Some(handle),
            // Not fatal: the first use compiles on its own thread as before.
            Err(error) => eprintln!("[gpu-pass-init] could not start the warm-up thread: {error}"),
        }
    }
    /// The warmed pass when a worker built one, otherwise a new one.
    fn materialize(&self) -> PassManager {
        let warming = self
            .warming
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match warming.map(JoinHandle::join) {
            Some(Ok(pass)) => pass,
            // A panicked warm-up falls back to compiling here.
            Some(Err(_)) | None => create(&self.device, self.target, self.color),
        }
    }
}
fn create(
    device: &Arc<wgpu::Device>,
    target: wgpu::TextureFormat,
    color: PassColor,
) -> PassManager {
    if std::env::var_os("JAG_PROFILE_PASSES").is_some() {
        eprintln!(
            "[gpu-pass-init] thread={:?} target={:?} color={:?}\n{}",
            std::thread::current().name(),
            target,
            color,
            std::backtrace::Backtrace::force_capture()
        );
    }
    match color {
        Some((offscreen, web)) => {
            PassManager::new_with_color_space(device.clone(), target, offscreen, web)
        }
        None => PassManager::new(device.clone(), target),
    }
}
impl Deref for DeferredPass {
    type Target = PassManager;
    fn deref(&self) -> &PassManager {
        self.value.get_or_init(|| self.materialize())
    }
}
impl DerefMut for DeferredPass {
    fn deref_mut(&mut self) -> &mut PassManager {
        if self.value.get().is_none() {
            let pass = self.materialize();
            let _ = self.value.set(pass);
        }
        self.value.get_mut().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recording_and_color_selection_allocate_no_passes_then_render_real_pixels() {
        let adapter =
            pollster::block_on(wgpu::Instance::default().request_adapter(&Default::default()))
                .unwrap();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        let mut surface = super::super::JagSurface::new(
            Arc::new(device),
            Arc::new(queue),
            wgpu::TextureFormat::Rgba8UnormSrgb,
        );
        assert!(surface.pass.get().is_none());
        surface.set_web_color_composition(true);
        surface.set_web_color_composition(false);
        surface.set_web_color_composition(true);
        let mut canvas = surface.begin_frame(2, 2);
        canvas.clear(jag_draw::ColorLinPremul::from_srgba_u8([255, 0, 0, 255]));
        let _ = surface.snapshot_external_textures();
        surface.clear_external_textures();
        surface.remove_external_texture(jag_draw::ExternalTextureId(42));
        assert_eq!(surface.prune_expired_external_textures(), 0);
        assert!(surface.pass.get().is_none());
        let (_, _, pixels) = surface.end_frame_headless(canvas).unwrap();
        assert!(surface.pass.get().is_some());
        assert_eq!(&pixels[..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn prewarmed_web_passes_are_taken_by_the_first_frame() {
        let adapter =
            pollster::block_on(wgpu::Instance::default().request_adapter(&Default::default()))
                .unwrap();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        let mut surface = super::super::JagSurface::new(
            Arc::new(device),
            Arc::new(queue),
            wgpu::TextureFormat::Rgba8UnormSrgb,
        );
        surface.prewarm_web_passes();
        // Warming is not using: both passes stay unmaterialized until a frame.
        assert!(surface.pass.get().is_none());
        let group = surface
            .extended_group_pass
            .as_ref()
            .expect("group pass warming");
        assert!(group.warming.lock().unwrap().is_some());
        // Idempotent: a second call neither restarts nor replaces the workers.
        surface.prewarm_web_passes();
        let mut canvas = surface.begin_frame(2, 2);
        canvas.clear(jag_draw::ColorLinPremul::from_srgba_u8([0, 0, 255, 255]));
        let (_, _, pixels) = surface.end_frame_headless(canvas).unwrap();
        assert!(surface.pass.get().is_some());
        assert!(surface.pass.warming.lock().unwrap().is_none());
        assert_eq!(&pixels[..4], &[0, 0, 255, 255]);
    }
}
