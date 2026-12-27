/// Fonts at one size whose glyph boxes stay cached. Zooming or animating a
/// font size makes new ones without limit.
const GLYPH_BOX_FONTS: usize = 256;

/// Everything besides the glyph id that decides a glyph's box.
#[derive(Clone, PartialEq, Eq, Hash)]
struct GlyphBoxKey {
    font_data: usize,
    font_offset: u32,
    size_bits: u32,
    embolden_bits: u32,
    coords: Vec<swash::NormalizedCoord>,
    emoji: bool,
}

struct FontGlyphBoxes {
    /// Keeps `GlyphBoxKey::font_data` from being reused by another font.
    _face: jag_text::FontFace,
    boxes: std::sync::Mutex<std::collections::HashMap<u16, Option<swash::zeno::Placement>>>,
}

type GlyphBoxCache =
    std::sync::Mutex<std::collections::HashMap<GlyphBoxKey, std::sync::Arc<FontGlyphBoxes>>>;

/// One font at one size. The scaler is built on first use, because preparing
/// its hinting is wasted when every box is already cached.
struct GlyphScaler<'a> {
    face: &'a jag_text::FontFace,
    font: swash::FontRef<'a>,
    size: f32,
    coords: &'a [swash::NormalizedCoord],
    embolden: f32,
    emoji: bool,
    renderer: &'a swash::scale::Render<'a>,
    context: Option<&'a mut swash::scale::ScaleContext>,
    scaler: Option<swash::scale::Scaler<'a>>,
    boxes: Option<std::sync::Arc<FontGlyphBoxes>>,
}

impl<'a> GlyphScaler<'a> {
    fn scaler(&mut self) -> &mut swash::scale::Scaler<'a> {
        let context = &mut self.context;
        self.scaler.get_or_insert_with(|| {
            context
                .take()
                .expect("the scaler is built once")
                .builder(self.font)
                .size(self.size)
                .hint(!self.emoji)
                .normalized_coords(self.coords)
                .build()
        })
    }

    fn render(&mut self, glyph_id: u16) -> Option<swash::scale::image::Image> {
        let renderer = self.renderer;
        renderer.render(self.scaler(), glyph_id)
    }

    /// The placement `render` would report.
    fn placement(
        &mut self,
        glyph_id: u16,
        cache: &GlyphBoxCache,
    ) -> Option<swash::zeno::Placement> {
        let boxes = match &self.boxes {
            Some(boxes) => boxes.clone(),
            None => {
                let boxes = self.cached_boxes(cache);
                self.boxes.insert(boxes).clone()
            }
        };
        if let Some(&placement) = boxes.boxes.lock().unwrap().get(&glyph_id) {
            return placement;
        }
        let placement = self.measure(glyph_id);
        boxes.boxes.lock().unwrap().insert(glyph_id, placement);
        placement
    }

    fn cached_boxes(&self, cache: &GlyphBoxCache) -> std::sync::Arc<FontGlyphBoxes> {
        let key = GlyphBoxKey {
            font_data: self.font.data.as_ptr() as usize,
            font_offset: self.font.offset,
            size_bits: self.size.to_bits(),
            embolden_bits: self.embolden.to_bits(),
            coords: self.coords.to_vec(),
            emoji: self.emoji,
        };
        let mut cache = cache.lock().unwrap();
        if cache.len() >= GLYPH_BOX_FONTS && !cache.contains_key(&key) {
            cache.clear();
        }
        cache
            .entry(key)
            .or_insert_with(|| {
                std::sync::Arc::new(FontGlyphBoxes {
                    _face: self.face.clone(),
                    boxes: Default::default(),
                })
            })
            .clone()
    }

    fn measure(&mut self, glyph_id: u16) -> Option<swash::zeno::Placement> {
        // Emoji prefer color sources, and glyphs without an outline are
        // bitmaps. Only drawing tells how those are placed.
        if !self.emoji
            && let Some(mut outline) = self.scaler().scale_outline(glyph_id)
        {
            if self.embolden != 0.0 {
                outline.embolden(self.embolden, self.embolden);
            }
            return Some(outline_placement(&outline));
        }
        self.render(glyph_id).map(|image| image.placement)
    }
}

/// The placement zeno gives a filled outline mask: whole pixels around the
/// outline, plus one empty column on each side.
fn outline_placement(outline: &swash::scale::outline::Outline) -> swash::zeno::Placement {
    let bounds = swash::zeno::bounds(outline.path(), swash::zeno::Fill::NonZero, None);
    let (min, max) = (bounds.min.floor(), bounds.max.ceil());
    let height = max.y - min.y;
    swash::zeno::Placement {
        left: (min.x - 1.0) as i32,
        top: (min.y + height) as i32,
        width: (max.x - min.x) as u32 + 2,
        height: height as u32,
    }
}

