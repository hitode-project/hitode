//! Native GDI queries use Wine's selected LOGFONTW and the session's Text.
use super::super::text_records;
use super::*;
use adv_abi::guest::GuestPtr64;
use adv_cpu::amd64::Access;
use adv_device::surface::{PixelFormat, Rect};
use adv_machine::amd64::{Machine64, SparseMemory};
use adv_nt::process::amd64::Process64;

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Enumerate,
    Output,
    Metrics,
    Extent,
    Glyphs,
    Outline,
    Face,
}

impl Kind {
    pub(crate) const EXPORTS: [(&'static [u8], Self); 7] = [
        (b"NtGdiEnumFonts", Self::Enumerate),
        (b"NtGdiExtTextOutW", Self::Output),
        (b"NtGdiGetTextMetricsW", Self::Metrics),
        (b"NtGdiGetTextExtentExW", Self::Extent),
        (b"NtGdiGetGlyphIndicesW", Self::Glyphs),
        (b"NtGdiGetGlyphOutline", Self::Outline),
        (b"NtGdiGetTextFaceW", Self::Face),
    ];

    pub(crate) fn result(
        self,
        ext: &mut adv_machine::Ext,
        m: &mut Machine64,
        process: &mut Process64,
        a: &[u64; 8],
        logfont: u64,
    ) -> u32 {
        self.query(ext, m, process, a, logfont).unwrap_or(
            if matches!(self, Self::Glyphs | Self::Outline) {
                GDI_ERROR
            } else {
                0
            },
        )
    }

    fn query(
        self,
        ext: &mut adv_machine::Ext,
        m: &mut Machine64,
        process: &mut Process64,
        a: &[u64; 8],
        logfont: u64,
    ) -> Option<u32> {
        let mem = &mut m.vm.memory;
        let mut raw = [0; 92];
        if m.state.regs[0] != 92 {
            return None;
        }
        mem.read(logfont, &mut raw).ok()?;
        resource::sync(ext.get_mut::<Fonts>());
        let request = request_for_logfont_ext(ext, raw);
        match self {
            Self::Enumerate => enumerate(ext, mem, process, a),
            Self::Output => unreachable!("text output runs on the original syscall frame"),
            Self::Outline => {
                let mut matrix = [0; 16];
                mem.read(a[6], &mut matrix).ok()?;
                let format = a[2] as u32;
                let query = glyph_request(Character::Unicode(a[1] as u32), format, matrix)?;
                let glyph = ext.get_mut::<Fonts>().text.glyph(&request, query).ok()?;
                let capacity = a[4] as u32;
                let fetch = a[5] != 0 && capacity != 0 && format & 0x7f != 0;
                if fetch {
                    if glyph.required_bytes == 0 || capacity < glyph.required_bytes {
                        return None;
                    }
                    mem.check(
                        a[5],
                        glyph.required_bytes as usize,
                        adv_cpu::amd64::Access::Write,
                    )
                    .ok()?;
                }
                process
                    .write_guest(mem, a[3], &pack_glyph_metrics(glyph.metrics))
                    .ok()?;
                if fetch {
                    process
                        .write_guest(mem, a[5], &pack_glyph_data(&glyph.data))
                        .ok()?;
                }
                Some(glyph.required_bytes)
            }
            Self::Metrics => {
                let (metrics, characters) =
                    ext.get_mut::<Fonts>().text.unicode_metrics(&request).ok()?;
                process
                    .write_guest(mem, a[1], &wide_metrics(&metrics, characters))
                    .ok()?;
                Some(1)
            }
            Self::Face => {
                let font = ext.get_mut::<Fonts>().text.logical_font(&request).ok()?;
                let mut units: Vec<_> = font
                    .face
                    .encode_utf16()
                    .chain([0])
                    .map(u16::to_le_bytes)
                    .collect();
                if a[2] != 0 {
                    units.truncate(a[1] as u32 as usize);
                    *units.last_mut()? = [0; 2];
                    process.write_guest(mem, a[2], units.as_flattened()).ok()?;
                }
                Some(units.len() as u32)
            }
            Self::Extent | Self::Glyphs => {
                let count = usize::try_from(a[2] as i32).ok()?;
                mem.check(a[1], 2 * count, adv_cpu::amd64::Access::Read)
                    .ok()?;
                let mut bytes = vec![0; 2 * count];
                mem.read(a[1], &mut bytes).ok()?;
                let units: Vec<_> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_le_bytes)
                    .collect();
                if matches!(self, Self::Glyphs) {
                    let missing = if a[4] & 1 == 0 { 0 } else { 0xffff };
                    let indices = ext
                        .get_mut::<Fonts>()
                        .text
                        .glyph_indices(&request, &units, missing)
                        .ok()?;
                    let bytes: Vec<_> = indices.into_iter().map(u16::to_le_bytes).collect();
                    process.write_guest(mem, a[3], bytes.as_flattened()).ok()?;
                    return Some(count as u32);
                }
                let indices = a[7] as u32 != 0;
                // NtGdiGetDCObject validated the handle. Wine 11's native
                // GDI entry contains the DC and its client DC_ATTR pointer.
                let pointer = |at| {
                    let mut bytes = [0; 8];
                    mem.read(at, &mut bytes).ok()?;
                    Some(u64::from_le_bytes(bytes))
                };
                let int = |at| {
                    let mut bytes = [0; 4];
                    mem.read(at, &mut bytes).ok()?;
                    Some(i32::from_le_bytes(bytes))
                };
                let table = pointer(process.peb.0 + 0xf8)?;
                let entry = table.checked_add((a[0] & 0xffff) * 24)?;
                let dc = pointer(entry)?;
                let attr = pointer(entry.checked_add(16)?)?;
                let extra = int(attr.checked_add(0x40)?)?;
                let justify = int(dc.checked_add(0x128)?)?;
                let rem = int(dc.checked_add(0x12c)?)?;
                let (dx, width) =
                    driver::positions_ext(ext, &request, &units, indices, extra, justify, rem)
                        .ok()?;
                let height = if units.is_empty() {
                    0
                } else {
                    ext.get_mut::<Fonts>().text.metrics(&request).ok()?.height
                };
                if a[4] != 0 {
                    let mut fit = dx.iter().take_while(|&&x| x <= a[3] as i32).count();
                    if !indices && text::splits_pair(&units, fit) {
                        fit -= 1;
                    }
                    process
                        .write_guest(mem, a[4], &(fit as u32).to_le_bytes())
                        .ok()?;
                }
                if a[5] != 0 {
                    let bytes: Vec<_> = dx.into_iter().map(i32::to_le_bytes).collect();
                    process.write_guest(mem, a[5], bytes.as_flattened()).ok()?;
                }
                process
                    .write_guest(
                        mem,
                        a[6],
                        [width, height].map(i32::to_le_bytes).as_flattened(),
                    )
                    .ok()?;
                Some(1)
            }
        }
    }
}

