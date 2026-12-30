//! Wine64 DC font selection and GDI text queries (EXEC-AMD64-61).
use super::{FrontCall, Fronts, GuestAddressSpace, HashMap, input_trace_enabled};
use crate::wine::fonts::{
    glyph_request, logical_font, pack_glyph_data, pack_glyph_metrics, pack_metrics, pack_metrics_w,
};
use adv_cpu::amd64::Access;
use adv_device::text::{
    Encoding, FontRequest, FontResourceId, GlyphFormat, Horizontal, MAX_PAINT_UNITS, Paint, Point,
    Text, TextInput, Vertical,
};
use adv_os::nls::Codec;

const STOCK_BASE: u64 = 0x400;
pub(super) const SYSTEM_FONT: u64 = STOCK_BASE + 13;
pub(super) fn stock_handle(index: u32) -> Option<u64> {
    matches!(index, 10..=14 | 16 | 17).then_some(STOCK_BASE + u64::from(index))
}
pub(super) fn is_stock(handle: u64) -> bool {
    (STOCK_BASE..=STOCK_BASE + 17).contains(&handle)
}
const GDI_ERROR: u64 = u32::MAX as u64;

pub(super) struct Fonts {
    pub(super) handles: HashMap<u64, FontRequest>,
    pub(super) raw_logfonts: HashMap<u64, [u8; 92]>,
    resources: HashMap<u64, FontResourceId>,
    text: Text,
    codepage: u32,
    calls: u64,
}

impl Default for Fonts {
    fn default() -> Self {
        let mut text = Text::default();
        // Match Wine64's ACP and registry defaults.
        text.set_ansi_encoding(Encoding::Japanese);
        text.set_language("ja-JP");
        let handles = (10..=17)
            .filter_map(|i| Some((stock_handle(i)?, crate::wine::fonts::stock_font(i))))
            .collect();
        Self {
            handles,
            raw_logfonts: HashMap::new(),
            text,
            codepage: 932,
            resources: HashMap::new(),
            calls: 0,
        }
    }
}

impl Fonts {
    pub(super) fn set_codepage(&mut self, codepage: u32) {
        self.codepage = codepage;
        let (encoding, lang) = match codepage {
            936 => (Encoding::SimplifiedChinese, "zh-CN"),
            950 => (Encoding::TraditionalChinese, "zh-TW"),
            932 => (Encoding::Japanese, "ja-JP"),
            _ => (Encoding::Latin, "en-US"),
        };
        self.text.set_ansi_encoding(encoding);
        self.text.set_language(lang);
    }
}

impl Fronts {
    pub(crate) fn set_codepage(&mut self, codepage: u32) {
        self.codepage = codepage;
        self.fonts.set_codepage(codepage);
    }

    pub(crate) fn configure_fonts(
        &mut self,
        exe: &std::path::Path,
        dist: &std::path::Path,
        prefix: &std::path::Path,
    ) {
        let installed = crate::wine::fonts::files::installed_files(
            Vec::new(),
            Some(exe),
            &prefix.join("drive_c"),
        );
        let mut text =
            std::mem::take(&mut self.fonts.text).with_windows_fonts(&dist.join("share/wine/fonts"));
        if let Ok(catalog) = text.replacement_fonts() {
            text.set_font_replacements(&catalog);
        }
        self.fonts.text = text.with_installed_fonts(&installed);
    }

    pub(crate) fn create_font(&mut self, m: &GuestAddressSpace, addr: u64) -> u64 {
        let mut raw = [0; 92];
        if m.read(addr, &mut raw).is_err() {
            return 0;
        }
        let font = logical_font(raw);
        let handle = self.handle();
        if input_trace_enabled() {
            eprintln!(
                "[win64-input] font handle={handle:#x} height={} charset={}",
                font.height, raw[23]
            );
        }
        self.fonts.handles.insert(handle, font);
        self.fonts.raw_logfonts.insert(handle, raw);
        handle
    }

