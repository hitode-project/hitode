//! Medium-quality VNDB covers. All decoding runs in the bounded cover job,
//! before taking the library lock or returning any bytes to the webview.
use super::CoverQuality;
use std::io::Cursor;

const EDGE: usize = 1280;
const INVALID: &str = "Invalid or unsupported VNDB cover";
const LARGE: &str = "VNDB cover exceeds decoder budget";

pub(super) fn compress(mime: &str, bytes: &[u8]) -> Result<Vec<u8>, String> {
    let image = match mime {
        "image/jpeg" => jpeg(bytes)?,
        "image/png" => png(bytes)?,
        "image/webp" => webp(bytes)?,
        _ => return Err(INVALID.into()),
    };
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 85)
        .encode(
            &image.rgb,
            image.width as u16,
            image.height as u16,
            jpeg_encoder::ColorType::Rgb,
        )
        .map_err(|e| e.to_string())?;
    crate::covers::validate("image/jpeg", &out)?;
    Ok(out)
}

fn dimensions(width: usize, height: usize) -> Result<(usize, usize), String> {
    CoverQuality::Medium.check_dimensions(imagesize::ImageSize { width, height })?;
    let longest = width.max(height);
    if longest <= EDGE {
        return Ok((width, height));
    }
    let fit = |v: usize| ((v * EDGE + longest / 2) / longest).max(1);
    Ok((fit(width), fit(height)))
}

fn jpeg(bytes: &[u8]) -> Result<Resampler, String> {
    use jpeg_decoder::{CodingProcess, Decoder, PixelFormat};
    let mut decoder = Decoder::new(bytes);
    decoder.read_info().map_err(|e| e.to_string())?;
    let info = decoder.info().ok_or(INVALID)?;
    let (w, h) = (info.width as usize, info.height as usize);
    let target = dimensions(w, h)?;
    if !matches!(info.pixel_format, PixelFormat::RGB24 | PixelFormat::L8)
        || info.coding_process == CodingProcess::Lossless
    {
        return Err(INVALID.into());
    }
    // Reduce during inverse DCT, before allocating RGB pixels. Request both
    // axes at EDGE because the decoder stops when either one reaches it.
    let (sw, sh) = decoder
        .scale(EDGE as u16, EDGE as u16)
        .map_err(|e| e.to_string())?;
    let (sw, sh) = (sw as usize, sh as usize);
    let channels = info.pixel_format.pixel_bytes();
    // Progressive scans keep full-resolution i16 coefficients in addition to
    // scaled planes and the final pixel buffer. Budget those separately.
    let coefficients = if info.coding_process == CodingProcess::DctProgressive {
        w * h * channels * 2
    } else {
        0
    };
    if coefficients + sw * sh * channels * 2 > 56 * 1024 * 1024 {
        return Err(LARGE.into());
    }
    decoder.set_max_decoding_buffer_size(20 * 1024 * 1024);
    let pixels = decoder.decode().map_err(|e| e.to_string())?;
    drop(decoder);
    Resampler::new(sw, sh, target).frame(&pixels, channels)
}

fn png(bytes: &[u8]) -> Result<Resampler, String> {
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: 4 * 1024 * 1024,
        },
    );
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_ignore_text_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let info = reader.info();
    let (w, h) = (info.width as usize, info.height as usize);
    let mut image = Resampler::new(w, h, dimensions(w, h)?);
    let channels = reader.output_color_type().0.samples();
    if info.animation_control.is_some() {
        return Err(INVALID.into());
    }
    if info.interlaced {
        // Adam7 passes revisit rows. Only allow a bounded full-frame buffer.
        let len = reader
            .output_buffer_size()
            .filter(|&n| n <= 24 * 1024 * 1024)
            .ok_or(LARGE)?;
        let mut pixels = vec![0; len];
        reader.next_frame(&mut pixels).map_err(|e| e.to_string())?;
        return image.frame(&pixels, channels);
    }
    for _ in 0..h {
        let row = reader
            .next_row()
            .map_err(|e| e.to_string())?
            .ok_or(INVALID)?;
        image.push(row.data(), channels)?;
    }
    reader.finish().map_err(|e| e.to_string())?;
    Ok(image)
}

fn webp(bytes: &[u8]) -> Result<Resampler, String> {
    let mut decoder =
        image_webp::WebPDecoder::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let (w, h) = decoder.dimensions();
    let (w, h) = (w as usize, h as usize);
    let target = dimensions(w, h)?;
    // WebP can need additional full-frame buffers for alpha and transforms.
    if decoder.is_animated() || w * h > 4_000_000 {
        return Err(LARGE.into());
    }
    let channels = if decoder.has_alpha() { 4 } else { 3 };
    let mut pixels = vec![0; w * h * channels];
    decoder.read_image(&mut pixels).map_err(|e| e.to_string())?;
    drop(decoder);
    Resampler::new(w, h, target).frame(&pixels, channels)
}

// Area averaging for downscaling only. One input pixel spans at most two
// output columns and rows. Keep two scanlines of sums, not a second source
// bitmap. The 16 MP input cap bounds each channel sum by 255 * 16,000,000.
struct Resampler {
    src_w: usize,
    src_h: usize,
    width: usize,
    height: usize,
    row: Vec<[u32; 3]>,
    sums: Vec<[u32; 3]>,
    remaining: usize,
    rgb: Vec<u8>,
}

impl Resampler {
    fn new(src_w: usize, src_h: usize, (width, height): (usize, usize)) -> Self {
        Self {
            src_w,
            src_h,
            width,
            height,
            row: vec![[0; 3]; width],
            sums: vec![[0; 3]; width],
            remaining: src_h,
            rgb: Vec::with_capacity(width * height * 3),
        }
    }

