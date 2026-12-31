use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
#[path = "allocator_pool.rs"]
mod pool;
use pool::ResourcePool;

use crate::gpu_texture::{Texture2dSpec, create_default_texture_view, create_texture_2d};
use crate::gpu_transfer::allocate_buffer_resource;

#[derive(Debug)]
pub struct OwnedTexture {
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub key: TexKey,
}

#[derive(Debug)]
pub struct OwnedBuffer {
    pub buffer: wgpu::Buffer,
    pub key: BufKey,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TexKey {
    pub width: u32,
    pub height: u32,
    pub format: wgpu::TextureFormat,
    pub usage: wgpu::TextureUsages,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct BufKey {
    pub size: u64,
    pub usage: wgpu::BufferUsages,
}

/// Idle pooled textures are kept up to this many bytes, or [`LARGEST_TEXTURES_KEPT`]
/// times the largest texture now idle, whichever is larger; the
/// oldest released go first. Render targets are pooled by exact size and every
/// effect layer renders at its own size, so an unbounded pool kept a colour and
/// depth target for every layer size ever drawn: on Android it grew from 27 MB to
/// 65 MB (and on) within a minute of scrolling one list.
const MIN_IDLE_TEXTURE_BYTES: u64 = 32 * 1024 * 1024;

/// Room for a full-screen colour target, its same-size snapshot and a depth
/// target to stay idle together. A flat 32 MiB could not hold two 1080x2400
/// Rgba16Float targets (19.8 MiB each), so one was evicted and recreated every
/// frame; scaling with the largest idle texture also covers Retina and 4K.
const LARGEST_TEXTURES_KEPT: u64 = 3;

/// An idle texture not taken back within this many frames is dropped. Targets
/// a page reuses every frame never get this old; a one-off texture (a large
/// effect layer drawn once) does, and with it goes the raised byte bound it
/// brought, which otherwise held three times its size for the life of the app.
const IDLE_TEXTURE_FRAMES: u64 = 240;

/// Simple render allocator with basic pooling for textures and buffers.
pub struct RenderAllocator {
    device: Arc<wgpu::Device>,
    /// Bounded in bytes by the largest idle texture and in age by frames.
    texture_pool: IdlePool<wgpu::Texture>,
    /// LRU, bounded in bytes and in entries.
    buffer_pool: ResourcePool<BufKey, wgpu::Buffer>,
}

/// Idle items by key, bounded in bytes and in age; the oldest released are
/// dropped first.
struct IdlePool<T> {
    by_key: HashMap<TexKey, Vec<T>>,
    /// One entry per idle item, in release order, with the frame it was released.
    order: VecDeque<(TexKey, u64)>,
    bytes: u64,
    min_bytes: u64,
    /// Frames counted by [`IdlePool::tick`].
    frame: u64,
}

impl<T> IdlePool<T> {
    fn new(min_bytes: u64) -> Self {
        Self {
            by_key: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            min_bytes,
            frame: 0,
        }
    }

    /// The largest texture now idle.
    fn largest(&self) -> u64 {
        self.by_key.keys().map(texture_bytes).max().unwrap_or(0)
    }

    /// The byte bound in force: never below `min_bytes`, and always room for
    /// [`LARGEST_TEXTURES_KEPT`] of the largest idle texture, so a single large
    /// release can neither be refused nor empty the pool of everything else.
    fn bound(&self) -> u64 {
        self.min_bytes
            .max(self.largest().saturating_mul(LARGEST_TEXTURES_KEPT))
    }

    /// Start a new frame, dropping items idle for more than `max_age` frames.
    /// Returns how many were dropped.
    fn tick(&mut self, max_age: u64) -> usize {
        self.frame += 1;
        let mut dropped = 0;
        while let Some(&(key, released)) = self.order.front()
            && self.frame - released > max_age
        {
            self.order.pop_front();
            self.drop_oldest_of(key);
            dropped += 1;
        }
        dropped
    }

    /// Drop every idle item.
    fn clear(&mut self) {
        self.by_key.clear();
        self.order.clear();
        self.bytes = 0;
    }

    /// Remove the oldest idle item of `key` (the front of its release order).
    fn drop_oldest_of(&mut self, key: TexKey) {
        if let Some(items) = self.by_key.get_mut(&key)
            && !items.is_empty()
        {
            items.remove(0);
            if items.is_empty() {
                self.by_key.remove(&key);
            }
            self.bytes = self.bytes.saturating_sub(texture_bytes(&key));
        }
    }

    /// The most recently released item for `key`, if any.
    fn take(&mut self, key: TexKey) -> Option<T> {
        let items = self.by_key.get_mut(&key)?;
        let item = items.pop()?;
        if items.is_empty() {
            // Keep the map to the sizes actually idle; a resize drag would
            // otherwise leave an empty entry for every size it passed through.
            self.by_key.remove(&key);
        }
        if let Some(index) = self.order.iter().rposition(|(queued, _)| *queued == key) {
            self.order.remove(index);
        }
        self.bytes = self.bytes.saturating_sub(texture_bytes(&key));
        Some(item)
    }

    /// Keep `item` for reuse, then drop the oldest idle items until the pool is
    /// back within its byte bound. Returns how many were dropped.
    fn put(&mut self, key: TexKey, item: T) -> usize {
        self.by_key.entry(key).or_default().push(item);
        self.order.push_back((key, self.frame));
        self.bytes += texture_bytes(&key);
        let bound = self.bound();
        let mut dropped = 0;
        while self.bytes > bound {
            let Some((oldest, _)) = self.order.pop_front() else {
                break;
            };
            self.drop_oldest_of(oldest);
            dropped += 1;
        }
        dropped
    }
}

/// Memory a pooled texture holds: texel size × pixels. (`target_pixel_byte_cost`
/// is WebGPU's attachment limit cost — 8 for RGBA8 — not storage.)
fn texture_bytes(key: &TexKey) -> u64 {
    let per_pixel = key
        .format
        .block_copy_size(None)
        .or_else(|| {
            key.format
                .block_copy_size(Some(wgpu::TextureAspect::DepthOnly))
        })
        .unwrap_or(4);
    u64::from(key.width) * u64::from(key.height) * u64::from(per_pixel)
}

fn pooled_buffer_size(size: u64) -> u64 {
    let size = size.max(4);
    if size <= 1_048_576 {
        size.next_power_of_two()
    } else {
        let alignment = 1_048_576;
        size.div_ceil(alignment) * alignment
    }
}

impl RenderAllocator {
    pub fn new(device: Arc<wgpu::Device>) -> Self {
        Self {
            device,
            texture_pool: IdlePool::new(MIN_IDLE_TEXTURE_BYTES),
            buffer_pool: ResourcePool::new(16 * 1024 * 1024, 128),
        }
    }

    /// Start a frame: idle textures not reused for [`IDLE_TEXTURE_FRAMES`]
    /// frames are dropped.
    pub fn begin_frame(&mut self) {
        self.texture_pool.tick(IDLE_TEXTURE_FRAMES);
    }

    /// Drop every idle texture and buffer, for a memory warning. Anything in
    /// use is untouched; the pools refill as frames need them.
    pub fn release_idle(&mut self) {
        self.texture_pool.clear();
        self.buffer_pool.clear();
    }

    pub fn end_frame(&mut self) {
        // Callers explicitly release resources after their last encoded use.
    }

    pub fn allocate_texture(&mut self, key: TexKey) -> OwnedTexture {
        let texture = self.texture_pool.take(key).unwrap_or_else(|| {
            create_texture_2d(
                &self.device,
                "alloc:tex",
                Texture2dSpec {
                    width: key.width,
                    height: key.height,
                    format: key.format,
                    usage: key.usage,
                },
            )
        });
        let view = create_default_texture_view(&texture);
        OwnedTexture { texture, view, key }
    }

    pub fn release_texture(&mut self, tex: OwnedTexture) {
        // A dropped texture is freed once the GPU has finished with it.
        self.texture_pool.put(tex.key, tex.texture);
        self.profile_idle_storage();
    }

    pub fn allocate_buffer(&mut self, key: BufKey) -> OwnedBuffer {
        let key = BufKey {
            size: pooled_buffer_size(key.size),
            usage: key.usage,
        };
        let buffer = self.buffer_pool.take(&key).unwrap_or_else(|| {
            allocate_buffer_resource(&self.device, "alloc:buf", key.size, key.usage)
        });
        OwnedBuffer { buffer, key }
    }

    pub fn release_buffer(&mut self, buf: OwnedBuffer) {
        self.buffer_pool.put(buf.key, buf.buffer, buf.key.size);
        self.profile_idle_storage();
    }

    fn profile_idle_storage(&self) {
        if std::env::var_os("JAG_PROFILE_ALLOCATOR").is_some() {
            eprintln!(
                "[gpu-idle-pool] textures={} buffers={}",
                self.texture_pool.bytes,
                self.buffer_pool.bytes()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(width: u32, height: u32) -> TexKey {
        TexKey {
            width,
            height,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        }
    }

    #[test]
    fn idle_textures_are_reused_by_exact_key() {
        let mut pool = IdlePool::new(u64::MAX);
        pool.put(key(64, 64), 1u32);
        assert_eq!(pool.take(key(64, 32)), None);
        assert_eq!(pool.take(key(64, 64)), Some(1));
        assert_eq!(pool.take(key(64, 64)), None);
        assert_eq!(pool.bytes, 0);
    }

    fn float_key(width: u32, height: u32) -> TexKey {
        TexKey {
            width,
            height,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        }
    }

    fn consistent<T>(pool: &IdlePool<T>) -> bool {
        pool.order.len() == pool.by_key.values().map(Vec::len).sum::<usize>()
            && pool.by_key.values().all(|items| !items.is_empty())
    }

    #[test]
    fn a_stream_of_distinct_sizes_stays_within_the_byte_bound() {
        // 100×100..199×100 RGBA8: 40,000..79,600 bytes each. The bound settles at
        // three times the largest (238,800), so only the newest few stay idle.
        let mut pool = IdlePool::new(80_000);
        let mut dropped = 0;
        for size in 100..200 {
            dropped += pool.put(key(size, 100), size);
        }
        assert_eq!(pool.bound(), 3 * texture_bytes(&key(199, 100)));
        assert!(
            pool.bytes <= pool.bound(),
            "pool holds {} bytes",
            pool.bytes
        );
        assert!(consistent(&pool));
        assert!(dropped >= 95, "only {dropped} dropped");
        // The newest survive; the oldest went first.
        assert_eq!(pool.take(key(199, 100)), Some(199));
        assert_eq!(pool.take(key(100, 100)), None);
    }

    #[test]
    fn one_oversized_release_does_not_empty_the_pool() {
        // Review jag#7 1.1: with a flat bound, a single texture larger than the
        // bound evicted every older idle texture and then itself.
        let mut pool = IdlePool::new(80_000);
        pool.put(key(100, 100), 1u32);
        pool.put(key(101, 100), 2);
        let dropped = pool.put(key(400, 400), 3); // 640,000 bytes, 8x the minimum
        assert_eq!(dropped, 0);
        assert_eq!(pool.take(key(100, 100)), Some(1));
        assert_eq!(pool.take(key(101, 100)), Some(2));
        assert_eq!(pool.take(key(400, 400)), Some(3));
        assert!(consistent(&pool));
    }

    #[test]
    fn a_full_screen_colour_target_and_its_snapshot_both_stay_idle() {
        // Two 1080x2400 Rgba16Float targets are 39.6 MiB together: more than the
        // 32 MiB minimum, so a flat bound recreated one of them every frame.
        let mut pool = IdlePool::new(MIN_IDLE_TEXTURE_BYTES);
        let screen = float_key(1080, 2400);
        assert!(2 * texture_bytes(&screen) > MIN_IDLE_TEXTURE_BYTES);
        assert_eq!(pool.put(screen, "colour"), 0);
        assert_eq!(pool.put(screen, "snapshot"), 0);
        assert_eq!(pool.take(screen), Some("snapshot"));
        assert_eq!(pool.take(screen), Some("colour"));
    }

    #[test]
    fn taking_the_last_item_of_a_size_forgets_that_size() {
        let mut pool = IdlePool::new(u64::MAX);
        for width in 10..20 {
            pool.put(key(width, 10), width);
            assert_eq!(pool.take(key(width, 10)), Some(width));
        }
        assert!(
            pool.by_key.is_empty(),
            "{} empty entries left",
            pool.by_key.len()
        );
        assert!(pool.order.is_empty());
        assert_eq!(pool.bytes, 0);
    }

    #[test]
    fn taking_keeps_the_release_order_consistent() {
        let mut pool = IdlePool::new(u64::MAX);
        pool.put(key(10, 10), 1u32);
        pool.put(key(20, 20), 2);
        pool.put(key(10, 10), 3);
        assert_eq!(pool.take(key(10, 10)), Some(3));
        assert_eq!(
            pool.order.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
            vec![key(10, 10), key(20, 20)]
        );
        assert_eq!(
            pool.bytes,
            texture_bytes(&key(10, 10)) + texture_bytes(&key(20, 20))
        );
    }

    #[test]
    fn a_one_off_large_texture_ages_out_and_takes_its_bound_with_it() {
        // Review jag#7 D2: the bound followed the largest texture ever seen, so
        // one huge texture held a ceiling of three times its size for good.
        let mut pool = IdlePool::new(80_000);
        pool.put(key(1000, 1000), "huge"); // 4,000,000 bytes
        assert_eq!(pool.bound(), 3 * texture_bytes(&key(1000, 1000)));
        for _ in 0..IDLE_TEXTURE_FRAMES {
            assert_eq!(pool.tick(IDLE_TEXTURE_FRAMES), 0);
        }
        assert_eq!(pool.tick(IDLE_TEXTURE_FRAMES), 1, "dropped once too old");
        assert_eq!(pool.bytes, 0);
        assert_eq!(pool.bound(), 80_000);
        assert!(consistent(&pool));
    }

    #[test]
    fn textures_reused_every_frame_never_age_out() {
        let mut pool = IdlePool::new(MIN_IDLE_TEXTURE_BYTES);
        let screen = float_key(1080, 2400);
        pool.put(screen, 1u32);
        for _ in 0..(IDLE_TEXTURE_FRAMES * 3) {
            assert_eq!(pool.tick(IDLE_TEXTURE_FRAMES), 0);
            let texture = pool.take(screen).expect("still idle");
            pool.put(screen, texture);
        }
        assert!(consistent(&pool));
    }

    #[test]
    fn only_items_older_than_the_limit_are_dropped() {
        let mut pool = IdlePool::new(u64::MAX);
        pool.put(key(10, 10), "old");
        for _ in 0..10 {
            pool.tick(IDLE_TEXTURE_FRAMES);
        }
        pool.put(key(20, 20), "new");
        for _ in 0..(IDLE_TEXTURE_FRAMES - 10) {
            pool.tick(IDLE_TEXTURE_FRAMES);
        }
        assert_eq!(pool.tick(IDLE_TEXTURE_FRAMES), 1);
        assert_eq!(pool.take(key(10, 10)), None);
        assert_eq!(pool.take(key(20, 20)), Some("new"));
    }

    #[test]
    fn clear_drops_everything() {
        let mut pool = IdlePool::new(u64::MAX);
        pool.put(key(10, 10), 1u32);
        pool.put(key(20, 20), 2);
        pool.clear();
        assert_eq!(pool.bytes, 0);
        assert!(pool.order.is_empty() && pool.by_key.is_empty());
    }
}
