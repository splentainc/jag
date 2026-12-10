//! Gradient-filled rounded rects with an anti-aliased edge.
//!
//! The gradient fills the rect inset by `edge_aa`, and a fringe sampled from
//! the same gradient fades to transparent `edge_aa` outside the boundary (see
//! `fringe`), the coverage ramp solid rounded rects get from
//! `push_rounded_rect_aa`. Without it a gradient button or avatar has
//! stair-stepped corners.

use crate::scene::{FillRule, Path, PathCmd, RoundedRect, Transform2D};

use super::fringe::push_fringe_band;
use super::gradients::{
    conic_gradient_t, normalize_gradient_stops, radial_gradient_t, sample_gradient_stops,
};
use super::rect_gradient::push_convex_linear_gradient;
use super::shapes::{expand_rrect, inset_rrect, normalize_rrect, rounded_rect_loop};
use super::tessellate::tessellate_path_fill_subdivided_with_color_fn;
use super::types::Vertex;

/// Longest triangle edge for radial and conic fills, whose colors are sampled
/// per vertex (as the unsmoothed fills do).
const MAX_SAMPLED_EDGE: f32 = 6.0;

/// The gradient geometry of a rounded-rect fill, in the rect's local space.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RoundedRectGradient {
    /// From `start` to `end`.
    Linear { start: [f32; 2], end: [f32; 2] },
    /// Ellipse radii `[rx, ry]` around `center`.
    Radial { center: [f32; 2], radius: [f32; 2] },
    /// `start_angle` in radians, 0 = north, clockwise (CSS).
    Conic { center: [f32; 2], start_angle: f32 },
}

impl RoundedRectGradient {
    /// Position along the gradient at `p`, before stops are applied.
    fn t_at(self, p: [f32; 2]) -> f32 {
        match self {
            Self::Linear { start, end } => {
                let axis = [end[0] - start[0], end[1] - start[1]];
                let len_sq = axis[0] * axis[0] + axis[1] * axis[1];
                ((p[0] - start[0]) * axis[0] + (p[1] - start[1]) * axis[1]) / len_sq
            }
            Self::Radial { center, radius } => radial_gradient_t(center, radius, p),
            Self::Conic {
                center,
                start_angle,
            } => conic_gradient_t(center, start_angle, p),
        }
    }

    fn is_degenerate(self) -> bool {
        match self {
            Self::Linear { start, end } => {
                let axis = [end[0] - start[0], end[1] - start[1]];
                axis[0] * axis[0] + axis[1] * axis[1] <= f32::EPSILON
            }
            Self::Radial { .. } | Self::Conic { .. } => false,
        }
    }
}

/// Fill `rrect` with `gradient` over premultiplied `stops`, with a coverage
/// fringe of `edge_aa` each side of the boundary. Needs a blended pass: the
/// fringe is translucent even when every stop is opaque.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_rounded_rect_gradient_aa(
    vertices: &mut Vec<Vertex>,
    indices: &mut Vec<u16>,
    rrect: RoundedRect,
    gradient: RoundedRectGradient,
    stops: &[(f32, [f32; 4])],
    z: f32,
    t: Transform2D,
    edge_aa: f32,
) {
    let stops = normalize_gradient_stops(stops);
    let rrect = normalize_rrect(rrect);
    if stops.len() < 2 || gradient.is_degenerate() || rrect.rect.w <= 0.0 || rrect.rect.h <= 0.0 {
        return;
    }
    let edge_aa = edge_aa.max(0.0);
    let color_at = |p: [f32; 2]| sample_gradient_stops(&stops, gradient.t_at(p));

    let inner = rounded_rect_loop(inset_rrect(rrect, edge_aa));
    match gradient {
        RoundedRectGradient::Linear { start, end } => {
            push_convex_linear_gradient(vertices, indices, &inner, start, end, &stops, t, z);
        }
        RoundedRectGradient::Radial { .. } | RoundedRectGradient::Conic { .. } => {
            tessellate_path_fill_subdivided_with_color_fn(
                vertices,
                indices,
                &polygon_path(&inner),
                z,
                t,
                MAX_SAMPLED_EDGE,
                color_at,
            );
        }
    }
    if edge_aa <= 0.0 {
        return;
    }
    let outer = rounded_rect_loop(expand_rrect(rrect, edge_aa));
    let colors: Vec<[f32; 4]> = inner.iter().map(|p| color_at(*p)).collect();
    push_fringe_band(vertices, indices, &inner, &colors, &outer, z, t, None);
}

/// `points` as a closed path. A corner with no radius repeats its point in
/// the loop; the repeats are dropped.
fn polygon_path(points: &[[f32; 2]]) -> Path {
    let mut cmds = Vec::with_capacity(points.len() + 1);
    let mut last: Option<[f32; 2]> = None;
    for p in points {
        if last == Some(*p) {
            continue;
        }
        cmds.push(if last.is_none() {
            PathCmd::MoveTo(*p)
        } else {
            PathCmd::LineTo(*p)
        });
        last = Some(*p);
    }
    cmds.push(PathCmd::Close);
    Path {
        cmds,
        fill_rule: FillRule::NonZero,
    }
}

#[cfg(test)]
#[path = "gradient_aa_tests.rs"]
mod tests;