    pub(crate) fn write_font_object(
        &self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        count: u32,
        buffer: u64,
    ) -> Result<Option<u64>, String> {
        let Some(font) = self.fonts.handles.get(&handle) else {
            return Ok(None);
        };
        if buffer == 0 {
            return Ok(Some(92));
        }
        let raw = self
            .fonts
            .raw_logfonts
            .get(&handle)
            .copied()
            .unwrap_or_else(|| {
                let mut buf = [0u8; 92];
                buf[0..4].copy_from_slice(&font.height.to_le_bytes());
                buf[4..8].copy_from_slice(&font.width.to_le_bytes());
                buf[16..20].copy_from_slice(&font.weight.to_le_bytes());
                buf[20] = u8::from(font.italic);
                buf[23] = 1;
                for (i, unit) in font.face.encode_utf16().take(31).enumerate() {
                    buf[28 + i * 2..30 + i * 2].copy_from_slice(&unit.to_le_bytes());
                }
                buf
            });
        let n = (count as usize).min(raw.len());
        if n > 0 {
            memory
                .write(buffer, &raw[..n])
                .map_err(|error| format!("{error:?}"))?;
        }
        Ok(Some(n as u64))
    }

    pub(super) fn dialog_font(&self, handle: u64) -> Option<adv_device::ui::DialogFont> {
        let font = self.fonts.handles.get(&handle)?;
        Some(adv_device::ui::DialogFont {
            face: font.face.clone(),
            height: font.height,
            weight: font.weight,
            italic: font.italic,
            charset: self
                .fonts
                .raw_logfonts
                .get(&handle)
                .map_or(1, |raw| raw[23]),
        })
    }

    pub(crate) fn get_text_extent_ex_w(&mut self, m: &mut GuestAddressSpace, a: &[u64; 8]) -> u64 {
        let Some(dc) = self.dcs.get(&a[0]) else {
            return 0;
        };
        let Some(font) = self.fonts.handles.get(&dc.selected_font) else {
            return 0;
        };
        let count = a[2] as i32;
        if count < 0 || a[6] == 0 {
            return 0;
        }
        let Some(units) = read_run(m, a[1], count as u64, 65535) else {
            return 0;
        };
        let text = &mut self.fonts.text;
        let Ok(total) = text.extent(font, TextInput::Unicode(&units)) else {
            return 0;
        };
        let max_ext = a[3] as i32;
        let nfit_ptr = a[4];
        let dxs_ptr = a[5];
        if nfit_ptr != 0 || dxs_ptr != 0 {
            let mut fit = 0i32;
            for i in 0..units.len() {
                let w = text
                    .extent(font, TextInput::Unicode(&units[..=i]))
                    .map_or(0, |s| s.width);
                if dxs_ptr != 0 && m.write(dxs_ptr + i as u64 * 4, &w.to_le_bytes()).is_err() {
                    return 0;
                }
                if nfit_ptr != 0 && w <= max_ext {
                    fit = (i + 1) as i32;
                }
            }
            if nfit_ptr != 0 && m.write(nfit_ptr, &fit.to_le_bytes()).is_err() {
                return 0;
            }
        }
        if m.write(
            a[6],
            &[total.width.to_le_bytes(), total.height.to_le_bytes()].concat(),
        )
        .is_err()
        {
            return 0;
        }
        1
    }

    pub(crate) fn select_font(&mut self, dc: u64, font: u64) -> u64 {
        if !self.fonts.handles.contains_key(&font) {
            return 0;
        }
        self.dcs
            .get_mut(&dc)
            .map_or(0, |dc| std::mem::replace(&mut dc.selected_font, font))
    }

    pub(super) fn font_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> u64 {
        let result = self.try_font_call(call, m, a).unwrap_or(match call {
            FrontCall::GdiSetTextColor
            | FrontCall::GdiSetBkColor
            | FrontCall::GdiGetGlyphOutlineA
            | FrontCall::GdiGetGlyphOutlineW => GDI_ERROR,
            _ => 0,
        });
        if input_trace_enabled() {
            self.fonts.calls += 1;
            let n = self.fonts.calls;
            if n <= 16 || n.is_power_of_two() {
                eprintln!("[win64-input] font_call n={n} api={call:?} result={result:#x}");
            }
        }
        result
    }