    fn frame(mut self, pixels: &[u8], channels: usize) -> Result<Self, String> {
        if pixels.len() != self.src_w * self.src_h * channels {
            return Err(INVALID.into());
        }
        for row in pixels.chunks_exact(self.src_w * channels) {
            self.push(row, channels)?;
        }
        Ok(self)
    }

    fn push(&mut self, bytes: &[u8], channels: usize) -> Result<(), String> {
        if bytes.len() != self.src_w * channels {
            return Err(INVALID.into());
        }
        self.row.fill([0; 3]);
        for (x, pixel) in bytes.chunks_exact(channels).enumerate() {
            let color = match *pixel {
                [g] => [g; 3],
                [r, g, b] => [r, g, b],
                [g, a] => [white(g, a); 3],
                [r, g, b, a] => [white(r, a), white(g, a), white(b, a)],
                _ => return Err(INVALID.into()),
            };
            let start = x * self.width;
            let column = start / self.src_w;
            let first = self.width.min(self.src_w - start % self.src_w);
            for (c, v) in color.into_iter().enumerate() {
                self.row[column][c] += u32::from(v) * first as u32;
                if first < self.width {
                    self.row[column + 1][c] += u32::from(v) * (self.width - first) as u32;
                }
            }
        }
        let mut span = self.height;
        while span > 0 {
            let part = span.min(self.remaining);
            for (sum, row) in self.sums.iter_mut().zip(&self.row) {
                for c in 0..3 {
                    sum[c] += row[c] * part as u32;
                }
            }
            self.remaining -= part;
            span -= part;
            if self.remaining == 0 {
                let area = (self.src_w * self.src_h) as u32;
                for pixel in &self.sums {
                    self.rgb
                        .extend(pixel.map(|v| ((v + area / 2) / area) as u8));
                }
                self.sums.fill([0; 3]);
                self.remaining = self.src_h;
            }
        }
        Ok(())
    }
}

// JPEG has no alpha. Composite before filtering to avoid dark transparent edges.
fn white(value: u8, alpha: u8) -> u8 {
    (255 - ((255 - u32::from(value)) * u32::from(alpha) + 127) / 255) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-VNDB-1
    #[test]
    fn fits_both_orientations_and_never_enlarges() {
        assert_eq!(dimensions(3200, 1800).unwrap(), (1280, 720));
        assert_eq!(dimensions(1800, 3200).unwrap(), (720, 1280));
        assert_eq!(dimensions(1, 8192).unwrap(), (1, 1280));
        assert_eq!(dimensions(160, 90).unwrap(), (160, 90));
        assert!(dimensions(4096, 4096).is_err());
        assert!(dimensions(0, 9).is_err());
    }

    // spec: HOST-VNDB-1
    #[test]
    fn fractional_coverage_is_averaged_in_both_axes() {
        // The center pixel contributes 1/9 of each output pixel.
        let image = Resampler::new(3, 3, (2, 2))
            .frame(&[0, 0, 0, 0, 252, 0, 0, 0, 0], 1)
            .unwrap();
        assert_eq!(image.rgb, [28; 12]);
        let image = Resampler::new(2, 1, (1, 1))
            .frame(&[255, 0, 0, 255, 0, 0, 0, 0], 4)
            .unwrap();
        assert_eq!(image.rgb, [255, 128, 128]);
    }

    // spec: HOST-VNDB-1
    #[test]
    fn saves_resized_jpeg_and_preserves_small_webp_dimensions() {
        let mut source = Vec::new();
        jpeg_encoder::Encoder::new(&mut source, 93)
            .encode(
                &vec![80; 3072 * 512],
                3072,
                512,
                jpeg_encoder::ColorType::Luma,
            )
            .unwrap();
        let result = compress("image/jpeg", &source).unwrap();
        let size = imagesize::blob_size(&result).unwrap();
        assert_eq!((size.width, size.height), (1280, 213));
        let pixels = jpeg_decoder::Decoder::new(&result[..]).decode().unwrap();
        assert_eq!(pixels.len(), 1280 * 213 * 3);
        assert!(pixels.iter().all(|&v| v.abs_diff(80) < 3));
        let mut webp = Vec::new();
        image_webp::WebPEncoder::new(&mut webp)
            .encode(&[140; 12 * 14 * 3], 12, 14, image_webp::ColorType::Rgb8)
            .unwrap();
        let small = compress("image/webp", &webp).unwrap();
        assert!(small.starts_with(&[0xff, 0xd8, 0xff]));
        let size = imagesize::blob_size(&small).unwrap();
        assert_eq!((size.width, size.height), (12, 14));
    }

    // spec: HOST-VNDB-1
    #[test]
    fn streams_transparent_png_and_rejects_truncated_input() {
        let mut source = Vec::new();
        let mut encoder = png::Encoder::new(&mut source, 16, 1600);
        encoder.set_color(png::ColorType::Rgba);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[0; 16 * 1600 * 4])
            .unwrap();
        let result = compress("image/png", &source).unwrap();
        let size = imagesize::blob_size(&result).unwrap();
        assert_eq!((size.width, size.height), (13, 1280));
        assert!(
            jpeg_decoder::Decoder::new(&result[..])
                .decode()
                .unwrap()
                .iter()
                .all(|&v| v >= 250)
        );
        assert!(compress("image/png", &source[..source.len() / 2]).is_err());
        assert!(compress("image/jpeg", &[0xff, 0xd8, 0xff]).is_err());
    }
}
