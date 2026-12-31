//! Native GDI queries use Wine's selected LOGFONTW and the session's Text.
use super::*;
use adv_machine::amd64::Machine64;
use adv_nt::process::amd64::Process64;

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Metrics,
    Extent,
    Glyphs,
    Face,
}

impl Kind {
    pub(crate) const EXPORTS: [(&'static [u8], Self); 4] = [
        (b"NtGdiGetTextMetricsW", Self::Metrics),
        (b"NtGdiGetTextExtentExW", Self::Extent),
        (b"NtGdiGetGlyphIndicesW", Self::Glyphs),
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
        self.query(env, m, process, a, logfont)
            .unwrap_or(if matches!(self, Self::Glyphs) {
                GDI_ERROR
            } else {
                0
            })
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
