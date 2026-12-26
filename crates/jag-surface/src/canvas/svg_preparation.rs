use super::Canvas;

impl Canvas {
    /// Ask workers to draw the SVGs of the frame that no cache holds yet, for a
    /// surface that uses logical pixels at this canvas's scale. This canvas and
    /// its clones keep the results until they are drawn.
    pub fn prepare_svgs(&mut self) -> jag_draw::SvgPreparation {
        // Scroll tiles are drawn whole, also where they leave the viewport.
        let reach = crate::surface::scroll_tiles::TILE_REACH as f32 / self.dpi_scale;
        let viewport = jag_draw::Rect {
            x: -reach,
            y: -reach,
            w: self.viewport.width as f32 / self.dpi_scale + 2. * reach,
            h: self.viewport.height as f32 / self.dpi_scale + 2. * reach,
        };
        let mut commands = self.painter.display_list().commands.clone();
        commands.extend(self.svg_draws.iter().map(
            |(path, origin, max_size, style, z, _, transform, _, _)| jag_draw::Command::DrawSvg {
                path: path.clone(),
                origin: *origin,
                max_size: *max_size,
                style: *style,
                z: *z,
                transform: *transform,
            },
        ));
        self.svg_preparation = jag_draw::SvgPreparation::request(
            &commands,
            viewport,
            self.dpi_scale,
            crate::resolve_asset_path,
        );
        self.svg_preparation.clone()
    }
}
