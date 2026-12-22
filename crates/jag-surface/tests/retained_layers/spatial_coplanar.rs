use super::*;
use jag_draw::spatial::{self, Matrix4};

const BODY: [u8; 4] = [20, 20, 20, 255];
const FACE: [u8; 4] = [0, 0, 255, 255];
const LIFTED: [u8; 4] = [255, 0, 0, 255];

/// `perspective(600px) rotateY(-24deg) rotateX(9deg)` about the canvas centre.
fn tilted() -> [f32; 16] {
    let (sx, cx) = 9f32.to_radians().sin_cos();
    let (sy, cy) = (-24f32).to_radians().sin_cos();
    let rotate_x = Matrix4::new(
        1., 0., 0., 0., 0., cx, sx, 0., 0., -sx, cx, 0., 0., 0., 0., 1.,
    );
    let rotate_y = Matrix4::new(
        cy, 0., -sy, 0., 0., 1., 0., 0., sy, 0., cy, 0., 0., 0., 0., 1.,
    );
    let mut camera = Matrix4::identity();
    camera.m34 = -1. / 600.;
    Matrix4::translation(-120., -120., 0.)
        .then(&rotate_x)
        .then(&rotate_y)
        .then(&camera)
        .then(&Matrix4::translation(120., 120., 0.))
        .to_array()
}

fn plane(c: &mut jag_surface::Canvas, z_px: f32, rect: [f32; 4], color: [u8; 4], z: i32) {
    let identity = Matrix4::identity().to_array();
    c.push_spatial_layer(
        Matrix4::translation(0., 0., z_px).to_array(),
        identity,
        false,
        false,
    );
    let [x, y, w, h] = rect;
    c.fill_rect(
        x,
        y,
        w,
        h,
        Brush::Solid(ColorLinPremul::from_srgba_u8(color)),
        z,
    );
    c.pop_spatial_layer();
}

fn render(paint: impl FnOnce(&mut jag_surface::Canvas)) -> impl Fn(f32, f32, f32) -> [u8; 4] {
    let (mut surface, _) = surfaces();
    surface.set_logical_pixels(true);
    let mut c = surface.begin_frame(240, 240);
    c.clear(ColorLinPremul::from_srgba_u8([255; 4]));
    c.push_spatial_layer(tilted(), Matrix4::identity().to_array(), true, false);
    paint(&mut c);
    c.pop_spatial_layer();
    let (_, _, pixels) = surface.end_frame_headless(c).unwrap();
    move |x, y, z| {
        let p = spatial::transform(Matrix4::from_array(tilted()), [x, y, z, 1.]);
        let (px, py) = ((p[0] / p[3]) as usize, (p[1] / p[3]) as usize);
        pixels[(py * 240 + px) * 4..][..4].try_into().unwrap()
    }
}

/// A lifted sibling must not make coplanar siblings compete by depth, whether
/// they share a parent or sit in a nested preserve-3d wrapper.
#[test]
fn coplanar_siblings_keep_paint_order_beside_a_lifted_plane() {
    let identity = Matrix4::identity().to_array();
    for nested in [false, true] {
        let at = render(|c| {
            plane(c, 0., [50., 20., 140., 215.], BODY, 1);
            if nested {
                c.push_spatial_layer(identity, identity, true, false);
            }
            plane(c, 0., [60., 30., 120., 150.], FACE, 2);
            plane(c, 60., [70., 130., 60., 30.], LIFTED, 3);
            if nested {
                c.pop_spatial_layer();
            }
        });
        for y in (36..120).step_by(3) {
            for x in (66..176).step_by(3) {
                assert_eq!(
                    at(x as f32, y as f32, 0.),
                    FACE,
                    "nested {nested} at {x},{y}"
                );
            }
        }
        assert_eq!(at(100., 145., 60.), LIFTED);
        assert_eq!(at(120., 225., 0.), BODY);
    }
}

/// The front plane reaches over the back one with nearly transparent ink, like
/// a soft shadow, and its centre is farther from the viewer.
#[test]
fn translucent_front_plane_blends_over_the_plane_behind_it() {
    let at = render(|c| {
        plane(c, 0., [10., 10., 220., 220.], BODY, 1);
        plane(c, 20., [150., 90., 60., 40.], LIFTED, 2);
        plane(c, 38., [20., 80., 185., 60.], [0, 0, 255, 3], 3);
    });
    let seen = at(180., 110., 20.);
    assert!(seen[0] > 240 && seen[1] < 10 && seen[2] < 30, "{seen:?}");
}
