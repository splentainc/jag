use super::*;
use crate::scene::Rect;

const AA: f32 = 0.5;
const COLOR: [f32; 4] = [0.2, 0.4, 0.6, 1.0];

fn square(cmds: &mut Vec<PathCmd>, x0: f32, y0: f32, size: f32, clockwise: bool) {
    let mut corners = vec![
        [x0, y0],
        [x0 + size, y0],
        [x0 + size, y0 + size],
        [x0, y0 + size],
    ];
    if !clockwise {
        corners.reverse();
    }
    for (i, p) in corners.into_iter().enumerate() {
        cmds.push(if i == 0 {
            PathCmd::MoveTo(p)
        } else {
            PathCmd::LineTo(p)
        });
    }
    cmds.push(PathCmd::Close);
}

fn fill(path: &Path, clip: Option<PathClip>, edge_aa: f32) -> Vec<Vertex> {
    let (mut vertices, mut indices) = (Vec::new(), Vec::new());
    tessellate_path_fill_aa(
        &mut vertices,
        &mut indices,
        path,
        COLOR,
        1.0,
        Transform2D::identity(),
        clip,
        edge_aa,
    );
    assert_eq!(indices.len() % 3, 0);
    assert!(indices.iter().all(|i| (*i as usize) < vertices.len()));
    vertices
}

/// Distance outside the axis-aligned square `[lo, hi]²` (negative inside).
fn outside_square(p: [f32; 2], lo: f32, hi: f32) -> f32 {
    let dx = (lo - p[0]).max(p[0] - hi);
    let dy = (lo - p[1]).max(p[1] - hi);
    dx.max(dy)
}

#[test]
fn a_square_in_either_winding_fades_across_its_edge() {
    for clockwise in [true, false] {
        let mut cmds = Vec::new();
        square(&mut cmds, 10.0, 10.0, 20.0, clockwise);
        let path = Path {
            cmds,
            fill_rule: FillRule::NonZero,
        };
        let vertices = fill(&path, None, AA);
        assert!(
            vertices.iter().any(|v| v.color[3] == 0.0),
            "no fringe (cw={clockwise})"
        );
        for v in &vertices {
            let d = outside_square(v.pos, 10.0, 30.0);
            if v.color[3] == 0.0 {
                assert!(
                    (d - AA).abs() < 1e-3,
                    "fringe at {:?} (cw={clockwise})",
                    v.pos
                );
            } else {
                assert!(
                    (d + AA).abs() < 1e-3,
                    "fill at {:?} (cw={clockwise})",
                    v.pos
                );
            }
        }
    }
}

#[test]
fn a_ring_fades_into_its_hole_under_both_fill_rules() {
    // Outer 0..40, hole 10..30: the hole wound opposite (nonzero) or the same
    // way (even-odd). Either way the hole's fringe must reach into the hole.
    for (rule, hole_clockwise) in [(FillRule::NonZero, false), (FillRule::EvenOdd, true)] {
        let mut cmds = Vec::new();
        square(&mut cmds, 0.0, 0.0, 40.0, true);
        square(&mut cmds, 10.0, 10.0, 20.0, hole_clockwise);
        let path = Path {
            cmds,
            fill_rule: rule,
        };
        let vertices = fill(&path, None, AA);
        let hole_fringe = vertices
            .iter()
            .filter(|v| v.color[3] == 0.0 && outside_square(v.pos, 10.0, 30.0) < 0.0)
            .count();
        let hole_fill = vertices
            .iter()
            .filter(|v| v.color[3] > 0.0 && outside_square(v.pos, 10.0, 30.0) < 0.0)
            .count();
        assert!(hole_fringe >= 4, "{rule:?}: hole has no fringe");
        assert_eq!(hole_fill, 0, "{rule:?}: fill spills into the hole");
    }
}

#[test]
fn curves_are_flattened_and_smoothed() {
    let path = Path {
        cmds: vec![
            PathCmd::MoveTo([0.0, 10.0]),
            PathCmd::QuadTo([0.0, 0.0], [10.0, 0.0]),
            PathCmd::LineTo([20.0, 0.0]),
            PathCmd::LineTo([20.0, 20.0]),
            PathCmd::LineTo([0.0, 20.0]),
            PathCmd::Close,
        ],
        fill_rule: FillRule::NonZero,
    };
    let clear = fill(&path, None, AA)
        .iter()
        .filter(|v| v.color[3] == 0.0)
        .count();
    assert!(
        clear > 6,
        "the curved corner got only {clear} fringe points"
    );
}

#[test]
fn a_clip_cuts_the_fringe_too() {
    let mut cmds = Vec::new();
    square(&mut cmds, 10.0, 10.0, 20.0, true);
    let path = Path {
        cmds,
        fill_rule: FillRule::NonZero,
    };
    let clip = PathClip::rect(Rect {
        x: 0.0,
        y: 0.0,
        w: 20.0,
        h: 40.0,
    });
    let vertices = fill(&path, Some(clip), AA);
    assert!(vertices.iter().any(|v| v.color[3] == 0.0));
    assert!(
        vertices.iter().all(|v| v.pos[0] <= 20.0 + 1e-4),
        "geometry past the clip"
    );
}

