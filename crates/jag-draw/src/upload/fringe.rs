//! Coverage fringe for single-sampled fills.
//!
//! jag draws triangles without multisampling, so a fill's edge is smooth only
//! when its geometry carries a fringe: the fill stops `edge_aa` inside the
//! boundary and a band fades from the fill color there to transparent
//! `edge_aa` outside it, centering a one-pixel coverage ramp on the boundary.

use crate::scene::{PathClip, Transform2D};

use super::path_clip::{clip_triangle_to_rect, clip_triangle_to_rounded};
use super::types::Vertex;
use super::verts::apply_transform;

const TRANSPARENT: [f32; 4] = [0.0; 4];

/// Append the band between the closed loops `inner` (painted `inner_colors`,
/// premultiplied) and `outer` (transparent). The loops correspond point for
/// point. With `clip`, each band triangle is clipped and its colors are
/// interpolated at the new corners.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_fringe_band(
    vertices: &mut Vec<Vertex>,
    indices: &mut Vec<u16>,
    inner: &[[f32; 2]],
    inner_colors: &[[f32; 4]],
    outer: &[[f32; 2]],
    z: f32,
    t: Transform2D,
    clip: Option<PathClip>,
) {
    let all = vec![true; inner.len()];
    push_fringe_edges(
        vertices,
        indices,
        inner,
        inner_colors,
        outer,
        &all,
        z,
        t,
        clip,
    );
}

/// [`push_fringe_band`] for the edges `i -> i + 1` where `edges[i]` is set.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_fringe_edges(
    vertices: &mut Vec<Vertex>,
    indices: &mut Vec<u16>,
    inner: &[[f32; 2]],
    inner_colors: &[[f32; 4]],
    outer: &[[f32; 2]],
    edges: &[bool],
    z: f32,
    t: Transform2D,
    clip: Option<PathClip>,
) {
    let n = inner.len();
    if n < 3 || outer.len() != n || inner_colors.len() != n || edges.len() != n {
        return;
    }
    let Some(clip) = clip else {
        if vertices.len() + 2 * n > u16::MAX as usize {
            return;
        }
        let base = vertices.len() as u16;
        for (p, c) in inner.iter().zip(inner_colors) {
            push_vertex(vertices, *p, *c, z, t);
        }
        for p in outer {
            push_vertex(vertices, *p, TRANSPARENT, z, t);
        }
        let n16 = n as u16;
        for i in (0..n16).filter(|i| edges[*i as usize]) {
            let j = (i + 1) % n16;
            let (a0, a1, b0, b1) = (base + i, base + j, base + n16 + i, base + n16 + j);
            indices.extend_from_slice(&[a0, a1, b1, a0, b1, b0]);
        }
        return;
    };
    for i in (0..n).filter(|i| edges[*i]) {
        let j = (i + 1) % n;
        let a0 = (inner[i], inner_colors[i]);
        let a1 = (inner[j], inner_colors[j]);
        let b0 = (outer[i], TRANSPARENT);
        let b1 = (outer[j], TRANSPARENT);
        push_clipped_triangle(vertices, indices, [a0, a1, b1], clip, z, t);
        push_clipped_triangle(vertices, indices, [a0, b1, b0], clip, z, t);
    }
}

fn push_clipped_triangle(
    vertices: &mut Vec<Vertex>,
    indices: &mut Vec<u16>,
    tri: [([f32; 2], [f32; 4]); 3],
    clip: PathClip,
    z: f32,
    t: Transform2D,
) {
    let points = [tri[0].0, tri[1].0, tri[2].0];
    let poly = if clip.is_rounded() {
        clip_triangle_to_rounded(points, clip.rect, clip.radii)
    } else {
        clip_triangle_to_rect(points, clip.rect)
    };
    if poly.len() < 3 || vertices.len() + poly.len() > u16::MAX as usize {
        return;
    }
    let base = vertices.len() as u16;
    for p in &poly {
        push_vertex(vertices, *p, interpolate(&tri, *p), z, t);
    }
    for k in 1..poly.len() as u16 - 1 {
        indices.extend_from_slice(&[base, base + k, base + k + 1]);
    }
}

/// The color at `p` blended barycentrically from the triangle's corners, as
/// the rasterizer would blend it.
fn interpolate(tri: &[([f32; 2], [f32; 4]); 3], p: [f32; 2]) -> [f32; 4] {
    let ([a, b, c], [ca, cb, cc]) = (
        [tri[0].0, tri[1].0, tri[2].0],
        [tri[0].1, tri[1].1, tri[2].1],
    );
    let det = (b[1] - c[1]) * (a[0] - c[0]) + (c[0] - b[0]) * (a[1] - c[1]);
    if det.abs() <= f32::EPSILON {
        return ca;
    }
    let wa = ((b[1] - c[1]) * (p[0] - c[0]) + (c[0] - b[0]) * (p[1] - c[1])) / det;
    let wb = ((c[1] - a[1]) * (p[0] - c[0]) + (a[0] - c[0]) * (p[1] - c[1])) / det;
    let wc = 1.0 - wa - wb;
    std::array::from_fn(|k| ca[k] * wa + cb[k] * wb + cc[k] * wc)
}

fn push_vertex(vertices: &mut Vec<Vertex>, p: [f32; 2], color: [f32; 4], z: f32, t: Transform2D) {
    vertices.push(Vertex {
        pos: apply_transform(p, t),
        color,
        z_index: z,
    });
}
