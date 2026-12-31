//! Indexed text retains pixel indices even when both palette colours are equal.

use super::*;

pub(super) fn paint(
    text: &mut Text,
    request: &FontRequest,
    mut paint: Paint<'_>,
    pixels: Pixels<'_>,
    palette: &[[u8; 4]],
) -> Result<(), TextError> {
    let colour = |rgb: [u8; 3]| {
        let (index, _) = palette
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| {
                (0..3)
                    .map(|i| {
                        let delta = i32::from(rgb[i]) - i32::from(entry[2 - i]);
                        delta * delta
                    })
                    .sum::<i32>()
            })
            .unwrap();
        [index as u8; 3]
    };
    paint.foreground = colour(paint.foreground);
    paint.background = colour(paint.background);
    let mut request = request.clone();
    request.quality = Quality::Monochrome;
    super::portable::paint(text, &request, paint, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    // spec: WIN32-GDI-7
    #[test]
    fn coverage_keeps_duplicate_indices_distinct_and_preserves_partial_bits_and_padding() {
        let original = [0xff, 0xad, 0xcc, 0xdd, 0x00, 0x55, 0xee, 0xff];
        let mut actual = original;
        let mut pixels = Pixels {
            bounds: crate::surface::Rect {
                x: 0,
                y: 0,
                w: 9,
                h: 2,
            },
            pitch: 4,
            format: crate::surface::PixelFormat::Indexed1,
            bytes: &mut actual,
        };
        super::super::portable::blend(&mut pixels, 3, 0, [0; 3], 255);
        super::super::portable::blend(&mut pixels, 4, 1, [1; 3], 255);
        assert_eq!(actual, [0xef, 0xad, 0xcc, 0xdd, 0x08, 0x55, 0xee, 0xff]);
    }
}
