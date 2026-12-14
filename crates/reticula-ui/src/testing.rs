//! Test-only helpers shared by the screen render tests.

use embedded_graphics::draw_target::DrawTarget;
use embedded_graphics::geometry::{OriginDimensions, Size};
use embedded_graphics::pixelcolor::Rgb565;
use embedded_graphics::primitives::Rectangle;
use embedded_graphics::Pixel;

use crate::theme::Theme;

/// A draw target that records every colour written, so a render can be
/// asserted on without a display.
///
/// Colours are matched per band rather than across the whole frame: the header
/// draws its own status indicators (including a red "not connected" marker), so
/// an unscoped `contains` matches colours the screen under test never chose.
pub struct Recorder {
    width: i32,
    height: i32,
    pixels: Vec<Option<Rgb565>>,
}

impl Recorder {
    pub fn new(width: i32, height: i32) -> Self {
        Self {
            width,
            height,
            pixels: vec![None; (width * height) as usize],
        }
    }

    /// Y of the bottom status line (the chat screen's status row; other
    /// screens put their footer here).
    pub fn status_y(&self, theme: &Theme) -> i32 {
        self.height - theme.line_h - theme.line_h
    }

    /// Whether `color` was drawn in the body: below the header, above the
    /// composer/status rows.
    pub fn contains_in_body(&self, color: Rgb565, theme: &Theme) -> bool {
        self.band(theme.header_h..self.status_y(theme), color)
    }

    /// Whether `color` was drawn anywhere in `rows`.
    pub fn contains_in_rows(&self, rows: core::ops::Range<i32>, color: Rgb565) -> bool {
        self.band(rows, color)
    }

    fn band(&self, rows: core::ops::Range<i32>, color: Rgb565) -> bool {
        let top = rows.start.max(0);
        let bottom = rows.end.min(self.height);
        (top..bottom).any(|y| {
            (0..self.width).any(|x| self.pixels[(y * self.width + x) as usize] == Some(color))
        })
    }
}

impl OriginDimensions for Recorder {
    fn size(&self) -> Size {
        Size::new(self.width as u32, self.height as u32)
    }
}

impl DrawTarget for Recorder {
    type Color = Rgb565;
    type Error = core::convert::Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        for pixel in pixels {
            let x = pixel.0.x;
            let y = pixel.0.y;
            if x >= 0 && y >= 0 && x < self.width && y < self.height {
                self.pixels[(y * self.width + x) as usize] = Some(pixel.1);
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Self::Color) -> Result<(), Self::Error> {
        for y in area.rows() {
            for x in area.columns() {
                if x >= 0 && y >= 0 && x < self.width && y < self.height {
                    self.pixels[(y * self.width + x) as usize] = Some(color);
                }
            }
        }
        Ok(())
    }
}