    fn try_font_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Option<u64> {
        use FrontCall::*;
        if call == GdiAddFontMemResourceEx {
            let len = a[1] as u32 as usize;
            if len == 0 || len > 128 * 1024 * 1024 {
                return None;
            }
            m.check(a[3], 4, Access::Write).ok()?;
            m.check(a[0], len, Access::Read).ok()?;
            let mut bytes = vec![0; len];
            m.read(a[0], &mut bytes).ok()?;
            let (id, count) = self.fonts.text.add_resource(&bytes).ok()?;
            let handle = self.handle();
            self.fonts.resources.insert(handle, id);
            m.write(a[3], &count.to_le_bytes()).ok()?;
            return Some(handle);
        }
        if call == GdiRemoveFontMemResourceEx {
            let id = *self.fonts.resources.get(&a[0])?;
            if !self.fonts.text.remove_resource(id).ok()? {
                return None;
            }
            self.fonts.resources.remove(&a[0]);
            return Some(1);
        }
        let dc = self.dcs.get_mut(&a[0])?;
        let font = self.fonts.handles.get(&dc.selected_font)?;
        let text = &mut self.fonts.text;
        match call {
            GdiGetTextMetricsA => {
                let metrics = text.metrics(font).ok()?;
                m.write(a[1], &pack_metrics(&metrics)).ok()?;
            }
            GdiGetTextMetricsW => {
                let (metrics, chars) = text.unicode_metrics(font).ok()?;
                m.write(a[1], &pack_metrics_w(&metrics, chars)).ok()?;
            }
            GdiSetTextColor => {
                return Some(std::mem::replace(&mut dc.text_color, a[1] as u32).into());
            }
            GdiSetBkColor => {
                return Some(std::mem::replace(&mut dc.background_color, a[1] as u32).into());
            }
            GdiSetBkMode if matches!(a[1] as u32, 1 | 2) => {
                return Some(std::mem::replace(&mut dc.background_mode, a[1] as u32).into());
            }
            GdiTextOutW => {
                let units = read_run(m, a[3], a[4], MAX_PAINT_UNITS)?;
                let rgb = |color: u32| {
                    let [r, g, b, _] = color.to_le_bytes();
                    [r, g, b]
                };
                let paint = Paint {
                    input: TextInput::Unicode(&units),
                    origin: Point {
                        x: a[1] as i32,
                        y: a[2] as i32,
                    },
                    horizontal: Horizontal::Left,
                    vertical: Vertical::Top,
                    foreground: rgb(dc.text_color),
                    background: rgb(dc.background_color),
                    opaque_background: dc.background_mode == 2,
                    clip: None,
                    fill: None,
                };
                self.store
                    .draw_text(dc.surface, &mut super::guest_memory(m), text, font, paint)
                    .ok()?;
            }
            GdiGetTextExtentPoint32W => {
                let units = read_run(m, a[1], a[2], 65535)?;
                let size = text.extent(font, TextInput::Unicode(&units)).ok()?;
                m.write(
                    a[3],
                    &[size.width.to_le_bytes(), size.height.to_le_bytes()].concat(),
                )
                .ok()?;
            }
            GdiGetGlyphOutlineA | GdiGetGlyphOutlineW => {
                let mut matrix = [0; 16];
                m.read(a[6], &mut matrix).ok()?;
                let request = glyph_request(
                    font,
                    a[1] as u32,
                    a[2] as u32,
                    matrix,
                    (call == GdiGetGlyphOutlineA).then(|| Codec::new(self.fonts.codepage)),
                )?;
                let glyph = text.glyph(font, request).ok()?;
                m.check(a[3], 20, Access::Write).ok()?;
                if a[5] != 0 && a[4] as u32 != 0 && request.format != GlyphFormat::Metrics {
                    if glyph.required_bytes == 0 || (a[4] as u32) < glyph.required_bytes {
                        return None;
                    }
                    let data = pack_glyph_data(&glyph.data);
                    if data.len() != glyph.required_bytes as usize {
                        return None;
                    }
                    m.check(a[5], data.len(), Access::Write).ok()?;
                    m.write(a[5], &data).ok()?;
                }
                m.write(a[3], &pack_glyph_metrics(glyph.metrics)).ok()?;
                return Some(glyph.required_bytes.into());
            }
            _ => return None,
        }
        Some(1)
    }
}

