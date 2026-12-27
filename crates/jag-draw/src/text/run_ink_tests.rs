use super::*;
use crate::scene::{ColorLinPremul, FontStyle, TextRun, TextSourceSlice};

const GEIST: &[u8] = include_bytes!("../../../../fonts/Geist/Geist-VariableFont_wght.ttf");

fn run(text: &str, size: f32, scale: f32) -> TextRun {
    TextRun {
        features: Vec::new(),
        spacing: None,
        rtl: None,
        source: None,
        text: text.into(),
        pos: [0.0; 2],
        size: size * scale,
        logical_size: size,
        color: ColorLinPremul::rgba(0, 0, 0, 255),
        weight: 400.0,
        style: FontStyle::Normal,
        family: None,
    }
}

fn drawn(provider: &JagTextProvider, run: &TextRun) -> Vec<GlyphInk> {
    provider
        .rasterize_run(run)
        .iter()
        .map(GlyphInk::from)
        .collect()
}

/// Compare twice: the second answer comes from the glyph box cache.
fn assert_ink_matches(provider: &JagTextProvider, run: &TextRun) {
    let drawn = drawn(provider, run);
    for pass in ["measured", "cached"] {
        assert_eq!(
            provider.run_ink(run).unwrap(),
            drawn,
            "{pass} {:?} at {} weight {}",
            run.text,
            run.size,
            run.weight
        );
    }
}

#[test]
fn measured_ink_equals_drawn_ink_at_every_size_weight_and_antialiasing() {
    let mut provider = JagTextProvider::from_bytes(GEIST, SubpixelOrientation::RGB).unwrap();
    for antialiasing in [TextAntialiasing::Subpixel, TextAntialiasing::Grayscale] {
        provider.antialiasing = antialiasing;
        for size in [9.0, 13.3, 14.0, 16.0, 31.7, 72.0] {
            for scale in [1.0, 2.0] {
                for weight in [100.0, 400.0, 650.0, 900.0] {
                    let mut run = run("Row 17: fjord, ÀÿQg|_ .", size, scale);
                    run.weight = weight;
                    assert_ink_matches(&provider, &run);
                }
            }
        }
    }
}

#[test]
fn measured_ink_equals_drawn_ink_for_fallback_scripts_emoji_and_symbols() {
    let provider = JagTextProvider::from_system_fonts(SubpixelOrientation::RGB).unwrap();
    for text in [
        "office café",
        "العربية",
        "हिन्दी",
        "漢字かな",
        "ok 😀 👩‍🚀 ★ ✓",
        "\u{10ffff}",
    ] {
        for scale in [1.0, 2.0] {
            for style in [FontStyle::Normal, FontStyle::Italic] {
                let mut run = run(text, 15.0, scale);
                run.style = style;
                run.rtl = Some(text.starts_with('ا'));
                assert_ink_matches(&provider, &run);
            }
        }
    }
}

#[test]
fn source_fragments_measure_the_same_ink_they_draw() {
    let provider = JagTextProvider::from_bytes(GEIST, SubpixelOrientation::RGB).unwrap();
    let text = "several words, shaped once";
    for start in 0..text.len() {
        for end in [start + 1, text.len()] {
            let mut run = run(text, 14.0, 2.0);
            run.source = Some(TextSourceSlice {
                bytes: start..end,
                clip_start: Some(start as f32 * 0.5),
                clip_end: None,
            });
            let drawn: Vec<GlyphInk> = rasterize_run_cached(&provider, &run)
                .iter()
                .map(GlyphInk::from)
                .collect();
            assert_eq!(measure_run_ink(&provider, &run), drawn, "{start}..{end}");
        }
    }
}

#[test]
fn a_ligature_is_clipped_to_the_same_columns_measured_or_drawn() {
    let glyph = RasterizedGlyph {
        source: Some(0..3),
        offset: [0.25, -4.0],
        mask: GlyphMask::Color(ColorMask {
            width: 10,
            height: 2,
            data: vec![255; 80],
        }),
    };
    let ink = [GlyphInk::from(&glyph)];
    for index in 0..3 {
        let slice = TextSourceSlice {
            bytes: index..index + 1,
            clip_start: (index > 0).then_some(index as f32 / 3.0),
            clip_end: (index < 2).then_some((index + 1) as f32 / 3.0),
        };
        let drawn = slice_glyphs(std::slice::from_ref(&glyph), &slice, 10.0);
        let drawn: Vec<_> = drawn.iter().map(GlyphInk::from).collect();
        assert_eq!(slice_ink(&ink, &slice, 10.0), drawn);
        assert!(drawn[0].width < 10);
    }
}

#[test]
fn glyph_boxes_stay_bounded_across_many_font_sizes() {
    let provider = JagTextProvider::from_bytes(GEIST, SubpixelOrientation::RGB).unwrap();
    for step in 0..GLYPH_BOX_FONTS + 10 {
        provider.run_ink(&run("a", 10.0 + step as f32 * 0.1, 1.0));
    }
    assert!(provider.glyph_boxes.lock().unwrap().len() <= GLYPH_BOX_FONTS);
}