// Wine's gdi32 owns the callbacks and retries with a larger buffer when
// NtGdiEnumFonts reports more records than fit in its initial stack array.
fn enumerate(
    ext: &adv_machine::Ext,
    mem: &mut adv_machine::amd64::SparseMemory,
    process: &mut Process64,
    a: &[u64; 8],
) -> Option<u32> {
    const RECORD: usize = 4 + 348 + 100; // type, ENUMLOGFONTEXW, NEWTEXTMETRICEXW
    let mut name = [[0; 2]; 32];
    let units = name.get_mut(..a[3] as u32 as usize)?;
    if !units.is_empty() {
        mem.read(a[4], units.as_flattened_mut()).ok()?;
    }
    let face = String::from_utf16(
        &units
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect::<Vec<_>>(),
    )
    .ok()?;
    let mode = text::FontEnumeration::FamiliesEx(decode_encoding(a[5] as u8));
    let fonts = ext
        .get::<Fonts>()
        .text
        .enumeration_snapshot((!face.is_empty()).then_some(face.as_str()), mode)
        .ok()?;
    let mut size = [0; 4];
    mem.read(a[6], &mut size).ok()?;
    let needed = u32::try_from(fonts.len() * RECORD).ok()?;
    process.write_guest(mem, a[6], &needed.to_le_bytes()).ok()?;
    if a[7] == 0 {
        return Some(1);
    }
    if u32::from_le_bytes(size) < needed {
        return Some(0);
    }
    let mut records = vec![[0; RECORD]; fonts.len()];
    for (font, record) in fonts.iter().zip(&mut records) {
        let packed = enumeration::pack_ext(ext, font, true, mode);
        record[..4].copy_from_slice(&4u32.to_le_bytes()); // TRUETYPE_FONTTYPE
        record[4..288].copy_from_slice(&packed[..284]);
        // gdi32 localizes elfScript from its string table using this index.
        let script = font.font.encoding.codepage_bit().unwrap_or(32) as u16;
        record[288..290].copy_from_slice(&script.to_le_bytes());
        record[352..].copy_from_slice(&packed[352..452]);
    }
    process
        .write_guest(mem, a[7], records.as_flattened())
        .ok()?;
    Some(1)
}

