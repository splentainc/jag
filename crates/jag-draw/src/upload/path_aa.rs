//! Path fills with an anti-aliased edge.
//!
//! Each boundary edge of the flattened path is offset `edge_aa` toward the
//! filled side for the solid interior and `edge_aa` away from it for a fringe
//! that fades to transparent (see `fringe`). Rounded borders whose sides
//! differ in width or color are painted as paths, so without this their
//! curves are stair-stepped while uniform borders are smooth.
//!
//! Such a border is the outer outline minus the inner one, and on a
//! zero-width side the two lie on top of each other. Those edges have no fill
//! on either side, so they get no fringe and their ends stay put: moving them
//! would part the two outlines and leave a sliver of fill between them.

use lyon_path::PathEvent;
use lyon_path::iterator::PathIterator;

use crate::scene::{FillRule, Path, PathClip, PathCmd, Transform2D};

use super::fringe::push_fringe_edges;
use super::lyon_bridge::{fill_tolerance, to_lyon_path};
use super::tessellate::tessellate_path_fill;
use super::types::Vertex;

/// Longest a corner's offset may grow (in multiples of `edge_aa`) before it
/// is clamped, so a very sharp corner does not throw a long spike.
const MITER_LIMIT: f32 = 4.0;
/// Points closer than this (local pixels) are merged when flattening.
const MERGE_DISTANCE: f32 = 1e-4;
/// Paths with more flattened points than this keep the plain fill: finding
/// each outline's filled side costs a winding test against the others.
const MAX_SMOOTHED_POINTS: usize = 8192;
/// Overlapping outlines with up to this many points in all are classified
/// edge by edge (each edge costs a winding test); above it, by one edge each.
const MAX_PER_EDGE_POINTS: usize = 1024;

/// Fill `path` with premultiplied `color` and a coverage fringe of `edge_aa`
/// each side of its outline. Needs a blended pass: the fringe is translucent.
#[allow(clippy::too_many_arguments)]
pub(crate) fn tessellate_path_fill_aa(
    vertices: &mut Vec<Vertex>,
    indices: &mut Vec<u16>,
    path: &Path,
    color: [f32; 4],
    z: f32,
    t: Transform2D,
    clip: Option<PathClip>,
    edge_aa: f32,
) {
    let contours = flatten_contours(path);
    let points: usize = contours.iter().map(Vec::len).sum();
    if edge_aa <= 0.0 || contours.is_empty() || points > MAX_SMOOTHED_POINTS {
        tessellate_path_fill(vertices, indices, path, color, z, t, clip);
        return;
    }
    let outlines: Vec<Outline> = contours.iter().map(|c| Outline::new(c)).collect();
    let per_edge = points <= MAX_PER_EDGE_POINTS;
    let mut interior = Path {
        cmds: Vec::new(),
        fill_rule: path.fill_rule,
    };
    let mut bands = Vec::new();
    for (i, contour) in contours.iter().enumerate() {
        let sides = edge_sides(i, &outlines, path.fill_rule, per_edge);
        if sides.iter().all(Option::is_none) {
            // Fill on both sides or neither everywhere (an outline inside
            // another shape): no visible boundary to smooth.
            push_polygon(&mut interior, contour);
            continue;
        }
        let (inner, outer) = offset_contour(contour, &sides, edge_aa);
        push_polygon(&mut interior, &inner);
        let edges: Vec<bool> = sides.iter().map(Option::is_some).collect();
        bands.push((inner, outer, edges));
    }
    tessellate_path_fill(vertices, indices, &interior, color, z, t, clip);
    for (inner, outer, edges) in bands {
        let colors = vec![color; inner.len()];
        push_fringe_edges(
            vertices, indices, &inner, &colors, &outer, &edges, z, t, clip,
        );
    }
}

/// The closed outlines of `path`, curves flattened with the fill tolerance.
/// Open sub-paths are closed, as filling closes them.
fn flatten_contours(path: &Path) -> Vec<Vec<[f32; 2]>> {
    let mut contours = Vec::new();
    let mut current: Vec<[f32; 2]> = Vec::new();
    for event in to_lyon_path(path).iter().flattened(fill_tolerance()) {
        match event {
            PathEvent::Begin { at } => current = vec![[at.x, at.y]],
            PathEvent::Line { to, .. } => current.push([to.x, to.y]),
            PathEvent::End { .. } => finish_contour(&mut contours, std::mem::take(&mut current)),
            PathEvent::Quadratic { .. } | PathEvent::Cubic { .. } => {}
        }
    }
    contours
}

