// Bound retained raster bytes as well as run count. Navigation may introduce
// different paragraphs with very different mask sizes; an entry limit alone
// leaves that storage uncontrolled. Callers keep independent Arc leases.
const GLYPH_RUN_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// A glyph record whose runs can be cached by [`GlyphRunCache`].
trait CachedGlyph {
    /// Bytes owned outside the record itself.
    fn heap_bytes(&self) -> usize;
}

impl CachedGlyph for RasterizedGlyph {
    fn heap_bytes(&self) -> usize {
        match &self.mask {
            GlyphMask::Subpixel(mask) => mask.data.capacity(),
            GlyphMask::Color(mask) => mask.data.capacity(),
        }
    }
}

struct CachedGlyphRun<G> {
    key: GlyphRunKey,
    glyphs: std::sync::Arc<Vec<G>>,
    bytes: usize,
    /// Neighbours in use order, as slot indices.
    newer: Option<usize>,
    older: Option<usize>,
}

struct GlyphRunState<G> {
    map: std::collections::HashMap<GlyphRunKey, usize>,
    slots: Vec<Option<CachedGlyphRun<G>>>,
    free: Vec<usize>,
    newest: Option<usize>,
    oldest: Option<usize>,
    bytes: usize,
}

impl<G> Default for GlyphRunState<G> {
    fn default() -> Self {
        Self {
            map: Default::default(),
            slots: Vec::new(),
            free: Vec::new(),
            newest: None,
            oldest: None,
            bytes: 0,
        }
    }
}

impl<G> GlyphRunState<G> {
    fn slot(&mut self, index: usize) -> &mut CachedGlyphRun<G> {
        self.slots[index].as_mut().expect("linked slot is occupied")
    }

    fn unlink(&mut self, index: usize) {
        let slot = self.slot(index);
        let (newer, older) = (slot.newer.take(), slot.older.take());
        match newer {
            Some(newer) => self.slot(newer).older = older,
            None => self.newest = older,
        }
        match older {
            Some(older) => self.slot(older).newer = newer,
            None => self.oldest = newer,
        }
    }

    fn link_newest(&mut self, index: usize) {
        let previous = self.newest.replace(index);
        self.slot(index).older = previous;
        match previous {
            Some(previous) => self.slot(previous).newer = Some(index),
            None => self.oldest = Some(index),
        }
    }

    /// Return the run and make it the most recently used.
    fn touch(&mut self, key: &GlyphRunKey) -> Option<std::sync::Arc<Vec<G>>> {
        let index = *self.map.get(key)?;
        self.unlink(index);
        self.link_newest(index);
        Some(self.slot(index).glyphs.clone())
    }

    fn push(&mut self, run: CachedGlyphRun<G>) {
        self.bytes += run.bytes;
        let key = run.key.clone();
        let index = self.free.pop().unwrap_or(self.slots.len());
        if index == self.slots.len() {
            self.slots.push(Some(run));
        } else {
            self.slots[index] = Some(run);
        }
        self.map.insert(key, index);
        self.link_newest(index);
    }

    /// Drop the least recently used run. False when the cache is empty.
    fn evict(&mut self) -> bool {
        let Some(index) = self.oldest else {
            return false;
        };
        self.unlink(index);
        let run = self.slots[index].take().expect("linked slot is occupied");
        self.free.push(index);
        self.map.remove(&run.key);
        self.bytes -= run.bytes;
        true
    }
}

/// Least-recently-used cache of glyph runs with constant-time lookup and eviction.
struct GlyphRunCache<G> {
    state: std::sync::Mutex<GlyphRunState<G>>,
    max_entries: usize,
}

impl<G: CachedGlyph> GlyphRunCache<G> {
    fn new(max_entries: usize) -> Self {
        Self {
            state: Default::default(),
            max_entries: max_entries.max(1),
        }
    }

    fn get(&self, key: &GlyphRunKey) -> Option<std::sync::Arc<Vec<G>>> {
        self.state.lock().unwrap().touch(key)
    }

    fn insert(&self, key: GlyphRunKey, glyphs: Vec<G>) -> std::sync::Arc<Vec<G>> {
        let mut state = self.state.lock().unwrap();
        if let Some(glyphs) = state.touch(&key) {
            return glyphs;
        }
        let bytes = glyph_run_bytes(&key, &glyphs);
        let glyphs = std::sync::Arc::new(glyphs);
        // A large answer still renders; it must not displace the entire hot
        // working set or become an unbounded cache entry.
        if bytes > GLYPH_RUN_CACHE_BYTES {
            return glyphs;
        }
        while (state.map.len() >= self.max_entries
            || state.bytes.saturating_add(bytes) > GLYPH_RUN_CACHE_BYTES)
            && state.evict()
        {}
        state.push(CachedGlyphRun {
            key,
            glyphs: glyphs.clone(),
            bytes,
            newer: None,
            older: None,
        });
        glyphs
    }

    fn clear(&self) {
        *self.state.lock().unwrap() = GlyphRunState::default();
    }
}

fn glyph_run_bytes<G: CachedGlyph>(key: &GlyphRunKey, glyphs: &Vec<G>) -> usize {
    glyphs
        .iter()
        .fold(0usize, |bytes, glyph| {
            bytes.saturating_add(glyph.heap_bytes())
        })
        .saturating_add(glyphs.capacity().saturating_mul(std::mem::size_of::<G>()))
        .saturating_add(
            key.features
                .capacity()
                .saturating_mul(std::mem::size_of::<crate::scene::TextFeature>()),
        )
        .saturating_add(
            std::mem::size_of::<GlyphRunKey>() + std::mem::size_of::<CachedGlyphRun<G>>(),
        )
}
