//! Back-to-front order for the projected planes of one 3D context.
use jag_draw::{Rect, spatial};

/// Planes closer than this many CSS pixels are coplanar: too small to see, and
/// above the f32 rounding of page-sized matrix products.
const COPLANAR_PX: f64 = 0.05;
/// NDC depth shared by one context, centred on its composite's own z.
const DEPTH_RANGE: f32 = 0.8;
/// Separates coplanar neighbours when real depth is in use; above f32 depth
/// rounding, below any visible shift of an intersection line.
const COPLANAR_BIAS: f32 = 1e-5;

struct Face {
    points: Vec<[f64; 3]>,
    normal: [f64; 3],
    area: f64,
}

impl Face {
    /// `None` when the plane is behind the camera or edge-on, so has no pixels.
    fn new(quad: &[[f32; 4]; 4]) -> Option<Self> {
        let points: Vec<[f64; 3]> = spatial::camera_clip(quad)
            .iter()
            .map(|p| std::array::from_fn(|i| f64::from(p[i]) / f64::from(p[3])))
            .collect();
        // Newell's method: exact for planar polygons, stable for thin ones.
        let normal: [f64; 3] = std::array::from_fn(|axis| {
            let (u, v) = ((axis + 1) % 3, (axis + 2) % 3);
            let next = points.iter().cycle().skip(1);
            let edges = points.iter().zip(next);
            edges.map(|(a, b)| (a[u] - b[u]) * (a[v] + b[v])).sum()
        });
        let area = normal.iter().map(|n| n * n).sum::<f64>().sqrt();
        // Point every normal at the viewer (+z).
        let scale = area.copysign(normal[2]);
        let normal = normal.map(|n| n / scale);
        (normal[2] > f64::from(f32::EPSILON)).then_some(Self {
            points,
            normal,
            area,
        })
    }

    /// Nearest and farthest signed distance of `other` from this plane.
    fn distances(&self, other: &Self) -> (f64, f64) {
        let origin = self.points[0];
        other.points.iter().fold((0f64, 0f64), |(lo, hi), p| {
            let d: f64 = (0..3).map(|i| self.normal[i] * (p[i] - origin[i])).sum();
            (lo.min(d), hi.max(d))
        })
    }

    /// Whether `other` is in front; coplanar keeps paint order, so `later` wins.
    fn is_behind(&self, other: &Self, later: bool) -> Option<bool> {
        match self.distances(other) {
            (lo, hi) if lo > -COPLANAR_PX && hi < COPLANAR_PX => Some(later),
            (lo, _) if lo > -COPLANAR_PX => Some(true),
            (_, hi) if hi < COPLANAR_PX => Some(false),
            _ => None,
        }
    }
}

/// `Some(true)` when `b` paints over `a`; `None` when the planes cross.
fn paints_over(a: &Face, b: &Face) -> Option<bool> {
    // The larger face defines its plane more accurately.
    if a.area >= b.area {
        a.is_behind(b, true)
            .or_else(|| b.is_behind(a, false).map(|v| !v))
    } else {
        b.is_behind(a, false)
            .map(|v| !v)
            .or_else(|| a.is_behind(b, true))
    }
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

/// Indices of the visible planes from back to front, each with a quad whose
/// depth realises that order. `planes` is in paint order.
///
/// Planes that do not cross get one flat depth each: antialiased edges and
/// shadows then blend instead of hiding what is behind them. Crossing planes
/// have no single order and keep per-pixel depth.
pub(super) fn back_to_front(planes: &[([[f32; 4]; 4], Rect)]) -> Vec<(usize, [[f32; 4]; 4])> {
    let mut left: Vec<(usize, Face)> = planes
        .iter()
        .enumerate()
        .filter_map(|(i, (quad, _))| Some((i, Face::new(quad)?)))
        .collect();
    let mut crossing = false;
    // (back, front) pairs of plane indices.
    let mut order = Vec::new();
    for (n, (i, a)) in left.iter().enumerate() {
        for (j, b) in &left[n + 1..] {
            if !overlaps(planes[*i].1, planes[*j].1) {
                continue;
            }
            match paints_over(a, b) {
                Some(true) => order.push((*i, *j)),
                Some(false) => order.push((*j, *i)),
                None => crossing = true,
            }
        }
    }
    let mean_depth = |f: &Face| f.points.iter().map(|p| p[2]).sum::<f64>() / f.points.len() as f64;
    let mut sorted = Vec::with_capacity(left.len());
    while !left.is_empty() {
        let ready = left
            .iter()
            .position(|(i, _)| !order.iter().any(|(_, front)| front == i));
        // Planes can overlap in a ring without crossing; per-pixel depth
        // resolves that too.
        let next = ready.unwrap_or_else(|| {
            crossing = true;
            (0..left.len())
                .min_by(|a, b| mean_depth(&left[*a].1).total_cmp(&mean_depth(&left[*b].1)))
                .unwrap_or(0)
        });
        let (index, face) = left.remove(next);
        order.retain(|(back, _)| *back != index);
        sorted.push((index, face));
    }
    let depths = || sorted.iter().flat_map(|(_, f)| &f.points).map(|p| p[2]);
    let (min, max) = (
        depths().fold(f64::INFINITY, f64::min) as f32,
        depths().fold(f64::NEG_INFINITY, f64::max) as f32,
    );
    let (middle, span) = ((min + max) * 0.5, (max - min).max(1.));
    let count = sorted.len() as f32;
    sorted
        .iter()
        .enumerate()
        .map(|(rank, (index, _))| {
            let rank = rank as f32;
            let quad = planes[*index].0.map(|[x, y, z, w]| {
                let depth = if crossing {
                    -(z - middle * w) / span * DEPTH_RANGE - rank * COPLANAR_BIAS * w
                } else {
                    (0.5 - (rank + 0.5) / count) * DEPTH_RANGE * w
                };
                [x, y, depth, w]
            });
            (*index, quad)
        })
        .collect()
}
