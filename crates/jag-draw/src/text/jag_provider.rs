impl TextProvider for JagTextProvider {
    fn cache_tag(&self) -> u64 {
        self.font_generation
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn rasterize_run(&self, run: &crate::scene::TextRun) -> Vec<RasterizedGlyph> {
        let antialiasing = self.antialiasing.for_run(run);
        self.place_glyphs(run, |scaler, glyph_id| {
            let image = scaler.render(glyph_id)?;
            let placement = image.placement;
            let mask = self.swash_glyph_mask(
                antialiasing,
                image.content,
                placement.width,
                placement.height,
                &image.data,
            );
            Some((placement, mask))
        })
        .into_iter()
        .map(|(ink, mask)| RasterizedGlyph {
            source: ink.source,
            offset: ink.offset,
            mask,
        })
        .collect()
    }

    fn run_ink(&self, run: &crate::scene::TextRun) -> Option<Vec<GlyphInk>> {
        Some(
            self.place_glyphs(run, |scaler, glyph_id| {
                Some((scaler.placement(glyph_id, &self.glyph_boxes)?, ()))
            })
            .into_iter()
            .map(|(ink, ())| ink)
            .collect(),
        )
    }

    fn shape_paragraph(&self, text: &str, size_px: f32) -> Option<ShapedParagraph> {
        // Use jag-text layout to compute glyph advances; this matches the
        // shaping used for cursor movement and selection and avoids width
        // drift when centering text.
        let layout = self.layout_paragraph(text, size_px, None);
        let mut glyphs = Vec::new();
        for line in layout.lines() {
            for run in &line.runs {
                for (idx, adv) in run.advances.iter().enumerate() {
                    glyphs.push(ShapedGlyph {
                        cluster: run.clusters.get(idx).copied().unwrap_or(0),
                        x_advance: *adv,
                    });
                }
            }
        }
        Some(ShapedParagraph { glyphs })
    }

    fn shape_styled_run(&self, run: &crate::scene::TextRun) -> Option<ShapedParagraph> {
        use jag_text::shaping::hb_tag_from_bytes;
        let face = self.select_face(run);
        let variations = Self::build_variations(run.weight.clamp(100.0, 900.0), run, run.style);
        let variations: Vec<_> = variations
            .iter()
            .map(|(tag, value)| (hb_tag_from_bytes(tag), *value))
            .collect();
        let mut glyphs = Vec::new();
        let mut segments = self.face_segments_for_run(run, &face);
        if run.rtl == Some(true) {
            segments.reverse();
        }
        for segment in segments {
            let text = &run.text[segment.start..segment.end];
            let shaped = shape_styled_segment(run, text, &segment.face, &variations);
            let extra = Self::browser_symbol_advance_floor(text, run.size.max(1.0))
                .map_or(0.0, |floor| (floor - shaped.width).max(0.0));
            for (index, (&cluster, &advance)) in
                shaped.clusters.iter().zip(&shaped.advances).enumerate()
            {
                glyphs.push(ShapedGlyph {
                    cluster: segment.start as u32 + cluster,
                    x_advance: advance + if index == 0 { extra } else { 0.0 },
                });
            }
        }
        Some(ShapedParagraph { glyphs })
    }

    fn line_metrics(&self, px: f32) -> Option<LineMetrics> {
        let m = self.font.scaled_metrics(px.max(1.0));
        Some(LineMetrics {
            ascent: m.ascent,
            descent: m.descent,
            line_gap: m.line_gap,
        })
    }

    fn line_metrics_for_style(
        &self,
        px: f32,
        family: Option<&str>,
        weight: u16,
        style: crate::scene::FontStyle,
    ) -> Option<LineMetrics> {
        // Metrics must resolve a cold family exactly as shaping does; returning
        // the default face here makes layout depend on prior text measurement.
        let face = self.select_face_for_style(family, weight, style);
        let metrics = Self::browser_face_metrics(&face, px.max(1.0));
        Some(LineMetrics {
            ascent: metrics.ascent,
            descent: metrics.descent,
            line_gap: metrics.line_gap,
        })
    }

    fn measure_run(&self, run: &crate::scene::TextRun) -> f32 {
        let size = run.size.max(1.0);
        let face = self.select_face(run);
        let mut segments = self.face_segments_for_run(run, &face);
        if run.rtl == Some(true) {
            segments.reverse();
        }

        // Shape with HarfBuzz — returns the same advances used by rasterize_run,
        // so measurement and rendering always agree.
        let requested_weight = run.weight.clamp(100.0, 900.0);
        let raw_variations = Self::build_variations(requested_weight, run, run.style);
        let mut width = 0.0;
        for segment in segments {
            let text = &run.text[segment.start..segment.end];
            if text.is_empty() {
                continue;
            }
            let shaped = {
                use jag_text::shaping::hb_tag_from_bytes;
                let hb_vars: Vec<_> = raw_variations
                    .iter()
                    .map(|(tag, val)| (hb_tag_from_bytes(tag), *val))
                    .collect();
                shape_styled_segment(run, text, &segment.face, &hb_vars)
            };
            width += Self::browser_symbol_advance_floor(text, size)
                .map(|floor| shaped.width.max(floor))
                .unwrap_or(shaped.width);
        }
        if std::env::var("JAG_TEXT_DEBUG_FAMILY").is_ok()
            && (run.text.contains("Z-Ordering")
                || run.text.contains("Hit Testing")
                || run.text.contains("Depth Buffer")
                || run.text.contains(" System Fonts")
                || run.text.contains(" Opacity")
                || run.text.contains(" Text Runs")
                || run.text.contains(" Inline Block"))
        {
            eprintln!(
                "[TEXT] measure_run text={:?} size={} weight={} width={}",
                run.text, run.size, run.weight, width
            );
        }
        width
    }

    fn register_web_font(
        &self,
        family: &str,
        data: Vec<u8>,
        weight: u16,
        style: crate::scene::FontStyle,
    ) -> anyhow::Result<bool> {
        // Delegate to the concrete JagTextProvider implementation.
        JagTextProvider::register_web_font(self, family, data, weight, style)
    }
}
