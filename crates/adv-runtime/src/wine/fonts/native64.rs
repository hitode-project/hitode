//! Native GDI queries use Wine's selected LOGFONTW and the session's Text.
use super::*;
use adv_machine::amd64::Machine64;
use adv_nt::process::amd64::Process64;

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Enumerate,
    Metrics,
    Extent,
    Glyphs,
    Outline,
    Face,
}

impl Kind {
    pub(crate) const EXPORTS: [(&'static [u8], Self); 6] = [
        (b"NtGdiEnumFonts", Self::Enumerate),
        (b"NtGdiGetTextMetricsW", Self::Metrics),
        (b"NtGdiGetTextExtentExW", Self::Extent),
        (b"NtGdiGetGlyphIndicesW", Self::Glyphs),
        (b"NtGdiGetGlyphOutline", Self::Outline),
        (b"NtGdiGetTextFaceW", Self::Face),
    ];

    pub(crate) fn result(
        self,
        env: &mut Env<'_>,
        m: &mut Machine64,
        process: &mut Process64,
        a: &[u64; 8],
        logfont: u64,
    ) -> u32 {
        self.query(env, m, process, a, logfont).unwrap_or(
            if matches!(self, Self::Glyphs | Self::Outline) {
                GDI_ERROR
            } else {
                0
            },
        )
    }

    fn query(
        self,
        env: &mut Env<'_>,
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
        resource::sync(env.ext.get_mut::<Fonts>());
        let request = request_for_logfont(env, raw);
        match self {
            Self::Enumerate => enumerate(env, mem, process, a),
            Self::Outline => {
                let mut matrix = [0; 16];
                mem.read(a[6], &mut matrix).ok()?;
                let format = a[2] as u32;
                let query = glyph_request(Character::Unicode(a[1] as u32), format, matrix)?;
                let glyph = env
                    .ext
                    .get_mut::<Fonts>()
                    .text
                    .glyph(&request, query)
                    .ok()?;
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
                let (metrics, characters) = env
                    .ext
                    .get_mut::<Fonts>()
                    .text
                    .unicode_metrics(&request)
                    .ok()?;
                process
                    .write_guest(mem, a[1], &wide_metrics(&metrics, characters))
                    .ok()?;
                Some(1)
            }
            Self::Face => {
                let font = env
                    .ext
                    .get_mut::<Fonts>()
                    .text
                    .logical_font(&request)
                    .ok()?;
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
                    let indices = env
                        .ext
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
                    driver::positions(env, &request, &units, indices, extra, justify, rem).ok()?;
                let height = if units.is_empty() {
                    0
                } else {
                    env.ext
                        .get_mut::<Fonts>()
                        .text
                        .metrics(&request)
                        .ok()?
                        .height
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
    env: &Env<'_>,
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
    let fonts = env
        .ext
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
        let packed = enumeration::pack(env, font, true, mode);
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