#[test]
fn zero_edge_aa_is_the_plain_fill() {
    let mut cmds = Vec::new();
    square(&mut cmds, 10.0, 10.0, 20.0, true);
    let path = Path {
        cmds,
        fill_rule: FillRule::NonZero,
    };
    let vertices = fill(&path, None, 0.0);
    assert!(!vertices.is_empty());
    assert!(vertices.iter().all(|v| v.color == COLOR));
}

#[test]
fn a_shape_far_down_a_long_page_still_finds_its_filled_side() {
    let mut cmds = Vec::new();
    square(&mut cmds, 10.0, 60_000.0, 20.0, true);
    let path = Path {
        cmds,
        fill_rule: FillRule::NonZero,
    };
    let vertices = fill(&path, None, AA);
    let clear: Vec<_> = vertices.iter().filter(|v| v.color[3] == 0.0).collect();
    assert!(!clear.is_empty(), "no fringe at y = 60000");
    assert!(
        clear.iter().all(|v| v.pos[0] < 10.0
            || v.pos[0] > 30.0
            || v.pos[1] < 60_000.0
            || v.pos[1] > 60_020.0)
    );
}

/// Detir's rounded border area: `rounded_outline` per corner `(rx, ry)`,
/// clockwise from the top-right corner, 12 segments per arc.
fn rounded_outline(x0: f32, y0: f32, x1: f32, y1: f32, corners: [(f32, f32); 4]) -> Vec<[f32; 2]> {
    use std::f32::consts::{FRAC_PI_2, PI};
    let [(tl_x, tl_y), (tr_x, tr_y), (br_x, br_y), (bl_x, bl_y)] = corners;
    let mut points = Vec::new();
    for (c, rx, ry, start) in [
        ([x1 - tr_x, y0 + tr_y], tr_x, tr_y, -FRAC_PI_2),
        ([x1 - br_x, y1 - br_y], br_x, br_y, 0.0),
        ([x0 + bl_x, y1 - bl_y], bl_x, bl_y, FRAC_PI_2),
        ([x0 + tl_x, y0 + tl_y], tl_x, tl_y, PI),
    ] {
        for k in 0..=12 {
            let a = start + FRAC_PI_2 * k as f32 / 12.0;
            points.push([c[0] + rx * a.cos(), c[1] + ry * a.sin()]);
        }
    }
    points
}

#[test]
fn a_border_on_one_side_of_a_rounded_box_is_smoothed_and_nothing_else_is_drawn() {
    // 96 x 96 box, radius 20, only a 4px bottom border: the inner outline
    // shares the top, left and right of the outer one.
    let outer = rounded_outline(0.0, 0.0, 96.0, 96.0, [(20.0, 20.0); 4]);
    let mut inner = rounded_outline(
        0.0,
        0.0,
        96.0,
        92.0,
        [(20.0, 20.0), (20.0, 20.0), (20.0, 16.0), (20.0, 16.0)],
    );
    inner.reverse();
    let mut cmds = Vec::new();
    for ring in [outer, inner] {
        for (i, p) in ring.into_iter().enumerate() {
            cmds.push(if i == 0 {
                PathCmd::MoveTo(p)
            } else {
                PathCmd::LineTo(p)
            });
        }
        cmds.push(PathCmd::Close);
    }
    let path = Path {
        cmds,
        fill_rule: FillRule::NonZero,
    };
    let (mut vertices, mut indices) = (Vec::new(), Vec::new());
    tessellate_path_fill_aa(
        &mut vertices,
        &mut indices,
        &path,
        COLOR,
        1.0,
        Transform2D::identity(),
        None,
        AA,
    );
    let mut fringe_below = 0;
    let mut area_above = 0.0;
    for tri in indices.chunks_exact(3) {
        let [a, b, c] = [tri[0], tri[1], tri[2]].map(|i| vertices[i as usize]);
        let area = 0.5
            * ((b.pos[0] - a.pos[0]) * (c.pos[1] - a.pos[1])
                - (c.pos[0] - a.pos[0]) * (b.pos[1] - a.pos[1]))
                .abs();
        let centroid_y = (a.pos[1] + b.pos[1] + c.pos[1]) / 3.0;
        if centroid_y < 60.0 {
            area_above += area;
        } else if area > 0.0 && [a, b, c].iter().any(|v| v.color[3] == 0.0) {
            fringe_below += 1;
        }
    }
    assert!(
        area_above < 0.01,
        "paint above the border: {area_above} px²"
    );
    assert!(
        fringe_below > 20,
        "bottom border has only {fringe_below} fringe triangles"
    );
}
