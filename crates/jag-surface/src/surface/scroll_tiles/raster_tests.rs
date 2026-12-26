use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Counts rasterized runs. The tag is unique per test because jag-draw's text
/// caches are shared by the whole process.
struct Provider {
    tag: u64,
    rasterized: AtomicUsize,
}
impl TextProvider for Provider {
    fn rasterize_run(&self, run: &jag_draw::TextRun) -> Vec<jag_draw::RasterizedGlyph> {
        self.rasterized.fetch_add(1, Ordering::Relaxed);
        let width = run.text.bytes().map(|b| 3 + u32::from(b % 7)).sum();
        vec![jag_draw::RasterizedGlyph {
            source: None,
            offset: [0., 0.],
            mask: jag_draw::GlyphMask::Color(jag_draw::ColorMask {
                width,
                height: 10,
                data: vec![255; width as usize * 40],
            }),
        }]
    }
    fn cache_tag(&self) -> u64 {
        self.tag
    }
}

fn text(label: &str, y: f32) -> Command {
    Command::DrawText {
        run: jag_draw::TextRun {
            features: Vec::new(),
            spacing: None,
            rtl: None,
            source: None,
            text: label.into(),
            pos: [0., y],
            size: 16.,
            logical_size: 16.,
            color: jag_draw::ColorLinPremul::from_srgba_u8([0, 0, 0, 255]),
            weight: 400.,
            style: jag_draw::FontStyle::Normal,
            family: None,
        },
        z: 0,
        transform: Transform2D::identity(),
        id: 0,
        dynamic: false,
        fill: None,
    }
}
fn rect(w: f32) -> Command {
    Command::DrawRect {
        rect: Rect {
            x: 0.,
            y: 0.,
            w,
            h: 20.,
        },
        brush: jag_draw::Brush::Solid(jag_draw::ColorLinPremul::from_srgba_u8([255, 0, 0, 255])),
        z: 0,
        transform: Transform2D::identity(),
    }
}

/// One more text than jag-draw's process-wide ink cache keeps.
const TEXTS: usize = 8193;

fn page(before: Vec<Command>, after: Vec<Command>) -> Vec<Command> {
    let mut commands = before;
    commands.extend((0..TEXTS).map(|i| text(&format!("row {i}"), i as f32 * 20.)));
    commands.extend(after);
    commands
}

fn provider(tag: u64) -> (Arc<Provider>, Arc<dyn TextProvider + Send + Sync>) {
    let provider = Arc::new(Provider {
        tag,
        rasterized: AtomicUsize::new(0),
    });
    (provider.clone(), provider)
}

#[test]
fn a_changed_command_does_not_remeasure_the_text_around_it() {
    let (counter, provider) = provider(0x7261_7374_0001);
    let first = RasterRun::new(
        page(vec![rect(10.)], vec![rect(10.)]),
        1.,
        1.,
        Some(&provider),
        None,
    );
    let kept = || vec![rect(10.)];
    for (what, before, after) in [
        ("changed before", vec![rect(30.)], kept()),
        ("inserted before", vec![rect(10.), rect(20.)], kept()),
        ("removed before", vec![], kept()),
        ("changed after", kept(), vec![rect(30.)]),
        ("inserted after", kept(), vec![rect(10.), rect(20.)]),
        ("removed after", kept(), vec![]),
    ] {
        let commands = page(before, after);
        counter.rasterized.store(0, Ordering::Relaxed);
        let reused = RasterRun::new(commands.clone(), 1., 1., Some(&provider), Some(&first));
        assert_eq!(counter.rasterized.load(Ordering::Relaxed), 0, "{what}");
        let fresh = RasterRun::new(commands, 1., 1., Some(&provider), None);
        assert_eq!(reused.bounds, fresh.bounds, "{what}");
        assert_eq!(reused.tight, fresh.tight, "{what}");
        assert_eq!(reused.bins, fresh.bins, "{what}");
        assert_eq!(reused.large, fresh.large, "{what}");
    }
}

#[test]
fn changed_text_is_measured_again() {
    let (_, provider) = provider(0x7261_7374_0002);
    let run = |commands, previous| RasterRun::new(commands, 1., 1., Some(&provider), previous);
    let first = run(vec![text("a", 0.), text("b", 20.), text("c", 40.)], None);
    for commands in [
        vec![text("a", 0.), text("longer", 20.), text("c", 40.)],
        vec![text("a", 0.), text("b", 25.), text("c", 40.)],
        vec![text("c", 40.), text("b", 20.), text("a", 0.)],
        vec![],
    ] {
        let reused = run(commands.clone(), Some(&first));
        assert_eq!(reused.bounds, run(commands, None).bounds);
    }
}
