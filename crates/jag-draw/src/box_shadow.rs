//! Analytic rounded-box drop-shadow coverage.
//!
//! Computes the coverage (`0..=1`) of a Gaussian-blurred, rounded rectangle at
//! a point. This is the closed-form drop shadow used by browsers: convolving a
//! filled rounded rect with a 2D Gaussian. The result follows Evan Wallace's
//! method — the convolution is analytic along the x axis (an error-function
//! integral of the box span) and a few Gaussian-weighted samples across the y
//! axis trace the corner curve.
//!
//! Reference: <https://madebyevan.com/shaders/fast-rounded-rectangle-shadows/>
//!
//! CSS defines `blur-radius` as `2σ`, so callers pass `sigma = blur / 2`.
//!
//! This is the CPU twin of the GPU shadow shader (`SHADOW_INSTANCE_WGSL`).
//! Keeping the two in lockstep — same sample count, same math — lets the
//! profile be validated headlessly before any rasterization, and gives a
//! reference for the GPU port. `Y_SAMPLES` here MUST match the shader's loop.

use bytemuck::{Pod, Zeroable};

use crate::scene::{BoxShadowSpec, PathClip, Rect, RoundedRect, Transform2D};

const UNCLIPPED_MIN: [f32; 2] = [-1.0e9, -1.0e9];
const UNCLIPPED_MAX: [f32; 2] = [1.0e9, 1.0e9];

/// Per-shadow GPU instance consumed by `SHADOW_INSTANCE_WGSL`. One instance =
/// one expanded quad; the fragment shader computes coverage analytically.
///
/// Layout must match the shader's vertex attributes (locations 0..10), which
/// [`SHADOW_INSTANCE_ATTRIBUTES`] declares once for both shadow pipelines.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct ShadowInstance {
    /// Shadow rect top-left in world (logical, post-transform) pixels.
    pub lower: [f32; 2],
    /// Shadow rect bottom-right in world pixels.
    pub upper: [f32; 2],
    /// `(sigma, corner_radius, z_index, _pad)`.
    pub params: [f32; 4],
    /// Premultiplied linear RGBA.
    pub color: [f32; 4],
    /// Clip rect top-left in world pixels. Very large when unclipped.
    pub clip_min: [f32; 2],
    /// Clip rect bottom-right in world pixels. Very large when unclipped.
    pub clip_max: [f32; 2],
    /// Clip corner radii `(tl, tr, br, bl)` in world pixels.
    pub clip_radii: [f32; 4],
    /// Knocked-out owner in its local space: `(center_x, center_y, half_w,
    /// half_h)`. A zero half size means the shadow cuts nothing out.
    pub owner: [f32; 4],
    /// Owner corner radii `(tl, tr, br, bl)` in local units.
    pub owner_radii: [f32; 4],
    /// World-to-local transform `[a, b, c, d]`: `x = a*wx + c*wy + e`,
    /// `y = b*wx + d*wy + f`. Affine, so the vertex stage maps each corner and
    /// the interpolated local point is exact for any rotation or skew.
    pub owner_inverse: [f32; 4],
    /// World-to-local translation `[e, f]`.
    pub owner_inverse_translate: [f32; 2],
}

/// Vertex attributes of [`ShadowInstance`], shared by both shadow pipelines.
pub const SHADOW_INSTANCE_ATTRIBUTES: [wgpu::VertexAttribute; 11] = wgpu::vertex_attr_array![
    0 => Float32x2, 1 => Float32x2, 2 => Float32x4, 3 => Float32x4, 4 => Float32x2,
    5 => Float32x2, 6 => Float32x4, 7 => Float32x4, 8 => Float32x4, 9 => Float32x4,
    10 => Float32x2,
];

/// Inverse of an affine `[a, b, c, d, e, f]`, or `None` when it collapses.
fn invert(t: Transform2D) -> Option<[f32; 6]> {
    let [a, b, c, d, e, f] = t.m;
    let det = a * d - b * c;
    if det.abs() < 1.0e-12 || !det.is_finite() {
        return None;
    }
    let inv = 1.0 / det;
    Some([
        d * inv,
        -b * inv,
        -c * inv,
        a * inv,
        (c * f - d * e) * inv,
        (b * e - a * f) * inv,
    ])
}

#[inline]
fn apply_transform(t: Transform2D, p: [f32; 2]) -> [f32; 2] {
    let [a, b, c, d, e, f] = t.m;
    [a * p[0] + c * p[1] + e, b * p[0] + d * p[1] + f]
}

fn transform_rect_bounds(t: Transform2D, rect: Rect) -> ([f32; 2], [f32; 2]) {
    let x0 = rect.x;
    let y0 = rect.y;
    let x1 = rect.x + rect.w;
    let y1 = rect.y + rect.h;
    let p0 = apply_transform(t, [x0, y0]);
    let p1 = apply_transform(t, [x1, y0]);
    let p2 = apply_transform(t, [x0, y1]);
    let p3 = apply_transform(t, [x1, y1]);
    (
        [
            p0[0].min(p1[0]).min(p2[0]).min(p3[0]),
            p0[1].min(p1[1]).min(p2[1]).min(p3[1]),
        ],
        [
            p0[0].max(p1[0]).max(p2[0]).max(p3[0]),
            p0[1].max(p1[1]).max(p2[1]).max(p3[1]),
        ],
    )
}