pub(crate) enum Output {
    Painted(bool),
    Observe(Box<PendingLine>),
}

pub(crate) struct PendingLine {
    line: paint::Line,
    request: FontRequest,
    thread: u32,
    hdc: u32,
}

impl PendingLine {
    pub(crate) fn record(&self, ext: &mut adv_machine::Ext) {
        if text_records::lines(ext).is_some() {
            self.line
                .record(ext, self.thread, self.hdc, &self.request, None);
        }
    }
}

// Read Wine 11's selected objects on the original syscall frame. Until the
// first guest write, None leaves every argument in place for win32u.
pub(crate) fn output(
    ext: &mut adv_machine::Ext,
    mem: &mut SparseMemory,
    process: &mut Process64,
    a: &[u64; 8],
    thread: u32,
) -> Option<Output> {
    let hdc = a[0] as u32;
    let count = a[6] as u32 as usize;
    let flags = a[3] as u32;
    // ETO_OPAQUE, CLIPPED, GLYPH_INDEX, IGNORELANGUAGE and PDY.
    const SUPPORTED: u32 = 2 | 4 | 0x10 | 0x1000 | 0x2000;
    if count == 0 || count > text::MAX_PAINT_UNITS || flags & !SUPPORTED != 0 {
        return None;
    }
    let memory = match hdc & 0x7f0000 {
        0x410000 => true, // NTGDI_OBJ_MEMDC
        0x010000 if text_records::lines(ext).is_some() => false,
        _ => return None,
    };
    let ptr = |at| GuestPtr64::<u64>::new(at).read(mem).ok();
    let int = |at| GuestPtr64::<u32>::new(at).read(mem).ok();
    let table = ptr(process.peb.0 + 0xf8)?;
    let object = |handle: u32, kind: u8| {
        let entry = table.checked_add(u64::from(handle & 0xffff) * 24)?;
        let tag = int(entry.checked_add(12)?)?;
        if tag as u16 != (handle >> 16) as u16 || (tag >> 16) as u8 != kind {
            return None;
        }
        ptr(entry)
    };
    let dc = object(hdc, 1)?;
    let attr = ptr(dc.checked_add(0x48)?)?;
    let align = int(attr.checked_add(0x30)?)?;
    // Disabled or busy DCs, RTL layout and path drivers need Wine's dispatch.
    if int(attr + 4)? != 0 || int(dc + 0x3c)? != 0 || int(attr + 0x2c)? != 0 || align & 0x100 != 0 {
        return None;
    }
    const GDI_PRIORITY_DIB_DRV: u32 = 300;
    let driver = ptr(ptr(dc + 0x30)?)?;
    let priority = int(driver.checked_add(2 * u64::from(layout::funcs::priority))?)?;
    let matrix = GuestPtr64::<[f32; 6]>::new(dc.checked_add(0x148)?)
        .read(mem)
        .ok()?;
    let dib = if memory {
        // Only a plain DIB driver with no bounds tracking, DC clip, meta or
        // visible region. ETO_CLIPPED is handled separately by the compositor.
        let plain = priority == GDI_PRIORITY_DIB_DRV
            && int(dc + 0x60)? & 1 == 0
            && GuestPtr64::<[u64; 4]>::new(dc + 0xd0).read(mem).ok()? == [0; 4]
            && matrix == [1., 0., 0., 1., 0., 0.];
        if plain {
            let bitmap = object(int(dc + 0x108)?, 9)?;
            Dib::read(mem, bitmap.checked_add(16)?)
        } else {
            None
        }
    } else {
        None
    };
    if dib.is_none() && text_records::lines(ext).is_none() {
        return None;
    }
    let font = object(int(dc + 0x100)?, 10)?;
    let mut logfont = [0; 92];
    mem.read(font.checked_add(16)?, &mut logfont).ok()?;
    let mut raw = vec![[0; 2]; count];
    mem.read(a[5], raw.as_flattened_mut()).ok()?;
    let units: Vec<_> = raw.into_iter().map(u16::from_le_bytes).collect();
    let rectangle = if a[4] != 0 && flags & 6 != 0 {
        Some(GuestPtr64::<[i32; 4]>::new(a[4]).read(mem).ok()?)
    } else {
        None
    };
    let extra = int(attr.checked_add(0x40)?)? as i32;
    let (dx, spacing) = if a[7] == 0 {
        (
            None,
            [extra, int(dc + 0x128)? as i32, int(dc + 0x12c)? as i32],
        )
    } else {
        let stride = if flags & 0x2000 != 0 { 2 } else { 1 };
        let mut steps = vec![[0; 4]; count * stride];
        mem.read(a[7], steps.as_flattened_mut()).ok()?;
        let mut dx: Vec<_> = steps.into_iter().map(i32::from_le_bytes).collect();
        if extra != 0 {
            for x in dx.iter_mut().step_by(stride) {
                *x = x.checked_add(extra)?;
            }
        }
        (Some(dx), [0; 3])
    };
    let origin = if align & 1 != 0 {
        GuestPtr64::<[i32; 2]>::new(attr + 0x1c).read(mem).ok()?
    } else {
        [a[1] as i32, a[2] as i32]
    };
    let color = |at| {
        let [r, g, b, tag] = int(attr + at)?.to_le_bytes();
        (tag != 1 || !memory).then_some([r, g, b])
    };
    let output = paint::Output {
        matrix: paint::Matrix(matrix.map(f64::from)),
        origin,
        align,
        flags,
        rectangle,
        foreground: color(0x18)?,
        background: color(0x0c)?,
        opaque: align >> 16 == 2,
        monochrome: dib.as_ref().is_some_and(|d| d.format.indexed()),
        spacing,
    };
    resource::sync(ext.get_mut::<Fonts>());
    let mut request = request_for_logfont_ext(ext, logfont);
    if int(attr + 0x24)? != 2 {
        request.glyph_angle = request.baseline_angle;
    }
    let line = paint::prepare(
        ext,
        &mut request,
        &units,
        dx.as_deref(),
        output,
        dib.is_some(),
    )
    .ok()?;
    let pending = PendingLine {
        line,
        request,
        thread,
        hdc,
    };
    let Some(dib) = dib else {
        return Some(Output::Observe(Box::new(pending)));
    };
    let pos = attr + 0x1c;
    if pending.line.next.is_some() {
        mem.check(pos, 8, Access::Write).ok()?;
    }
    let mut bytes = vec![0; dib.pitch as usize * dib.bounds.h as usize];
    let at = |row: usize| {
        let index = if dib.bottom_up {
            dib.bounds.h as usize - 1 - row
        } else {
            row
        };
        dib.bits + index as u64 * u64::from(dib.pitch)
    };
    for (row, out) in bytes.chunks_mut(dib.pitch as usize).enumerate() {
        mem.read(at(row), out).ok()?;
    }
    let pixels = text::Pixels {
        bounds: dib.bounds,
        pitch: dib.pitch,
        format: dib.format,
        bytes: &mut bytes,
    };
    pending.line.paint(pixels, &dib.palette);
    // Never replay the call after starting to publish pixels.
    for (row, data) in bytes.chunks(dib.pitch as usize).enumerate() {
        if process.write_guest(mem, at(row), data).is_err() {
            return Some(Output::Painted(false));
        }
    }
    if let Some(next) = pending.line.next
        && process
            .write_guest(mem, pos, next.map(i32::to_le_bytes).as_flattened())
            .is_err()
    {
        return Some(Output::Painted(false));
    }
    pending.record(ext);
    Some(Output::Painted(true))
}