fn finish_contour(contours: &mut Vec<Vec<[f32; 2]>>, mut points: Vec<[f32; 2]>) {
    points.dedup_by(|a, b| distance_sq(*a, *b) <= MERGE_DISTANCE * MERGE_DISTANCE);
    while points.len() > 1
        && distance_sq(points[0], points[points.len() - 1]) <= MERGE_DISTANCE * MERGE_DISTANCE
    {
        points.pop();
    }
    if points.len() >= 3 && signed_area(&points).abs() > f32::EPSILON {
        contours.push(points);
    }
}

/// A closed outline with its bounds, so winding tests skip outlines that
/// cannot cross the test ray.
struct Outline<'a> {
    points: &'a [[f32; 2]],
    min: [f32; 2],
    max: [f32; 2],
}

impl<'a> Outline<'a> {
    fn new(points: &'a [[f32; 2]]) -> Self {
        let mut min = [f32::INFINITY; 2];
        let mut max = [f32::NEG_INFINITY; 2];
        for p in points {
            min = [min[0].min(p[0]), min[1].min(p[1])];
            max = [max[0].max(p[0]), max[1].max(p[1])];
        }
        Self { points, min, max }
    }

    fn overlaps(&self, other: &Outline) -> bool {
        self.min[0] <= other.max[0]
            && other.min[0] <= self.max[0]
            && self.min[1] <= other.max[1]
            && other.min[1] <= self.max[1]
    }
}

/// For each edge `i -> i + 1` of outline `index`, which side of its travel
/// direction is filled: `Some(1.0)` for the left normal `[-dy, dx]`,
/// `Some(-1.0)` for the right, `None` when both or neither are. An outline
/// that overlaps no other has one answer for every edge, so a single probe of
/// its longest edge decides; overlapping ones are probed edge by edge when
/// `per_edge` allows.
fn edge_sides(index: usize, all: &[Outline], rule: FillRule, per_edge: bool) -> Vec<Option<f32>> {
    let me = &all[index];
    let points = me.points;
    let n = points.len();
    let edge = |i: usize| (points[i], points[(i + 1) % n]);
    let overlapped = all
        .iter()
        .enumerate()
        .any(|(j, other)| j != index && other.overlaps(me));
    if overlapped && per_edge {
        return (0..n)
            .map(|i| {
                let (a, b) = edge(i);
                filled_side(a, b, all, rule)
            })
            .collect();
    }
    let longest = (0..n)
        .max_by(|x, y| {
            let (a, b) = (edge(*x), edge(*y));
            distance_sq(a.0, a.1).total_cmp(&distance_sq(b.0, b.1))
        })
        .unwrap_or(0);
    let (a, b) = edge(longest);
    vec![filled_side(a, b, all, rule); n]
}

