use super::*;
use crate::scene::{Rect, RoundedRadii};

const AA: f32 = 0.5;
const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

fn pill() -> RoundedRect {
    RoundedRect {
        rect: Rect {
            x: 10.0,
            y: 20.0,
            w: 100.0,
            h: 40.0,
        },
        radii: RoundedRadii {
            tl: 20.0,
            tr: 20.0,
            br: 20.0,
            bl: 20.0,
        },
    }
}

fn draw(gradient: RoundedRectGradient, edge_aa: f32) -> Vec<Vertex> {
    let (mut vertices, mut indices) = (Vec::new(), Vec::new());
    push_rounded_rect_gradient_aa(
        &mut vertices,
        &mut indices,
        pill(),
        gradient,
        &[(0.0, RED), (1.0, BLUE)],
        1.0,
        Transform2D::identity(),
        edge_aa,
    );
    assert_eq!(indices.len() % 3, 0);
    assert!(indices.iter().all(|i| (*i as usize) < vertices.len()));
    vertices
}

fn horizontal() -> RoundedRectGradient {
    RoundedRectGradient::Linear {
        start: [10.0, 40.0],
        end: [110.0, 40.0],
    }
}

/// How far `p` lies outside the pill's boundary (negative inside).
fn outside(p: [f32; 2]) -> f32 {
    let r = 20.0;
    let cx = p[0].clamp(30.0, 90.0);
    let (dx, dy) = (p[0] - cx, p[1] - 40.0);
    (dx * dx + dy * dy).sqrt() - r
}

#[test]
fn linear_gradient_fringe_straddles_the_boundary() {
    let vertices = draw(horizontal(), AA);
    let (clear, solid): (Vec<&Vertex>, Vec<&Vertex>) =
        vertices.iter().partition(|v| v.color[3] == 0.0);
    assert!(!clear.is_empty(), "no transparent fringe");
    for v in &clear {
        assert!(
            (outside(v.pos) - AA).abs() < 0.05,
            "fringe edge at {:?}",
            v.pos
        );
    }
    for v in &solid {
        assert!(
            outside(v.pos) <= -AA + 0.05,
            "opaque vertex outside the inset at {:?}",
            v.pos
        );
    }
}

#[test]
fn fringe_takes_the_gradient_color_where_it_meets_the_fill() {
    let vertices = draw(horizontal(), AA);
    let inner_ring: Vec<_> = vertices
        .iter()
        .filter(|v| v.color[3] > 0.0 && (outside(v.pos) + AA).abs() < 0.05)
        .collect();
    let leftmost = inner_ring
        .iter()
        .min_by(|a, b| a.pos[0].total_cmp(&b.pos[0]))
        .unwrap();
    let rightmost = inner_ring
        .iter()
        .max_by(|a, b| a.pos[0].total_cmp(&b.pos[0]))
        .unwrap();
    assert!(
        leftmost.color[0] > 0.95 && leftmost.color[2] < 0.05,
        "{:?}",
        leftmost.color
    );
    assert!(
        rightmost.color[2] > 0.95 && rightmost.color[0] < 0.05,
        "{:?}",
        rightmost.color
    );
}

#[test]
fn radial_and_conic_gradients_get_a_fringe_too() {
    for gradient in [
        RoundedRectGradient::Radial {
            center: [60.0, 40.0],
            radius: [50.0, 20.0],
        },
        RoundedRectGradient::Conic {
            center: [60.0, 40.0],
            start_angle: 0.0,
        },
    ] {
        let vertices = draw(gradient, AA);
        assert!(
            vertices.iter().any(|v| v.color[3] == 0.0),
            "{gradient:?}: no fringe"
        );
        assert!(
            vertices
                .iter()
                .all(|v| v.color[3] == 0.0 || outside(v.pos) <= -AA + 0.05),
            "{gradient:?}: opaque geometry reaches past the inset"
        );
    }
}

#[test]
fn zero_edge_aa_fills_the_exact_shape_without_a_fringe() {
    let vertices = draw(horizontal(), 0.0);
    assert!(!vertices.is_empty());
    assert!(vertices.iter().all(|v| v.color[3] > 0.0));
    assert!(vertices.iter().all(|v| outside(v.pos) <= 0.05));
}

#[test]
fn a_gradient_with_no_direction_draws_nothing() {
    let gradient = RoundedRectGradient::Linear {
        start: [40.0, 40.0],
        end: [40.0, 40.0],
    };
    assert!(draw(gradient, AA).is_empty());
}

#[test]
fn sharp_corners_still_fill_a_radial_gradient() {
    let mut rrect = pill();
    rrect.radii = RoundedRadii::default();
    let (mut vertices, mut indices) = (Vec::new(), Vec::new());
    push_rounded_rect_gradient_aa(
        &mut vertices,
        &mut indices,
        rrect,
        RoundedRectGradient::Radial {
            center: [60.0, 40.0],
            radius: [50.0, 20.0],
        },
        &[(0.0, RED), (1.0, BLUE)],
        1.0,
        Transform2D::identity(),
        AA,
    );
    let opaque = vertices.iter().filter(|v| v.color[3] > 0.0).count();
    assert!(opaque > 4, "interior missing: {opaque} opaque vertices");
    assert!(vertices.iter().any(|v| v.color[3] == 0.0));
}
