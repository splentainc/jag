use super::{Rect, RoundedRadii, RoundedRect, test_canvas};

#[test]
fn svg_and_raw_images_capture_rounded_clip() {
    let mut canvas = test_canvas();
    canvas.push_clip_rounded_rect(RoundedRect {
        rect: Rect {
            x: 8.0,
            y: 12.0,
            w: 40.0,
            h: 40.0,
        },
        radii: RoundedRadii {
            tl: 20.0,
            tr: 20.0,
            br: 20.0,
            bl: 20.0,
        },
    });

    canvas.draw_svg("avatar.svg", [8.0, 12.0], [40.0, 40.0], 7);

    let rounded_clip = canvas.svg_draws[0]
        .8
        .expect("SVG draw should carry the active rounded clip");
    assert_eq!(rounded_clip.rect.x, 8.0);
    assert_eq!(rounded_clip.rect.y, 12.0);
    assert_eq!(rounded_clip.rect.w, 40.0);
    assert_eq!(rounded_clip.rect.h, 40.0);
    assert_eq!(rounded_clip.radii, [20.0, 20.0, 20.0, 20.0]);

    canvas.push_clip_rect(rounded_clip.rect);
    let origin = [8., 12.];
    let size = [40., 40.];
    canvas.draw_raw_image(vec![0; 4], 1, 1, origin, size, 7);
    canvas.draw_raw_image_with_dirty_rects(vec![0; 4], 1, 1, origin, size, 7, vec![(0, 0, 1, 1)]);
    canvas.pop_clip();
    canvas.pop_clip();
    canvas.draw_raw_image(Vec::new(), 1, 1, origin, size, 7);
    assert_eq!(
        canvas.raw_image_draws[0].1.unwrap().radii,
        rounded_clip.radii
    );
    assert_eq!(
        canvas.raw_image_draws[1].1.unwrap().radii,
        rounded_clip.radii
    );
    assert!(canvas.raw_image_draws[2].1.is_none());
}
