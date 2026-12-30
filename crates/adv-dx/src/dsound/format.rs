//! Pointer-free DirectSound format values shared by the two Windows frontends.
//! Each frontend still owns descriptor reads, error ordering and buffer objects.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Extensible {
    pub valid_bits: u16,
    pub channel_mask: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Format {
    pub rate: u32,
    pub channels: u16,
    pub bits: u16,
    pub float: bool,
    pub(super) extensible: Option<Extensible>,
}
impl Default for Format {
    fn default() -> Self {
        Self {
            rate: 44100,
            channels: 2,
            bits: 16,
            float: false,
            extensible: None,
        }
    }
}
const SUBTYPE_TAIL: [u8; 12] = [0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];

/// PCM sample encodings supported by the shared software mixer.
pub fn mixable_sample(float: bool, bits: u16) -> bool {
    if float {
        bits == 32
    } else {
        matches!(bits, 8 | 16 | 24 | 32)
    }
}

/// The structural WAVEFORMATEX checks used by primary and secondary buffers.
/// A primary may preserve a nonstandard average-byte rate as described metadata.
pub fn consistent_wave_header(b: &[u8]) -> bool {
    if b.len() < 16 {
        return false;
    }
    let half = |at: usize| u32::from(u16::from_le_bytes([b[at], b[at + 1]]));
    let (channels, align, bits) = (half(2), half(12), half(14));
    bits >= 8
        && bits % 8 == 0
        && channels != 0
        && b[4..8] != [0; 4]
        && b[8..12] != [0; 4]
        && align == channels * bits / 8
}

impl Format {
    pub fn align(self) -> u32 {
        u32::from(self.channels) * u32::from(self.bits) / 8
    }
    /// Decode a classic (16-byte base) or extensible (40-byte) format,
    /// without interpreting any guest pointer or selecting any output device.
    pub fn from_wave(b: &[u8]) -> Result<Self, String> {
        if b.len() < 16 {
            return Err("short PCM format".into());
        }
        let tag = u16::from_le_bytes(b[..2].try_into().unwrap());
        let channels = u16::from_le_bytes(b[2..4].try_into().unwrap());
        let rate = u32::from_le_bytes(b[4..8].try_into().unwrap());
        let block_align = u16::from_le_bytes(b[12..14].try_into().unwrap());
        let bits = u16::from_le_bytes(b[14..16].try_into().unwrap());
        let (float, extensible) = if tag == 0xfffe {
            let ext = b.get(..40).ok_or("short extensible PCM format")?;
            let cb_size = u16::from_le_bytes(ext[16..18].try_into().unwrap());
            let valid_bits = u16::from_le_bytes(ext[18..20].try_into().unwrap());
            let channel_mask = u32::from_le_bytes(ext[20..24].try_into().unwrap());
            let sub_tag = u32::from_le_bytes(ext[24..28].try_into().unwrap());
            if cb_size < 22 || ext[28..40] != SUBTYPE_TAIL || !matches!(sub_tag, 1 | 3) {
                return Err("unsupported extensible PCM subformat".into());
            }
            if valid_bits > bits || (sub_tag == 3 && !matches!(valid_bits, 0 | 32)) {
                return Err("unsupported extensible sample width".into());
            }
            (
                sub_tag == 3,
                Some(Extensible {
                    valid_bits: if valid_bits == 0 { bits } else { valid_bits },
                    channel_mask,
                }),
            )
        } else if matches!(tag, 1 | 3) {
            (tag == 3, None)
        } else {
            return Err("unsupported PCM format".into());
        };
        let f = Self {
            rate,
            channels,
            bits,
            float,
            extensible,
        };
        if !(1..=8).contains(&f.channels)
            || !mixable_sample(f.float, f.bits)
            || !(100..=200000).contains(&f.rate)
            || u32::from(block_align) != f.align()
        {
            return Err("unsupported PCM format".into());
        }
        Ok(f)
    }
    pub fn bytes(self) -> Vec<u8> {
        let mut b = vec![0; if self.extensible.is_some() { 40 } else { 18 }];
        let tag: u16 = if self.extensible.is_some() {
            0xfffe
        } else if self.float {
            3
        } else {
            1
        };
        b[..2].copy_from_slice(&tag.to_le_bytes());
        b[2..4].copy_from_slice(&self.channels.to_le_bytes());
        b[4..8].copy_from_slice(&self.rate.to_le_bytes());
        b[8..12].copy_from_slice(&(self.rate * self.align()).to_le_bytes());
        b[12..14].copy_from_slice(&(self.align() as u16).to_le_bytes());
        b[14..16].copy_from_slice(&self.bits.to_le_bytes());
        if let Some(ext) = self.extensible {
            b[16..18].copy_from_slice(&22u16.to_le_bytes());
            b[18..20].copy_from_slice(&ext.valid_bits.to_le_bytes());
            b[20..24].copy_from_slice(&ext.channel_mask.to_le_bytes());
            b[24..28].copy_from_slice(&(if self.float { 3u32 } else { 1u32 }).to_le_bytes());
            b[28..40].copy_from_slice(&SUBTYPE_TAIL);
        }
        b
    }
}
