//! jag paths as lyon paths, and the curve tolerance fills flatten them with.

use crate::scene::{Path, PathCmd};

/// `path` as a lyon path (curves kept; lyon flattens them with the tolerance).
pub(super) fn to_lyon_path(path: &Path) -> lyon_path::Path {
    use lyon_geom::point;

    let mut builder = lyon_path::Path::builder();
    let mut started = false;
    for cmd in &path.cmds {
        match *cmd {
            PathCmd::MoveTo(p) => {
                if started {
                    builder.end(false);
                }
                builder.begin(point(p[0], p[1]));
                started = true;
            }
            PathCmd::LineTo(p) => {
                if !started {
                    builder.begin(point(p[0], p[1]));
                    started = true;
                } else {
                    builder.line_to(point(p[0], p[1]));
                }
            }
            PathCmd::QuadTo(c, p) => {
                builder.quadratic_bezier_to(point(c[0], c[1]), point(p[0], p[1]));
            }
            PathCmd::CubicTo(c1, c2, p) => {
                builder.cubic_bezier_to(
                    point(c1[0], c1[1]),
                    point(c2[0], c2[1]),
                    point(p[0], p[1]),
                );
            }
            PathCmd::Close => {
                builder.end(true);
                started = false;
            }
        }
    }
    if started {
        builder.end(false);
    }
    builder.build()
}

/// Curve flattening tolerance for fills, in local pixels.
pub(super) fn fill_tolerance() -> f32 {
    std::env::var("LYON_TOLERANCE")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(0.1)
}