impl ShadowInstance {
    /// Build an instance from a display-list `BoxShadow` (outer shadow).
    ///
    /// The blurred shape is the element rect, displaced by `offset` and expanded
    /// by `spread` on every side. `BoxShadowSpec::blur_radius` is the CSS blur
    /// radius (`2σ`), so `sigma = blur_radius / 2`.
    ///
    /// The transform is applied exactly for translation and uniform scale (the
    /// common cases): bounds are transformed and re-normalized, and `sigma` /
    /// `corner` scale by `√|det|`. Rotation, skew, and non-uniform scale fall
    /// back to an axis-aligned approximation — tracked as a follow-up, not
    /// silently treated as exact.
    ///
    /// `corner` uses the largest of the four border radii (exact for the common
    /// uniform-radius and sharp cases; mixed radii are approximate — follow-up).
    pub fn from_box_shadow(
        rrect: RoundedRect,
        spec: BoxShadowSpec,
        z: i32,
        transform: Transform2D,
        clip: Option<Rect>,
    ) -> Self {
        Self::from_box_shadow_with_clip(rrect, spec, z, transform, clip.map(PathClip::rect))
    }

    pub fn from_box_shadow_with_clip(
        rrect: RoundedRect,
        spec: BoxShadowSpec,
        z: i32,
        transform: Transform2D,
        clip: Option<PathClip>,
    ) -> Self {
        let r = rrect.rect;
        let spread = spec.spread;
        let lo_local = [r.x + spec.offset[0] - spread, r.y + spec.offset[1] - spread];
        let hi_local = [
            r.x + r.w + spec.offset[0] + spread,
            r.y + r.h + spec.offset[1] + spread,
        ];
        let a = apply_transform(transform, lo_local);
        let b = apply_transform(transform, hi_local);
        let lower = [a[0].min(b[0]), a[1].min(b[1])];
        let upper = [a[0].max(b[0]), a[1].max(b[1])];

        let [m0, m1, m2, m3, _, _] = transform.m;
        let scale = (m0 * m3 - m1 * m2).abs().sqrt();

        let sigma = (spec.blur_radius * 0.5) * scale;
        let max_radius = rrect
            .radii
            .tl
            .max(rrect.radii.tr)
            .max(rrect.radii.br)
            .max(rrect.radii.bl);
        let corner = if max_radius > 0.0 {
            (max_radius + spread).max(0.0) * scale
        } else {
            0.0
        };

        let c = spec.color;
        let (clip_min, clip_max, clip_radii) = clip
            .map(|clip| {
                let (min, max) = transform_rect_bounds(transform, clip.rect);
                let radii = clip.radii.map(|radius| (radius * scale).max(0.0));
                (min, max, radii)
            })
            .unwrap_or((UNCLIPPED_MIN, UNCLIPPED_MAX, [0.0; 4]));
        let knockout = spec.knockout.then(|| invert(transform)).flatten();
        let (owner, owner_radii, inverse) = match knockout {
            Some(inverse) => (
                [r.x + r.w * 0.5, r.y + r.h * 0.5, r.w * 0.5, r.h * 0.5],
                [
                    rrect.radii.tl,
                    rrect.radii.tr,
                    rrect.radii.br,
                    rrect.radii.bl,
                ],
                inverse,
            ),
            None => ([0.0; 4], [0.0; 4], [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
        };
        Self {
            lower,
            upper,
            params: [sigma, corner, z as f32, 0.0],
            color: [c.r, c.g, c.b, c.a],
            clip_min,
            clip_max,
            clip_radii,
            owner,
            owner_radii,
            owner_inverse: [inverse[0], inverse[1], inverse[2], inverse[3]],
            owner_inverse_translate: [inverse[4], inverse[5]],
        }
    }
}

/// Fraction of a pixel outside a knocked-out owner: the CPU twin of the
/// shader's `outside_owner`, which MUST stay in lockstep with it.
///
/// `p` is the point relative to the owner's centre in local units, `half` the
/// owner's half size, `radii` its `(tl, tr, br, bl)` corners (each clamped to
/// half the shorter side, as the CPU mask did) and `pixel` the local size of
/// one device pixel. A zero `half` knocks nothing out.
pub fn outside_owner_coverage(p: [f32; 2], half: [f32; 2], radii: [f32; 4], pixel: f32) -> f32 {
    if half[0] <= 0.0 || half[1] <= 0.0 {
        return 1.0;
    }
    let radius = match (p[0] < 0.0, p[1] < 0.0) {
        (true, true) => radii[0],
        (false, true) => radii[1],
        (false, false) => radii[2],
        (true, false) => radii[3],
    }
    .clamp(0.0, half[0].min(half[1]));
    let q = [p[0].abs() - half[0] + radius, p[1].abs() - half[1] + radius];
    let outside = (q[0].max(0.0).powi(2) + q[1].max(0.0).powi(2)).sqrt();
    let distance = outside + q[0].max(q[1]).min(0.0) - radius;
    (0.5 + distance / pixel.max(1.0e-6)).clamp(0.0, 1.0)
}

/// Number of Gaussian-weighted samples taken across the y axis to trace the
/// corner curve. Evan Wallace reports four is visually sufficient; the GPU
/// shader uses the same count so CPU and GPU agree.
pub const Y_SAMPLES: usize = 4;

/// Error function via Abramowitz & Stegun 7.1.26 (`|error| < 1.5e-7`). The
/// coefficients are that formula's constants, not free parameters. Evaluated
/// in f64 because they carry more precision than f32 represents.
#[inline]
fn erf(x: f32) -> f32 {
    let z = (x as f64).abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * z);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    let erf = 1.0 - poly * (-z * z).exp();
    (if x >= 0.0 { erf } else { -erf }) as f32
}

/// Unit-area Gaussian with standard deviation `sigma`, evaluated at `x`.
#[inline]
fn gaussian(x: f32, sigma: f32) -> f32 {
    let two_pi = 2.0 * std::f32::consts::PI;
    (-(x * x) / (2.0 * sigma * sigma)).exp() / (two_pi.sqrt() * sigma)
}

/// Coverage of the 1D span `[lo, hi]` convolved with a Gaussian of standard
/// deviation `sigma`, evaluated at `p`: `Φ((hi-p)/σ) - Φ((lo-p)/σ)`.
#[inline]
fn span_coverage(p: f32, lo: f32, hi: f32, sigma: f32) -> f32 {
    let inv = 1.0 / (sigma * std::f32::consts::SQRT_2);
    0.5 * (erf((hi - p) * inv) - erf((lo - p) * inv))
}

/// Horizontal half-width of the rounded rect at vertical offset `y_local` from
/// the center: full `half_x` in the straight section, curving inward by the
/// circular corner once `|y_local|` enters the corner band.
#[inline]
fn rounded_half_width(y_local: f32, half: [f32; 2], corner: f32) -> f32 {
    // `delta` is how far `|y_local|` has pushed past the straight section into
    // the corner band (0 while still in the straight section).
    let delta = (half[1] - corner - y_local.abs()).min(0.0);
    half[0] - corner + (corner * corner - delta * delta).max(0.0).sqrt()
}

/// Coverage of a sharp (un-blurred) rounded rect at a centered point — used
/// when `sigma` is ~0 so the Gaussian collapses to a hard edge.
#[inline]
fn sharp_inside(px: f32, py: f32, half: [f32; 2], corner: f32) -> f32 {
    if px.abs() > half[0] || py.abs() > half[1] {
        return 0.0;
    }
    if corner <= 0.0 {
        return 1.0;
    }
    // Inside the corner band on both axes: test against the corner circle.
    let dx = px.abs() - (half[0] - corner);
    let dy = py.abs() - (half[1] - corner);
    if dx <= 0.0 || dy <= 0.0 {
        return 1.0;
    }
    if dx * dx + dy * dy <= corner * corner {
        1.0
    } else {
        0.0
    }
}

/// Coverage (`0..=1`) of a rounded rect spanning `lower..upper` (top-left to
/// bottom-right, same coordinate space as `point`), blurred by a Gaussian of
/// standard deviation `sigma`, with circular corners of radius `corner`.
///
/// `corner` is clamped to half the shorter side. `sigma <= 0` yields the sharp
/// (un-blurred) mask.
pub fn rounded_box_shadow_coverage(
    lower: [f32; 2],
    upper: [f32; 2],
    point: [f32; 2],
    sigma: f32,
    corner: f32,
) -> f32 {
    let half = [(upper[0] - lower[0]) * 0.5, (upper[1] - lower[1]) * 0.5];
    if half[0] <= 0.0 || half[1] <= 0.0 {
        return 0.0;
    }
    let corner = corner.clamp(0.0, half[0].min(half[1]));
    let center = [(lower[0] + upper[0]) * 0.5, (lower[1] + upper[1]) * 0.5];
    let px = point[0] - center[0];
    let py = point[1] - center[1];

    if sigma <= 0.0 {
        return sharp_inside(px, py, half, corner);
    }

    // The Gaussian tail past 3σ is negligible; only integrate the y range where
    // the box and the kernel overlap.
    let low = py - half[1];
    let high = py + half[1];
    let start = (-3.0 * sigma).clamp(low, high);
    let end = (3.0 * sigma).clamp(low, high);
    let step = (end - start) / Y_SAMPLES as f32;
    if step <= 0.0 {
        return 0.0;
    }

    let mut y = start + step * 0.5;
    let mut value = 0.0;
    for _ in 0..Y_SAMPLES {
        let curved = rounded_half_width(py - y, half, corner);
        value += span_coverage(px, -curved, curved, sigma) * gaussian(y, sigma) * step;
        y += step;
    }
    value.clamp(0.0, 1.0)
}