/// Which side of the edge `a -> b` is filled (see [`edge_sides`]), probed
/// just off its midpoint against every outline under `rule`.
fn filled_side(a: [f32; 2], b: [f32; 2], all: &[Outline], rule: FillRule) -> Option<f32> {
    let len = distance_sq(a, b).sqrt();
    if len <= f32::EPSILON {
        return None;
    }
    let left = [-(b[1] - a[1]) / len, (b[0] - a[0]) / len];
    let mid = [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
    // Far from the origin f32 steps grow; keep the probe some steps clear of
    // the edge, but well inside the edge's own length.
    let magnitude = mid[0].abs().max(mid[1].abs()).max(1.0);
    let probe = (magnitude * 2e-6).max(1e-2).min(len * 0.25);
    let filled = |sign: f32| {
        let p = [
            mid[0] + left[0] * probe * sign,
            mid[1] + left[1] * probe * sign,
        ];
        let w = winding(all, p);
        match rule {
            FillRule::NonZero => w != 0,
            FillRule::EvenOdd => w % 2 != 0,
        }
    };
    match (filled(1.0), filled(-1.0)) {
        (true, false) => Some(1.0),
        (false, true) => Some(-1.0),
        _ => None,
    }
}

/// `contour` moved `edge_aa` toward each edge's filled side (`sides` as from
/// [`edge_sides`]) and `edge_aa` away from it, point for point. A corner moves
/// along its miter so both edges keep their distance; a corner touching an
/// edge with no side stays put.
fn offset_contour(
    contour: &[[f32; 2]],
    sides: &[Option<f32>],
    edge_aa: f32,
) -> (Vec<[f32; 2]>, Vec<[f32; 2]>) {
    let n = contour.len();
    let normals: Vec<Option<[f32; 2]>> = (0..n)
        .map(|i| {
            let (a, b) = (contour[i], contour[(i + 1) % n]);
            let len = distance_sq(a, b).sqrt().max(f32::EPSILON);
            sides[i].map(|side| [-(b[1] - a[1]) / len * side, (b[0] - a[0]) / len * side])
        })
        .collect();
    let mut inner = Vec::with_capacity(n);
    let mut outer = Vec::with_capacity(n);
    for (i, p) in contour.iter().enumerate() {
        let offset = match (normals[(i + n - 1) % n], normals[i]) {
            (Some(n0), Some(n1)) => miter(n0, n1),
            _ => [0.0, 0.0],
        };
        inner.push([p[0] + offset[0] * edge_aa, p[1] + offset[1] * edge_aa]);
        outer.push([p[0] - offset[0] * edge_aa, p[1] - offset[1] * edge_aa]);
    }
    (inner, outer)
}

/// The corner offset that keeps unit distance from both edges with unit
/// normals `n0` and `n1`, clamped to [`MITER_LIMIT`].
fn miter(n0: [f32; 2], n1: [f32; 2]) -> [f32; 2] {
    let cos = n0[0] * n1[0] + n0[1] * n1[1];
    if cos <= -0.999 {
        // The outline doubles back: no miter exists, offset along one edge.
        return n1;
    }
    let scale = 1.0 / (1.0 + cos);
    let v = [(n0[0] + n1[0]) * scale, (n0[1] + n1[1]) * scale];
    let len = (v[0] * v[0] + v[1] * v[1]).sqrt();
    if len > MITER_LIMIT {
        [v[0] / len * MITER_LIMIT, v[1] / len * MITER_LIMIT]
    } else {
        v
    }
}

/// Nonzero winding number of the closed `outlines` around `p`.
fn winding(outlines: &[Outline], p: [f32; 2]) -> i32 {
    let mut w = 0;
    for outline in outlines {
        // Only an outline spanning p's row and reaching p's right can cross the
        // ray from p toward +x.
        if p[1] < outline.min[1] || p[1] > outline.max[1] || p[0] > outline.max[0] {
            continue;
        }
        let contour = outline.points;
        for i in 0..contour.len() {
            let (a, b) = (contour[i], contour[(i + 1) % contour.len()]);
            let side = (b[0] - a[0]) * (p[1] - a[1]) - (p[0] - a[0]) * (b[1] - a[1]);
            if a[1] <= p[1] {
                if b[1] > p[1] && side > 0.0 {
                    w += 1;
                }
            } else if b[1] <= p[1] && side < 0.0 {
                w -= 1;
            }
        }
    }
    w
}

fn push_polygon(path: &mut Path, points: &[[f32; 2]]) {
    for (i, p) in points.iter().enumerate() {
        path.cmds.push(if i == 0 {
            PathCmd::MoveTo(*p)
        } else {
            PathCmd::LineTo(*p)
        });
    }
    path.cmds.push(PathCmd::Close);
}

fn signed_area(points: &[[f32; 2]]) -> f32 {
    let n = points.len();
    0.5 * (0..n)
        .map(|i| {
            let (a, b) = (points[i], points[(i + 1) % n]);
            a[0] * b[1] - b[0] * a[1]
        })
        .sum::<f32>()
}

fn distance_sq(a: [f32; 2], b: [f32; 2]) -> f32 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    dx * dx + dy * dy
}

#[cfg(test)]
#[path = "path_aa_tests.rs"]
mod tests;
