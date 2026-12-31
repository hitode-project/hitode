//! Uncompressed picture formats a video renderer receives, and their conversion
//! to top-down BGRA.
use super::*;

const MAX_VIDEO_DIMENSION: u32 = 8192;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Layout {
    Rgb32,
    Argb32,
    Rgb24,
    Rgb565,
    Rgb555,
    Uyvy,
    Yuy2,
    Ayuv,
    Nv12,
    P010,
    Yv12,
    I420,
}

/// Layouts named by their subtype alone. RGB layouts follow the bitmap depth.
const YUV: [(Iid, Layout); 6] = [
    (MEDIASUBTYPE_UYVY, Layout::Uyvy),
    (fourcc_type(u32::from_le_bytes(*b"YUY2")), Layout::Yuy2),
    (fourcc_type(u32::from_le_bytes(*b"AYUV")), Layout::Ayuv),
    (fourcc_type(u32::from_le_bytes(*b"NV12")), Layout::Nv12),
    (fourcc_type(u32::from_le_bytes(*b"P010")), Layout::P010),
    (fourcc_type(u32::from_le_bytes(*b"YV12")), Layout::Yv12),
];

impl Layout {
    fn yuv(subtype: Iid) -> Option<Self> {
        YUV.iter()
            .find(|&&(known, _)| known == subtype)
            .map(|&(_, layout)| layout)
    }

    fn rgb(subtype: Iid, depth: u16) -> Option<Self> {
        match depth {
            32 if subtype == MEDIASUBTYPE_ARGB32 => Some(Layout::Argb32),
            32 => Some(Layout::Rgb32),
            24 => Some(Layout::Rgb24),
            16 if subtype == MEDIASUBTYPE_RGB565 => Some(Layout::Rgb565),
            16 if subtype == MEDIASUBTYPE_RGB555 => Some(Layout::Rgb555),
            _ => None,
        }
    }

    /// Whether chroma is shared between columns and between rows.
    fn subsampled(self) -> (bool, bool) {
        match self {
            Layout::Uyvy | Layout::Yuy2 => (true, false),
            Layout::Nv12 | Layout::P010 | Layout::Yv12 | Layout::I420 => (true, true),
            _ => (false, false),
        }
    }

