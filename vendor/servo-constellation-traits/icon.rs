/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The small picture of a website for its tab. A page process makes it as large as all others, so
//! that the browser process only gets a fixed number of pixels and never opens a picture for it.

use serde::{Deserialize, Serialize};

/// A square of pixels with red, green, blue and alpha, which the colors are multiplied with.
#[derive(Clone, Deserialize, Serialize)]
pub struct Icon(Vec<u8>);

impl Icon {
    /// As large as a tab needs it on a screen with four times the usual pixels.
    const SIDE: usize = 64;

    /// `pixel` gives the pixel in this place, counted in rows from the top left. The picture keeps
    /// its shape, with nothing around it.
    pub fn new(width: usize, height: usize, pixel: impl Fn(usize) -> [u8; 4]) -> Option<Self> {
        let longest = width.max(height);
        if width == 0 || height == 0 {
            return None;
        }
        let part = |length: usize| (length * Self::SIDE).div_ceil(longest);
        let (columns, rows) = (part(width), part(height));
        let small = scale(pixel, [width, height], [columns, rows]);
        let (left, top) = ((Self::SIDE - columns) / 2, (Self::SIDE - rows) / 2);
        let mut all = vec![0; Self::SIDE * Self::SIDE * 4];
        for (row, line) in small.chunks_exact(columns).enumerate() {
            let start = ((top + row) * Self::SIDE + left) * 4;
            all[start..start + columns * 4].copy_from_slice(line.as_flattened());
        }
        Some(Self(all))
    }

    /// Whether it has as many pixels as it should. Look before using one from a page process.
    pub fn fits(&self) -> bool {
        self.0.len() == Self::SIDE * Self::SIDE * 4
    }

    /// The pixels of this icon with another size.
    pub fn with_side(&self, side: usize) -> Vec<[u8; 4]> {
        let (pixels, _) = self.0.as_chunks();
        scale(|place| pixels[place], [Self::SIDE; 2], [side; 2])
    }
}

/// Each new pixel is the average of what it covers, so small icons stay sharp when they get larger
/// by a whole number and smaller again.
fn scale(
    pixel: impl Fn(usize) -> [u8; 4],
    [width, height]: [usize; 2],
    [columns, rows]: [usize; 2],
) -> Vec<[u8; 4]> {
    let pixel = |place| pixel(place).map(f32::from);
    // Each of these also swaps the rows and the columns.
    let narrow = scale_rows(pixel, [width, height], columns);
    let small = scale_rows(|place| narrow[place], [height, columns], rows);
    let round = |pixel: [f32; 4]| pixel.map(|part| part.round() as u8);
    small.into_iter().map(round).collect()
}

fn scale_rows(
    pixel: impl Fn(usize) -> [f32; 4],
    [width, height]: [usize; 2],
    columns: usize,
) -> Vec<[f32; 4]> {
    let step = width as f32 / columns as f32;
    let mut all = Vec::with_capacity(columns * height);
    for column in 0..columns {
        let (start, end) = (column as f32 * step, (column + 1) as f32 * step);
        let covered = start as usize..(end.ceil() as usize).min(width);
        for row in 0..height {
            let mut sum = [0.0; 4];
            let mut weights = 0.0;
            for at in covered.clone() {
                let weight = (end.min(at as f32 + 1.0) - start.max(at as f32)).max(0.0);
                let parts = pixel(row * width + at);
                sum = std::array::from_fn(|part| sum[part] + parts[part] * weight);
                weights += weight;
            }
            all.push(sum.map(|part| part / f32::max(weights, f32::EPSILON)));
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: [u8; 4] = [255, 0, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];

    #[test]
    fn an_icon_of_the_right_size_stays_as_it_is() {
        let pixels: Vec<_> = (0..=255)
            .map(|place| [place, 0, 255 - place, 255])
            .collect();
        let icon = Icon::new(16, 16, |place| pixels[place]).unwrap();
        assert!(icon.fits());
        assert_eq!(icon.with_side(16), pixels);
    }

    #[test]
    fn a_wide_picture_keeps_its_shape() {
        let icon = Icon::new(200, 100, |place| if place % 200 < 100 { RED } else { BLUE }).unwrap();
        let small = icon.with_side(4);
        let expected = [
            [[0; 4]; 4],
            [RED, RED, BLUE, BLUE],
            [RED, RED, BLUE, BLUE],
            [[0; 4]; 4],
        ];
        assert_eq!(small, expected.as_flattened());
        // A thin line can still be seen.
        let line = Icon::new(1, 5000, |_| RED).unwrap();
        assert!(line.with_side(64).contains(&RED));
        assert!(Icon::new(0, 5, |_| RED).is_none());
    }

    #[test]
    fn an_icon_of_another_size_is_noticed() {
        assert!(!Icon(vec![0; 16]).fits());
        assert!(!Icon(Vec::new()).fits());
    }
}