impl JagTextProvider {
    /// Shape a run and position each glyph that has ink. `draw` returns the
    /// glyph's placement and whatever the caller wants to keep with it.
    fn place_glyphs<T>(
        &self,
        run: &crate::scene::TextRun,
        mut draw: impl FnMut(&mut GlyphScaler<'_>, u16) -> Option<(swash::zeno::Placement, T)>,
    ) -> Vec<(GlyphInk, T)> {
        use swash::FontRef;
        use swash::scale::{Render, ScaleContext, Source, StrikeWith};

        let size = run.size.max(1.0);
        let antialiasing = self.antialiasing.for_run(run);
        let face = self.select_face(run);
        let mut segments = self.face_segments_for_run(run, &face);
        if run.rtl == Some(true) {
            segments.reverse();
        }

        // Build variation settings for variable fonts (wght, opsz, ital, slnt).
        let requested_weight = run.weight.clamp(100.0, 900.0);
        let raw_variations = Self::build_variations(requested_weight, run, run.style);
        let mut renderer = Render::new(&[
            Source::Outline,
            Source::Bitmap(StrikeWith::BestFit),
            Source::ColorBitmap(StrikeWith::BestFit),
        ]);
        if matches!(antialiasing, TextAntialiasing::Subpixel) {
            renderer.format(swash::zeno::Format::Subpixel);
        }
        let stem_embolden = self.browser_stem_embolden_px(run, antialiasing);
        if stem_embolden > 0.0 {
            renderer.embolden(stem_embolden);
        }
        let emoji_renderer = Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Bitmap(StrikeWith::BestFit),
            Source::Outline,
        ]);

        let mut out = Vec::new();
        let mut pen_x: f32 = 0.0;

        for segment in segments {
            let text = &run.text[segment.start..segment.end];
            if text.is_empty() {
                continue;
            }
            let segment_x = pen_x;
            let mut segment_advance = 0.0;

            let shaped = {
                use jag_text::shaping::hb_tag_from_bytes;
                let hb_vars: Vec<_> = raw_variations
                    .iter()
                    .map(|(tag, val)| (hb_tag_from_bytes(tag), *val))
                    .collect();
                shape_styled_segment(run, text, &segment.face, &hb_vars)
            };

            let font_ref = FontRef::from_index(segment.face.borrowed_bytes(), segment.face.index())
                .expect("jag-text FontFace bytes should be a valid swash FontRef");
            let norm_coords: Vec<swash::NormalizedCoord> = font_ref
                .variations()
                .normalized_coords(&raw_variations)
                .collect();

            let mut ctx = ScaleContext::new();
            let mut scaler = GlyphScaler {
                face: &segment.face,
                font: font_ref,
                size,
                coords: &norm_coords,
                embolden: stem_embolden,
                emoji: false,
                renderer: &renderer,
                context: Some(&mut ctx),
                scaler: None,
                boxes: None,
            };
            let symbol_advance_floor = Self::browser_symbol_advance_floor(text, size);
            let shaped_advance = shaped.width;
            let glyph_x_adjust = symbol_advance_floor
                .map(|floor| ((floor - shaped_advance).max(0.0)) * 0.5)
                .unwrap_or(0.0);

            for idx in 0..shaped.glyphs.len() {
                let cluster = shaped.clusters[idx] as usize;
                let end = shaped
                    .clusters
                    .iter()
                    .map(|&byte| byte as usize)
                    .filter(|&byte| byte > cluster)
                    .min()
                    .unwrap_or(text.len());
                let glyph_id = shaped.glyphs[idx];
                let glyph_pos = &shaped.positions[idx];
                let place = |placement: swash::zeno::Placement| GlyphInk {
                    source: Some(segment.start + cluster..segment.start + end),
                    offset: [
                        segment_x + glyph_x_adjust + glyph_pos.x_offset + placement.left as f32,
                        glyph_pos.y_offset - placement.top as f32,
                    ],
                    width: placement.width,
                    height: placement.height,
                };

                if glyph_id == 0 {
                    let emoji = self.fallback_emoji_font().and_then(|face| {
                        let ch = text[cluster..].chars().next()?;
                        let font = FontRef::from_index(face.borrowed_bytes(), 0)?;
                        let emoji_gid = font.charmap().map(ch);
                        if emoji_gid == 0 {
                            return None;
                        }
                        let mut ctx = ScaleContext::new();
                        let mut scaler = GlyphScaler {
                            face,
                            font,
                            size,
                            coords: &[],
                            embolden: 0.0,
                            emoji: true,
                            renderer: &emoji_renderer,
                            context: Some(&mut ctx),
                            scaler: None,
                            boxes: None,
                        };
                        draw(&mut scaler, emoji_gid)
                            .filter(|(placement, _)| placement.width > 0 && placement.height > 0)
                    });
                    segment_advance += match emoji {
                        Some((placement, drawn)) => {
                            out.push((place(placement), drawn));
                            placement.width as f32
                        }
                        None => size * 0.5,
                    };
                    continue;
                }

                if let Some((placement, drawn)) = draw(&mut scaler, glyph_id)
                    && placement.width > 0
                    && placement.height > 0
                {
                    out.push((place(placement), drawn));
                }

                segment_advance += shaped.advances[idx];
            }
            if let Some(floor) = symbol_advance_floor {
                segment_advance = segment_advance.max(floor);
            }
            pen_x = segment_x + segment_advance;
        }

        out
    }
}