    /// Bytes per pixel of the first plane.
    fn bytes(self) -> usize {
        match self {
            Layout::Rgb32 | Layout::Argb32 | Layout::Ayuv => 4,
            Layout::Rgb24 => 3,
            Layout::Rgb565 | Layout::Rgb555 | Layout::Uyvy | Layout::Yuy2 | Layout::P010 => 2,
            Layout::Nv12 | Layout::Yv12 | Layout::I420 => 1,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct PixelFormat {
    layout: Layout,
    pub width: u32,
    pub height: u32,
    top_down: bool,
    matrix: Matrix,
    pub frame_100ns: i64,
}

#[cfg(feature = "gpu")]
pub(crate) fn yuv420_to_bgra(
    format: u32,
    width: u32,
    height: u32,
    src: &[u8],
) -> Result<Vec<u8>, u32> {
    let layout = match &format.to_le_bytes() {
        b"NV12" => Layout::Nv12,
        b"YV12" => Layout::Yv12,
        b"I420" | b"IYUV" => Layout::I420,
        _ => return Err(E_INVALIDARG),
    };
    let mut pixels = Vec::new();
    PixelFormat {
        layout,
        width,
        height,
        top_down: true,
        matrix: Matrix::of(layout, height, 0),
        frame_100ns: 0,
    }
    .to_bgra_into(src, &mut pixels)?;
    Ok(pixels)
}

impl PixelFormat {
    pub fn parse(mt: &MediaType) -> Option<Self> {
        if mt.major != MEDIATYPE_VIDEO || mt.sub == amovie(0xe436_eb7a) {
            return None;
        }
        let header = if mt.format_type == FORMAT_VIDEOINFO && mt.format.len() >= 88 {
            48
        } else if mt.format_type == FORMAT_VIDEOINFO2 && mt.format.len() >= 112 {
            72
        } else {
            return None;
        };
        let word = |at: usize| u32::from_le_bytes(mt.format[at..at + 4].try_into().unwrap());
        if word(header) < 40 {
            return None;
        }
        let width = u32::try_from(word(header + 4) as i32).ok()?;
        let raw_height = word(header + 8) as i32;
        let height = raw_height.unsigned_abs();
        if !(1..=MAX_VIDEO_DIMENSION).contains(&width)
            || !(1..=MAX_VIDEO_DIMENSION).contains(&height)
        {
            return None;
        }
        let depth = (word(header + 12) >> 16) as u16;
        let yuv = Layout::yuv(mt.sub);
        let layout = yuv.or_else(|| Layout::rgb(mt.sub, depth))?;
        let (columns, rows) = layout.subsampled();
        if (columns && !width.is_multiple_of(2)) || (rows && !height.is_multiple_of(2)) {
            return None;
        }
        Some(Self {
            layout,
            width,
            height,
            top_down: raw_height < 0 || yuv.is_some(),
            matrix: Matrix::of(layout, height, color_info(mt)),
            frame_100ns: i64::from_le_bytes(mt.format[40..48].try_into().unwrap()),
        })
    }

    /// Bytes between rows of the first plane. Planar rows have no padding.
    fn stride(self) -> usize {
        let row = self.width as usize * self.layout.bytes();
        match self.layout {
            Layout::Nv12 | Layout::P010 | Layout::Yv12 | Layout::I420 => row,
            _ => (row + 3) & !3,
        }
    }

    /// Bytes of a whole picture.
    pub fn image_len(self) -> usize {
        let first = self.stride() * self.height as usize;
        if self.layout.subsampled().1 {
            first / 2 * 3
        } else {
            first
        }
    }

    pub fn to_bgra_into(self, src: &[u8], dst: &mut Vec<u8>) -> Result<(), u32> {
        if src.len() < self.image_len() {
            return Err(E_INVALIDARG);
        }
        let (width, height, stride) = (self.width as usize, self.height as usize, self.stride());
        let matrix = self.matrix;
        dst.resize(width * height * 4, 0);
        for (y, out) in dst.chunks_exact_mut(width * 4).enumerate() {
            let line = if self.top_down { y } else { height - 1 - y };
            let row = &src[line * stride..][..width * self.layout.bytes()];
            let planes = &src[height * stride..];
            let out = out.as_chunks_mut::<4>().0;
            match self.layout {
                Layout::Rgb32 => {
                    for (s, d) in row.as_chunks::<4>().0.iter().zip(out) {
                        *d = [s[0], s[1], s[2], 0xff];
                    }
                }
                Layout::Argb32 => out.as_flattened_mut().copy_from_slice(row),
                Layout::Rgb24 => {
                    for (s, d) in row.as_chunks::<3>().0.iter().zip(out) {
                        *d = [s[0], s[1], s[2], 0xff];
                    }
                }
                Layout::Rgb565 | Layout::Rgb555 => {
                    let green = if self.layout == Layout::Rgb565 { 6 } else { 5 };
                    for (s, d) in row.as_chunks::<2>().0.iter().zip(out) {
                        let p = u16::from_le_bytes(*s);
                        *d = [
                            widen(p, 5),
                            widen(p >> 5, green),
                            widen(p >> (5 + green), 5),
                            0xff,
                        ];
                    }
                }
                Layout::Uyvy | Layout::Yuy2 => {
                    let (luma, chroma) = if self.layout == Layout::Uyvy {
                        (1, 0)
                    } else {
                        (0, 1)
                    };
                    let pairs = out.as_chunks_mut::<2>().0;
                    for (s, d) in row.as_chunks::<4>().0.iter().zip(pairs) {
                        let (u, v) = (s[chroma], s[chroma + 2]);
                        *d = [matrix.bgra(s[luma], u, v), matrix.bgra(s[luma + 2], u, v)];
                    }
                }
                Layout::Ayuv => {
                    for (s, d) in row.as_chunks::<4>().0.iter().zip(out) {
                        *d = matrix.bgra(s[2], s[1], s[0]);
                    }
                }
                Layout::Nv12 => {
                    let chroma = &planes[y / 2 * stride..][..width];
                    for (x, d) in out.iter_mut().enumerate() {
                        let at = x & !1;
                        *d = matrix.bgra(row[x], chroma[at], chroma[at + 1]);
                    }
                }
                Layout::P010 => {
                    // Samples are the high ten bits of each little-endian word.
                    let chroma = &planes[y / 2 * stride..][..width * 2];
                    for (x, d) in out.iter_mut().enumerate() {
                        let at = (x & !1) * 2;
                        *d = matrix.bgra(row[x * 2 + 1], chroma[at + 1], chroma[at + 3]);
                    }
                }
                Layout::Yv12 | Layout::I420 => {
                    let half = width / 2;
                    let v = &planes[y / 2 * half..][..half];
                    let u = &planes[(height / 2 + y / 2) * half..][..half];
                    let (u, v) = if self.layout == Layout::I420 {
                        (v, u)
                    } else {
                        (u, v)
                    };
                    for (x, d) in out.iter_mut().enumerate() {
                        *d = matrix.bgra(row[x], u[x / 2], v[x / 2]);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Widen the low `bits` of `value` to eight, repeating the high bits.
fn widen(value: u16, bits: u32) -> u8 {
    let value = value & ((1 << bits) - 1);
    ((value << (8 - bits)) | (value >> (2 * bits - 8))) as u8
}

/// The `DXVA_ExtendedFormat` of a VIDEOINFOHEADER2 that has color information,
/// or zero, which leaves everything unstated.
fn color_info(mt: &MediaType) -> u32 {
    const AMCONTROL_COLORINFO_PRESENT: u32 = 0x80;
    let flags = match mt.format.get(64..68) {
        Some(flags) if mt.format_type == FORMAT_VIDEOINFO2 => {
            u32::from_le_bytes(flags.try_into().unwrap())
        }
        _ => 0,
    };
    if flags & AMCONTROL_COLORINFO_PRESENT != 0 {
        flags
    } else {
        0
    }
}

/// YUV to full-range RGB, in 1/256 units.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct Matrix {
    /// The luma level of black.
    black: i32,
    luma: i32,
    red_v: i32,
    green_u: i32,
    green_v: i32,
    blue_u: i32,
}

impl Matrix {
    /// From the weights of red and blue in luma.
    fn new(red: f64, blue: f64, full_range: bool) -> Self {
        let (black, luma, chroma) = if full_range {
            (0, 256.0, 256.0)
        } else {
            (16, 256.0 * 255.0 / 219.0, 256.0 * 255.0 / 224.0)
        };
        let green = 1.0 - red - blue;
        let fixed = |value: f64| value.round() as i32;
        Self {
            black,
            luma: fixed(luma),
            red_v: fixed(2.0 * (1.0 - red) * chroma),
            green_u: fixed(-2.0 * (1.0 - blue) * blue / green * chroma),
            green_v: fixed(-2.0 * (1.0 - red) * red / green * chroma),
            blue_u: fixed(2.0 * (1.0 - blue) * chroma),
        }
    }

    /// What `info` states, a `DXVA_ExtendedFormat`. Pictures state nothing by
    /// default: high-definition ones are BT.709, but host decoders write their
    /// UYVY as BT.601 at every size.
    fn of(layout: Layout, height: u32, info: u32) -> Self {
        const FULL_RANGE: u32 = 1;
        let (red, blue) = match info >> 15 & 7 {
            1 => (0.2126, 0.0722),
            2 => (0.299, 0.114),
            3 => (0.212, 0.087),
            _ if height > 576 && layout != Layout::Uyvy => (0.2126, 0.0722),
            _ => (0.299, 0.114),
        };
        Self::new(red, blue, info >> 12 & 7 == FULL_RANGE)
    }

    fn bgra(&self, y: u8, u: u8, v: u8) -> [u8; 4] {
        let luma = self.luma * (i32::from(y) - self.black).max(0) + 128;
        let (u, v) = (i32::from(u) - 128, i32::from(v) - 128);
        let channel = |chroma: i32| ((luma + chroma) >> 8).clamp(0, 255) as u8;
        [
            channel(self.blue_u * u),
            channel(self.green_u * u + self.green_v * v),
            channel(self.red_v * v),
            0xff,
        ]
    }
}

/// Whether QueryAccept takes `mt`; a null subtype follows its bitmap depth.
pub(crate) fn accepts_input(mt: &MediaType) -> bool {
    if Layout::yuv(mt.sub).is_some() {
        return connects_input(mt);
    }
    mt.major == MEDIATYPE_VIDEO
        && matches!(mt.format_type, FORMAT_VIDEOINFO | FORMAT_VIDEOINFO2)
        && [
            GUID_NULL,
            MEDIASUBTYPE_RGB32,
            MEDIASUBTYPE_ARGB32,
            MEDIASUBTYPE_RGB24,
            MEDIASUBTYPE_RGB565,
            MEDIASUBTYPE_RGB555,
        ]
        .contains(&mt.sub)
}

pub(crate) fn connects_input(mt: &MediaType) -> bool {
    PixelFormat::parse(mt).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(subtype: &[u8; 4], width: u32, height: u32) -> PixelFormat {
        let mut mt = MediaType::video_rgb(MEDIASUBTYPE_RGB32, width, height, 333_333);
        mt.sub = fourcc_type(u32::from_le_bytes(*subtype));
        PixelFormat::parse(&mt).unwrap()
    }

    // spec: MEDIA-VIDEO-19
    #[test]
    fn yuv_layouts_convert_the_same_picture() {
        // Two rows of one red and one blue pair, in BT.601 studio range.
        const RED: [u8; 3] = [81, 90, 240];
        const BLUE: [u8; 3] = [41, 240, 110];
        let pixel = |x: usize| if x < 2 { RED } else { BLUE };
        let packed = |order: [usize; 4]| -> Vec<u8> {
            (0..2)
                .flat_map(|_| [0, 2])
                .flat_map(|x| {
                    let [y, u, v] = pixel(x);
                    order.map(|i| [y, u, y, v][i])
                })
                .collect()
        };
        let luma: Vec<u8> = (0..8).map(|i| pixel(i % 4)[0]).collect();
        let ayuv: Vec<u8> = (0..8)
            .flat_map(|i| {
                let [y, u, v] = pixel(i % 4);
                [v, u, y, 0x40]
            })
            .collect();
        let nv12 = [&luma[..], &[RED[1], RED[2], BLUE[1], BLUE[2]]].concat();
        let p010: Vec<u8> = nv12.iter().flat_map(|&b| [0, b]).collect();
        let yv12 = [&luma[..], &[RED[2], BLUE[2]], &[RED[1], BLUE[1]]].concat();
        let mut expected = Vec::new();
        format(b"YUY2", 4, 2)
            .to_bgra_into(&packed([0, 1, 2, 3]), &mut expected)
            .unwrap();
        assert!(expected[0] < 4 && expected[1] < 4 && expected[2] > 250);
        assert!(expected[8] > 250 && expected[9] < 4 && expected[10] < 4);
        for (name, source) in [
            (b"UYVY", packed([1, 0, 3, 2])),
            (b"AYUV", ayuv),
            (b"NV12", nv12),
            (b"P010", p010),
            (b"YV12", yv12),
        ] {
            let fmt = format(name, 4, 2);
            let mut bgra = Vec::new();
            fmt.to_bgra_into(&source, &mut bgra).unwrap();
            assert_eq!(bgra, expected, "{}", String::from_utf8_lossy(name));
            assert_eq!(fmt.to_bgra_into(&source[1..], &mut bgra), Err(E_INVALIDARG));
        }
    }

    // spec: MEDIA-VIDEO-19
    #[test]
    fn stated_color_information_overrides_the_defaults() {
        const PRESENT: u32 = 0x80;
        const FULL: u32 = 1 << 12;
        const BT709: u32 = 1 << 15;
        const BT601: u32 = 2 << 15;
        let color = |height: u32, flags: u32, yuv: [u8; 3]| {
            let mut mt = MediaType::video_rgb(MEDIASUBTYPE_RGB32, 2, height, 333_333);
            mt.sub = fourcc_type(u32::from_le_bytes(*b"AYUV"));
            // A VIDEOINFOHEADER2 has 24 more bytes before its bitmap header.
            mt.format.splice(48..48, [0; 24]);
            mt.format[64..68].copy_from_slice(&flags.to_le_bytes());
            mt.format_type = FORMAT_VIDEOINFO2;
            PixelFormat::parse(&mt)
                .unwrap()
                .matrix
                .bgra(yuv[0], yuv[1], yuv[2])
        };
        let gray = |level: u8| [level, level, level, 255];
        assert_eq!(color(2, 0, [16, 128, 128]), gray(0));
        assert_eq!(color(2, PRESENT | FULL, [16, 128, 128]), gray(16));
        assert_eq!(color(2, PRESENT | FULL, [255, 128, 128]), gray(255));
        // The flags count only when marked as color information.
        assert_eq!(color(2, FULL | BT709, [16, 128, 128]), gray(0));
        let red = [81, 90, 240];
        assert_eq!(color(2, PRESENT, red), color(1080, PRESENT | BT601, red));
        assert_eq!(color(1080, PRESENT, red), color(2, PRESENT | BT709, red));
        assert_ne!(color(2, 0, red), color(1080, 0, red));
    }

    // spec: MEDIA-VIDEO-19
    #[test]
    fn subsampled_layouts_require_even_sizes() {
        for (name, width, height, accepted) in [
            (b"YUY2", 3, 2, false),
            (b"YUY2", 4, 3, true),
            (b"NV12", 4, 3, false),
            (b"AYUV", 3, 3, true),
        ] {
            let mut mt = MediaType::video_rgb(MEDIASUBTYPE_RGB32, width, height, 333_333);
            mt.sub = fourcc_type(u32::from_le_bytes(*name));
            assert_eq!(accepts_input(&mt), accepted);
        }
    }
}
