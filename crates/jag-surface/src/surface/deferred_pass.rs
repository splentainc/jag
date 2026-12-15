//! Recording a Canvas does not require shaders, atlases or GPU render passes.
//! Materialize those resources only when a host actually uses the GPU facade,
//! or ahead of time on a worker when the host knows it will ([`DeferredPass::prewarm`]).
use jag_draw::{ExternalTextureBindings, ExternalTextureId, PassManager, wgpu};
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
    /// External textures registered before the pass exists. A surface that
    /// only records (its frames present on another thread) keeps every
    /// canvas binding here; the pass takes them when it materializes.
    unbound: Mutex<ExternalTextureBindings>,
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
            unbound: Mutex::default(),
        }
    }
    /// Whether the pass exists yet; tests use it to prove recording built none.
    #[cfg(test)]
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
    /// The warmed pass when a worker built one, otherwise a new one, with
    /// any bindings registered before it existed.
    fn materialize(&self) -> PassManager {
        let warming = self
            .warming
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let mut pass = match warming.map(JoinHandle::join) {
            Some(Ok(pass)) => pass,
            // A panicked warm-up falls back to compiling here.
            Some(Err(_)) | None => create(&self.device, self.target, self.color),
        };
        let unbound =
            std::mem::take(&mut *self.unbound.lock().unwrap_or_else(PoisonError::into_inner));
        if !unbound.is_empty() {
            pass.install_external_textures(&unbound);
        }
        pass
    }
    fn unbound_mut(&mut self) -> &mut ExternalTextureBindings {
        self.unbound
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
    }
    /// Register a canvas texture without building the pass to hold it.
    pub fn register_linear_external_texture_with_lifetime(
        &mut self,
        id: ExternalTextureId,
        view: wgpu::TextureView,
        owner: Arc<dyn std::any::Any + Send + Sync>,
        lifetime: std::sync::Weak<()>,
    ) {
        match self.value.get_mut() {
            Some(pass) => {
                pass.register_linear_external_texture_with_lifetime(id, view, owner, lifetime)
            }
            None => self
                .unbound_mut()
                .register_linear_with_lifetime(id, view, owner, lifetime),
        }
    }
    pub fn snapshot_external_textures(&self) -> ExternalTextureBindings {
        match self.value.get() {
            Some(pass) => pass.snapshot_external_textures(),
            None => self
                .unbound
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .snapshot(),
        }
    }
    pub fn clear_external_textures(&mut self) {
        *self.unbound_mut() = ExternalTextureBindings::default();
        if let Some(pass) = self.value.get_mut() {
            pass.clear_external_textures();
        }
    }
    pub fn remove_external_texture(&mut self, id: ExternalTextureId) {
        self.unbound_mut().remove(id);
        if let Some(pass) = self.value.get_mut() {
            pass.remove_external_texture(id);
        }
    }
    pub fn prune_expired_external_textures(&mut self) -> usize {
        let unbound = self.unbound_mut().prune_expired();
        unbound
            + self
                .value
                .get_mut()
                .map_or(0, PassManager::prune_expired_external_textures)
    }
    /// Carry bindings a replaced, never-materialized pass was holding.
    pub fn adopt_unbound_from(&mut self, old: &mut Self) {
        let unbound = std::mem::take(old.unbound_mut());
        if unbound.is_empty() {
            return;
        }
        match self.value.get_mut() {
            Some(pass) => pass.install_external_textures(&unbound),
            None => *self.unbound_mut() = unbound,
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
    fn canvas_bindings_wait_for_the_pass_and_move_into_it() {
        let adapter =
            pollster::block_on(wgpu::Instance::default().request_adapter(&Default::default()))
                .unwrap();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        let device = Arc::new(device);
        let mut surface = super::super::JagSurface::new(
            device.clone(),
            Arc::new(queue),
            wgpu::TextureFormat::Rgba8UnormSrgb,
        );
        let bind = |surface: &mut super::super::JagSurface, id: u64, lifetime: &Arc<()>| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            surface.register_linear_external_texture_with_lifetime(
                ExternalTextureId(id),
                texture.create_view(&Default::default()),
                Arc::new(texture),
                Arc::downgrade(lifetime),
            );
        };
        let (kept, retired) = (Arc::new(()), Arc::new(()));
        bind(&mut surface, 1, &kept);
        bind(&mut surface, 2, &retired);
        // Binding a canvas on a recording surface builds no pass, and a
        // color-space switch carries the bindings to the replacement pass.
        surface.set_web_color_composition(true);
        assert!(surface.pass.get().is_none());
        assert!(!surface.snapshot_external_textures().is_empty());
        drop(retired);
        assert_eq!(surface.prune_expired_external_textures(), 1);
        assert!(surface.pass.get().is_none());
        // A surface that also presents hands them to the pass it builds.
        assert_eq!(surface.pass_manager().external_texture_count(), 1);
        surface.clear_external_textures();
        assert!(surface.snapshot_external_textures().is_empty());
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
