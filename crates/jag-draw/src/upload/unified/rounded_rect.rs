use crate::display_list::Command;
use crate::scene::{Brush, ColorLinPremul, RoundedRect, Transform2D};

use super::super::gradient_aa::{RoundedRectGradient, push_rounded_rect_gradient_aa};
use super::super::shapes::push_rounded_rect_aa;
use super::UnifiedBuilder;

impl UnifiedBuilder {
    pub(super) fn handle_rounded_rect(&mut self, cmd: &Command) {
        let Command::DrawRoundedRect {
            rrect,
            brush,
            transform,
            z,
            ..
        } = cmd
        else {
            return;
        };
        let final_transform = *transform;
        let opa = self.current_opacity();
        match brush {
            Brush::Solid(col) => {
                let color = Self::premul_opa([col.r, col.g, col.b, col.a], opa);
                let index_start = self.transparent_indices.len();
                push_rounded_rect_aa(
                    &mut self.transparent_vertices,
                    &mut self.transparent_indices,
                    *rrect,
                    color,
                    *z as f32,
                    final_transform,
                    self.edge_aa,
                );
                let index_end = self.transparent_indices.len();
                let clip = self.current_clip();
                self.record_transparent_batch(*z, index_start, index_end, clip);
            }
            Brush::LinearGradient { start, end, stops } => {
                let gradient = RoundedRectGradient::Linear {
                    start: *start,
                    end: *end,
                };
                self.push_gradient_rounded_rect(*rrect, gradient, stops, *z, final_transform, opa);
            }
            Brush::RadialGradient {
                center,
                radius,
                radius_y,
                stops,
            } => {
                let gradient = RoundedRectGradient::Radial {
                    center: *center,
                    radius: [*radius, *radius_y],
                };
                self.push_gradient_rounded_rect(*rrect, gradient, stops, *z, final_transform, opa);
            }
            Brush::ConicGradient {
                center,
                start_angle,
                stops,
            } => {
                let gradient = RoundedRectGradient::Conic {
                    center: *center,
                    start_angle: *start_angle,
                };
                self.push_gradient_rounded_rect(*rrect, gradient, stops, *z, final_transform, opa);
            }
        }
    }

    /// A gradient rounded rect with a coverage fringe: always in the blended
    /// stream, since the fringe is translucent even when every stop is opaque.
    fn push_gradient_rounded_rect(
        &mut self,
        rrect: RoundedRect,
        gradient: RoundedRectGradient,
        stops: &[(f32, ColorLinPremul)],
        z: i32,
        transform: Transform2D,
        opa: f32,
    ) {
        let packed: Vec<(f32, [f32; 4])> = stops
            .iter()
            .map(|(tpos, c)| (*tpos, Self::premul_opa([c.r, c.g, c.b, c.a], opa)))
            .collect();
        if packed.is_empty() {
            return;
        }
        let index_start = self.transparent_indices.len();
        push_rounded_rect_gradient_aa(
            &mut self.transparent_vertices,
            &mut self.transparent_indices,
            rrect,
            gradient,
            &packed,
            z as f32,
            transform,
            self.edge_aa,
        );
        let index_end = self.transparent_indices.len();
        let clip = self.current_clip();
        self.record_transparent_batch(z, index_start, index_end, clip);
    }
}