fn read_run(m: &GuestAddressSpace, ptr: u64, count: u64, limit: usize) -> Option<Vec<u16>> {
    let len = count as u32 as usize;
    if len > limit {
        return None;
    }
    let mut bytes = vec![0; len * 2];
    m.read(ptr, &mut bytes).ok()?;
    Some(
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::super::tests::{args, fronts};
    use super::*;
    use FrontCall::*;

    // spec: EXEC-AMD64-61
    #[test]
    fn selected_font_produces_matching_ansi_and_wide_bitmaps() {
        let (mut m, mut f) = fronts();
        let dc = f
            .dispatch(GdiCreateCompatibleDc, &mut m, &args(&[]))
            .unwrap();
        let base = 0x1_0000_0000;
        m.write(base, &(-26i32).to_le_bytes()).unwrap();
        m.write(base + 23, &[128]).unwrap();
        let font = f.create_font(&m, base);
        let old = f
            .dispatch(GdiSelectObject, &mut m, &args(&[dc, font]))
            .unwrap();
        assert_eq!(old, SYSTEM_FONT);
        let mat = base + 128;
        m.write(mat, &65536i32.to_le_bytes()).unwrap();
        m.write(mat + 12, &65536i32.to_le_bytes()).unwrap();
        let mut a = args(&[dc, 65, 6, base + 160, 0, 0, mat]);
        let size = f.font_call(GdiGetGlyphOutlineW, &mut m, &a);
        assert!((2..4096).contains(&size));
        a[4] = size - 1;
        a[5] = base + 256;
        m.write(a[3], &[0xaa; 20]).unwrap();
        assert_eq!(f.font_call(GdiGetGlyphOutlineA, &mut m, &a), GDI_ERROR);
        let mut metrics = [0; 20];
        m.read(a[3], &mut metrics).unwrap();
        assert_eq!(metrics, [0xaa; 20]);
        a[4] = size;
        assert_eq!(f.font_call(GdiGetGlyphOutlineA, &mut m, &a), size);
        let mut data = vec![0; size as usize];
        m.read(a[5], &mut data).unwrap();
        assert!(data.iter().any(|&v| v > 0));
        assert_eq!(
            crate::wine::fonts::packed_character(Codec::new(932), Encoding::Japanese, 0x82a0),
            adv_device::text::Character::Unicode('あ' as u32)
        );
        assert_eq!(f.select_font(dc, old), font);
        assert_eq!(
            f.dispatch(GdiDeleteObject, &mut m, &args(&[font])).unwrap(),
            1
        );
        assert_eq!(f.select_font(dc, font), 0);
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn text_out_w_paints_the_selected_bitmap_with_dc_colors() {
        let (mut m, mut f) = fronts();
        let dc = f
            .dispatch(GdiCreateCompatibleDc, &mut m, &args(&[]))
            .unwrap();
        let bmp = f.create_bitmap(&mut m, 80, 48).unwrap();
        f.dispatch(GdiSelectObject, &mut m, &args(&[dc, bmp]))
            .unwrap();
        let addr = 0x1_0000_0000;
        m.write(addr, &(-22i32).to_le_bytes()).unwrap();
        let font = f.create_font(&m, addr);
        f.select_font(dc, font);
        m.write(addr, &[65, 0]).unwrap();
        assert_eq!(f.font_call(GdiSetTextColor, &mut m, &args(&[dc, 255])), 0);
        assert_eq!(f.font_call(GdiSetBkMode, &mut m, &args(&[dc, 1])), 2);
        assert_eq!(
            f.font_call(GdiTextOutW, &mut m, &args(&[dc, 4, 3, addr, 1])),
            1
        );
        let surface = &f.store[f.dibs[&bmp]];
        let mut pixels = vec![0; 80 * 48 * 4];
        m.read(surface.pixels, &mut pixels).unwrap();
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[2] > 0 && px[1] == 0 && px[0] == 0)
        );
    }
}