struct Dib {
    bounds: Rect,
    pitch: u32,
    bits: u64,
    bottom_up: bool,
    format: PixelFormat,
    palette: Vec<[u8; 3]>,
}

impl Dib {
    // Wine 11 BITMAPOBJ.dib (DIBSECTION) keeps the sign of biHeight.
    fn read(mem: &SparseMemory, dib: u64) -> Option<Self> {
        let ptr = |at| GuestPtr64::<u64>::new(at).read(mem).ok();
        let int = |at| GuestPtr64::<u32>::new(at).read(mem).ok();
        let colors = dib.checked_add(0x70)?;
        if int(dib + 32)? == 0 {
            return None; // device-dependent bitmap
        }
        let w = int(dib + 4)?;
        let h = int(dib + 8)?;
        let bpp = int(dib + 16)? >> 16;
        let bits = ptr(dib + 24)?;
        let bottom_up = int(dib + 40)? as i32 > 0;
        // BI_RGB or a BI_BITFIELDS layout the compositor can write exactly.
        let format = match (bpp, int(dib + 48)?) {
            (32, 0) => PixelFormat::Bgra32,
            (24, 0) => PixelFormat::Bgr24,
            (16, 0) => PixelFormat::Rgb555,
            (8, 0) => PixelFormat::Indexed8,
            (4, 0) => PixelFormat::Indexed4,
            (1, 0) => PixelFormat::Indexed1,
            (16 | 32, 3) => {
                let masks = (int(dib + 72)?, int(dib + 76)?, int(dib + 80)?);
                [
                    PixelFormat::Rgb555,
                    PixelFormat::Rgb565,
                    PixelFormat::Bgra32,
                ]
                .into_iter()
                .find(|f| f.bits() == bpp && f.masks() == masks)?
            }
            _ => return None,
        };
        let pitch = int(dib + 12)?;
        if w == 0 || h == 0 || pitch < w.checked_mul(bpp)?.div_ceil(8) {
            return None;
        }
        let length = pitch.checked_mul(h)? as usize;
        if length > 32 * 1024 * 1024 {
            return None;
        }
        mem.check(bits, length, Access::Write).ok()?;
        let palette = if format.indexed() {
            let count = int(dib + 64)? as usize;
            if count == 0 || count > format.colors() {
                return None;
            }
            let mut table = vec![[0; 4]; count];
            mem.read(ptr(colors)?, table.as_flattened_mut()).ok()?;
            table.into_iter().map(|[b, g, r, _]| [r, g, b]).collect()
        } else {
            Vec::new()
        };
        Some(Self {
            bounds: Rect { x: 0, y: 0, w, h },
            pitch,
            bits,
            bottom_up,
            format,
            palette,
        })
    }
}
