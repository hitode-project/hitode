//! Pure Ogg/Vorbis parsing and packet decoding. The caller owns I/O and scheduling.
//! No guest addresses, callback pointers, Windows structures, handles or API flags.
use ogg as _;
use std::collections::VecDeque;
use symphonia::core::audio::{AudioBufferRef, Signal};
use symphonia::core::codecs::{CODEC_TYPE_VORBIS, CodecParameters, Decoder, DecoderOptions};
use symphonia::core::formats::Packet as AudioPacket;

const OGG_CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut r = (i as u32) << 24;
        let mut j = 0;
        while j < 8 {
            if r & 0x8000_0000 != 0 {
                r = (r << 1) ^ 0x04c1_1db7;
            } else {
                r <<= 1;
            }
            j += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
};

fn ogg_crc_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc = (crc << 8) ^ OGG_CRC_TABLE[((crc >> 24) as u8 ^ b) as usize];
    }
    crc
}

fn verify_page_crc(page: &[u8]) -> bool {
    if page.len() < 27 {
        return false;
    }
    let expected = u32::from_le_bytes(page[22..26].try_into().unwrap());
    let mut crc = ogg_crc_update(0, &page[..22]);
    crc = ogg_crc_update(crc, &[0; 4]);
    crc = ogg_crc_update(crc, &page[26..]);
    crc == expected
}

/// An assembled Ogg packet.
#[derive(Debug, Clone)]
pub struct Packet {
    pub data: Vec<u8>,
    serial: u32,
    absgp: u64,
    eos: bool,
}
impl Packet {
    pub fn stream_serial(&self) -> u32 {
        self.serial
    }
    pub fn absgp_page(&self) -> u64 {
        self.absgp
    }
    pub fn last_in_stream(&self) -> bool {
        self.eos
    }
}

/// Summary of a CRC-verified Ogg page located in a raw byte buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScannedPage {
    pub offset: usize,
    pub len: usize,
    pub serial: u32,
    pub granule: u64,
    pub flags: u8,
    /// True when at least one complete packet both starts and ends on this page
    /// (allowing sample-exact Vorbis decoder priming at `granule`).
    pub has_local_packet: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    NotVorbis,
    BadHeader,
    BadLink,
    UnexpectedSampleFormat,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteOrder {
    Little,
    Big,
}
#[derive(Clone, Copy, Debug)]
pub struct PcmFormat {
    pub bytes_per_sample: u8,
    pub byte_order: ByteOrder,
    pub signed: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Comments {
    pub vendor: Vec<u8>,
    pub values: Vec<Vec<u8>>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub channels: usize,
    pub sample_rate: u32,
    pub serial: u32,
}
pub enum Next {
    Packet(Packet),
    More,
    Eof,
    Error(DecodeError),
}

pub struct Stream {
    raw: Vec<u8>,
    raw_at: usize,
    source_pos: u64,
    data_offset: u64,
    eof: bool,
    packets: VecDeque<Packet>,
    continued_buf: Vec<u8>,
    has_continued: bool,
    seen_stream: Option<u32>,
    headers: Vec<Vec<u8>>,
    serial: u32,
    channels: usize,
    rate: u32,
    decoder: Option<Box<dyn Decoder>>,
    pcm: Vec<f32>,
    pcm_at: usize,
    output: Vec<u8>,
    decoded_frames: u64,
    pcm_offset: u64,
    total: Option<u64>,
    end: Option<u64>,
}
impl Stream {
    pub fn new(initial: Vec<u8>) -> Self {
        Self {
            source_pos: initial.len() as u64,
            raw: initial,
            raw_at: 0,
            data_offset: 0,
            eof: false,
            packets: VecDeque::new(),
            continued_buf: Vec::new(),
            has_continued: false,
            seen_stream: None,
            headers: Vec::new(),
            serial: 0,
            channels: 0,
            rate: 0,
            decoder: None,
            pcm: Vec::new(),
            pcm_at: 0,
            output: Vec::new(),
            decoded_frames: 0,
            pcm_offset: 0,
            total: None,
            end: None,
        }
    }
    pub fn format(&self) -> Format {
        Format {
            channels: self.channels,
            sample_rate: self.rate,
            serial: self.serial,
        }
    }
    pub fn header_count(&self) -> usize {
        self.headers.len()
    }
    pub fn identification_header(&self) -> Option<&[u8]> {
        self.headers.first().map(Vec::as_slice)
    }
    pub fn raw_position(&self) -> u64 {
        self.source_pos
            .saturating_sub((self.raw.len() - self.raw_at) as u64)
    }
    pub fn data_position(&self) -> u64 {
        self.data_offset
    }
    pub fn pcm_position(&self) -> u64 {
        self.pcm_offset
    }
    pub fn decoded_frames(&self) -> u64 {
        self.decoded_frames
    }
    pub fn total_frames(&self) -> Option<u64> {
        self.total
    }
    pub fn source_length(&self) -> Option<u64> {
        self.end
    }
    pub fn set_source_position(&mut self, position: u64) {
        self.source_pos = position;
    }
    pub fn set_totals(&mut self, frames: u64, bytes: u64) {
        self.total = Some(frames);
        self.end = Some(bytes);
    }
    pub fn set_source_length(&mut self, bytes: u64) {
        self.end = Some(bytes);
    }
    pub fn has_pcm(&self) -> bool {
        self.pcm_at < self.pcm.len()
    }
    pub fn next_packet(&mut self) -> Next {
        next_packet(self)
    }
    pub fn accept_header(&mut self, packet: Packet) -> Result<(), DecodeError> {
        header(self, packet)
    }
    pub fn validate_header(&self, packet: &Packet) -> Result<(), DecodeError> {
        let expected = *[1, 3, 5]
            .get(self.headers.len())
            .ok_or(DecodeError::BadHeader)?;
        if packet.data.len() < 7 || packet.data[0] != expected || &packet.data[1..7] != b"vorbis" {
            return Err(DecodeError::BadHeader);
        }
        if self.headers.is_empty() {
            if packet.data.len() != 30
                || packet.data[7..11] != [0; 4]
                || packet.data[11] == 0
                || packet.data[11] > 8
                || packet.data[12..16] == [0; 4]
            {
                return Err(DecodeError::BadHeader);
            }
        } else if packet.stream_serial() != self.serial {
            return Err(DecodeError::BadHeader);
        }
        Ok(())
    }
    pub fn decode_packet(&mut self, packet: Packet) -> Result<(), DecodeError> {
        decode(self, packet)
    }
    pub fn compact_input(&mut self) {
        if self.raw_at == 0 {
            return;
        }
        if self.raw_at == self.raw.len() {
            self.raw.clear();
            self.raw_at = 0;
        } else if self.raw_at >= 32 * 1024 || self.raw_at * 2 >= self.raw.len() {
            let remaining = self.raw.len() - self.raw_at;
            self.raw.copy_within(self.raw_at.., 0);
            self.raw.truncate(remaining);
            self.raw_at = 0;
        }
    }
    pub fn feed(&mut self, bytes: Vec<u8>) {
        self.feed_slice(&bytes);
    }
    pub fn feed_slice(&mut self, bytes: &[u8]) {
        self.eof = bytes.is_empty();
        self.source_pos += bytes.len() as u64;
        self.raw.extend_from_slice(bytes);
    }
    pub fn peek_pcm(&self, maximum_bytes: usize, format: PcmFormat) -> Vec<u8> {
        let samples = self.pcm_count(maximum_bytes, format);
        pcm_bytes(&self.pcm[self.pcm_at..self.pcm_at + samples], format)
    }
    /// Prepare PCM in stream-owned scratch storage without consuming samples.
    /// Publication failures can retry the same samples and position.
    pub fn prepare_pcm(&mut self, maximum_bytes: usize, format: PcmFormat) -> &[u8] {
        let samples = self.pcm_count(maximum_bytes, format);
        pcm_bytes_into(
            &self.pcm[self.pcm_at..self.pcm_at + samples],
            format,
            &mut self.output,
        );
        &self.output
    }
    fn pcm_count(&self, maximum_bytes: usize, format: PcmFormat) -> usize {
        assert!(matches!(format.bytes_per_sample, 1 | 2));
        if self.channels == 0 {
            return 0;
        }
        (maximum_bytes / usize::from(format.bytes_per_sample) / self.channels * self.channels)
            .min(self.pcm.len() - self.pcm_at)
    }
    pub fn consume_samples(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        assert!(count <= self.pcm.len() - self.pcm_at && count.is_multiple_of(self.channels));
        self.pcm_at += count;
        self.pcm_offset += (count / self.channels) as u64;
    }
    pub fn skip_to(&mut self, target: u64) -> bool {
        if self.channels == 0 {
            return target == self.pcm_offset;
        }
        let frames = ((self.pcm.len() - self.pcm_at) / self.channels) as u64;
        let skip = target.saturating_sub(self.pcm_offset).min(frames);
        self.consume_samples(skip as usize * self.channels);
        self.pcm_offset == target
    }
    /// Position the stream at the end of a CRC-verified Ogg page belonging to
    /// this logical bitstream, priming the Vorbis MDCT overlap buffer from the
    /// page's last completed local packet so subsequent decoding is sample-exact
    /// starting at `page.granule`.
    pub fn seek_to_page(&mut self, page_offset: u64, page_bytes: &[u8]) -> Result<(), DecodeError> {
        if self.headers.len() != 3 {
            return Err(DecodeError::BadHeader);
        }
        let Some(page) = parse_page_at(page_bytes) else {
            return Err(DecodeError::BadLink);
        };
        if page.len != page_bytes.len()
            || page.serial != self.serial
            || page.granule == u64::MAX
            || !page.has_local_packet
            || (page.flags & 2 != 0)
        {
            return Err(DecodeError::BadLink);
        }
        let segments = usize::from(page_bytes[26]);
        let lacing = &page_bytes[27..27 + segments];
        let body = &page_bytes[27 + segments..page.len];
        let mut body_pos = 0usize;
        let mut pkt_start = 0usize;
        let mut skip_continued = page.flags & 1 != 0;
        let mut last_packet: Option<&[u8]> = None;
        for &seg in lacing {
            body_pos += usize::from(seg);
            if seg < 255 {
                if skip_continued {
                    skip_continued = false;
                } else {
                    last_packet = Some(&body[pkt_start..body_pos]);
                }
                pkt_start = body_pos;
            }
        }
        let Some(last_pkt) = last_packet else {
            return Err(DecodeError::BadLink);
        };
        let trailing = if lacing.last() == Some(&255) {
            Some(&body[pkt_start..body_pos])
        } else {
            None
        };
        if self.decoder.is_none() {
            let mut params = CodecParameters::new();
            params.for_codec(CODEC_TYPE_VORBIS).with_extra_data(
                [self.headers[0].as_slice(), self.headers[2].as_slice()]
                    .concat()
                    .into_boxed_slice(),
            );
            self.decoder = Some(
                symphonia::default::get_codecs()
                    .make(&params, &DecoderOptions::default())
                    .map_err(|_| DecodeError::BadHeader)?,
            );
        }
        let decoder = self.decoder.as_mut().unwrap();
        decoder.reset();
        // Prime Vorbis MDCT overlap-add state with the last completed packet on
        // this page (first packet after reset yields 0 frames and fills overlap).
        let prime = AudioPacket::new_from_slice(0, page.granule, 0, last_pkt);
        decoder.decode(&prime).map_err(|_| DecodeError::BadLink)?;

        self.raw.clear();
        self.raw_at = 0;
        self.source_pos = page_offset + page.len as u64;
        self.eof = false;
        self.packets.clear();
        self.continued_buf.clear();
        if let Some(fragment) = trailing {
            self.continued_buf.extend_from_slice(fragment);
            self.has_continued = true;
        } else {
            self.has_continued = false;
        }
        self.seen_stream = Some(self.serial);
        self.pcm.clear();
        self.pcm_at = 0;
        self.output.clear();
        self.decoded_frames = page.granule;
        self.pcm_offset = page.granule;
        if page.flags & 4 != 0 {
            self.total = Some(page.granule);
        }
        Ok(())
    }
    pub fn reset(&mut self) {
        self.raw.clear();
        self.raw_at = 0;
        self.source_pos = 0;
        self.eof = false;
        self.packets.clear();
        self.continued_buf.clear();
        self.has_continued = false;
        self.seen_stream = None;
        self.decoder = None;
        self.pcm.clear();
        self.pcm_at = 0;
        self.output.clear();
        self.decoded_frames = 0;
        self.pcm_offset = 0;
        self.headers.clear();
    }
}

pub fn pcm_bytes(samples: &[f32], format: PcmFormat) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * usize::from(format.bytes_per_sample));
    pcm_bytes_into(samples, format, &mut bytes);
    bytes
}

fn pcm_bytes_into(samples: &[f32], format: PcmFormat, bytes: &mut Vec<u8>) {
    assert!(matches!(format.bytes_per_sample, 1 | 2));
    bytes.clear();
    bytes.reserve(samples.len() * usize::from(format.bytes_per_sample));
    for &sample in samples {
        if format.bytes_per_sample == 1 {
            let value = (sample * 128.0).round().clamp(-128.0, 127.0) as i32;
            bytes.push((value + if format.signed { 0 } else { 128 }) as u8);
        } else {
            let signed = (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i32;
            let value = (signed + if format.signed { 0 } else { 32768 }) as u16;
            bytes.extend_from_slice(&match format.byte_order {
                ByteOrder::Little => value.to_le_bytes(),
                ByteOrder::Big => value.to_be_bytes(),
            });
        }
    }
}

fn parse_page_at(bytes: &[u8]) -> Option<ScannedPage> {
    if bytes.len() < 27 || &bytes[0..4] != b"OggS" || bytes[4] != 0 {
        return None;
    }
    let flags = bytes[5];
    let granule = u64::from_le_bytes(bytes[6..14].try_into().unwrap());
    let serial = u32::from_le_bytes(bytes[14..18].try_into().unwrap());
    let segments = usize::from(bytes[26]);
    if bytes.len() < 27 + segments {
        return None;
    }
    let lacing = &bytes[27..27 + segments];
    let mut body_len = 0usize;
    let mut completed = 0usize;
    for &seg in lacing {
        body_len += usize::from(seg);
        if seg < 255 {
            completed += 1;
        }
    }
    let len = 27 + segments + body_len;
    if bytes.len() < len || !verify_page_crc(&bytes[..len]) {
        return None;
    }
    let continued = flags & 1 != 0;
    let has_local_packet = if continued {
        completed >= 2
    } else {
        completed >= 1
    };
    Some(ScannedPage {
        offset: 0,
        len,
        serial,
        granule,
        flags,
        has_local_packet,
    })
}

/// Find the first CRC-verified Ogg page starting at or after offset 0 in `bytes`.
pub fn scan_page(bytes: &[u8]) -> Option<ScannedPage> {
    let mut at = 0usize;
    while at + 27 <= bytes.len() {
        let rel = bytes[at..].windows(4).position(|w| w == b"OggS")?;
        at += rel;
        if at + 27 > bytes.len() {
            return None;
        }
        if let Some(mut page) = parse_page_at(&bytes[at..]) {
            page.offset = at;
            return Some(page);
        }
        at += 1;
    }
    None
}

fn next_packet(s: &mut Stream) -> Next {
    loop {
        if let Some(packet) = s.packets.pop_front() {
            return Next::Packet(packet);
        }
        let bytes = &s.raw[s.raw_at..];
        if bytes.len() < 27 {
            return if s.eof && bytes.is_empty() {
                Next::Eof
            } else if s.eof {
                Next::Error(DecodeError::BadLink)
            } else {
                Next::More
            };
        }
        if &bytes[0..4] != b"OggS" || bytes[4] != 0 {
            return Next::Error(if s.headers.is_empty() {
                DecodeError::NotVorbis
            } else {
                DecodeError::BadLink
            });
        }
        let segments = usize::from(bytes[26]);
        if bytes.len() < 27 + segments {
            return if s.eof {
                Next::Error(DecodeError::BadLink)
            } else {
                Next::More
            };
        }
        let lacing = &bytes[27..27 + segments];
        let mut body_len = 0usize;
        let mut completed_count = 0usize;
        for &seg in lacing {
            body_len += usize::from(seg);
            if seg < 255 {
                completed_count += 1;
            }
        }
        let page_length = 27 + segments + body_len;
        if bytes.len() < page_length {
            return if s.eof {
                Next::Error(DecodeError::BadLink)
            } else {
                Next::More
            };
        }
        let page = &bytes[..page_length];
        if !verify_page_crc(page) {
            return Next::Error(DecodeError::BadLink);
        }
        let flags = page[5];
        let continued = flags & 1 != 0;
        let bos = flags & 2 != 0;
        let eos = flags & 4 != 0;
        let granule = u64::from_le_bytes(page[6..14].try_into().unwrap());
        let serial = u32::from_le_bytes(page[14..18].try_into().unwrap());
        match s.seen_stream {
            None => {
                if continued {
                    return Next::Error(DecodeError::BadLink);
                }
                s.seen_stream = Some(serial);
            }
            Some(expected_serial) => {
                if serial != expected_serial {
                    return Next::Error(if s.headers.len() < 3 {
                        DecodeError::BadHeader
                    } else {
                        DecodeError::BadLink
                    });
                }
                if bos || continued != s.has_continued {
                    return Next::Error(DecodeError::BadLink);
                }
            }
        }
        let body = &page[27 + segments..page_length];
        let mut body_pos = 0usize;
        let mut pkt_start = 0usize;
        let mut emitted = 0usize;
        for &seg in &page[27..27 + segments] {
            body_pos += usize::from(seg);
            if seg < 255 {
                let slice = &body[pkt_start..body_pos];
                let data = if s.has_continued {
                    s.continued_buf.extend_from_slice(slice);
                    s.has_continued = false;
                    std::mem::take(&mut s.continued_buf)
                } else {
                    slice.to_vec()
                };
                emitted += 1;
                s.packets.push_back(Packet {
                    data,
                    serial,
                    absgp: granule,
                    eos: eos && emitted == completed_count,
                });
                pkt_start = body_pos;
            }
        }
        if page[27..27 + segments].last() == Some(&255) {
            s.continued_buf
                .extend_from_slice(&body[pkt_start..body_pos]);
            s.has_continued = true;
        }
        s.raw_at += page_length;
    }
}

fn header(s: &mut Stream, p: Packet) -> Result<(), DecodeError> {
    s.validate_header(&p)?;
    let expected = [1, 3, 5][s.headers.len()];
    if s.headers.is_empty() {
        s.serial = p.stream_serial();
        s.channels = usize::from(p.data[11]);
        s.rate = u32::from_le_bytes(p.data[12..16].try_into().unwrap());
    }
    if expected == 3 {
        parse_comments(&p.data)?;
    }
    s.headers.push(p.data);
    if s.headers.len() == 3 {
        s.data_offset = s.source_pos.saturating_sub((s.raw.len() - s.raw_at) as u64);
        let mut params = CodecParameters::new();
        params.for_codec(CODEC_TYPE_VORBIS).with_extra_data(
            [s.headers[0].as_slice(), s.headers[2].as_slice()]
                .concat()
                .into_boxed_slice(),
        );
        // Validate codec setup at open, but do not decode any audio packets.
        s.decoder = Some(
            symphonia::default::get_codecs()
                .make(&params, &DecoderOptions::default())
                .map_err(|_| DecodeError::BadHeader)?,
        );
    }
    Ok(())
}

fn decode(s: &mut Stream, p: Packet) -> Result<(), DecodeError> {
    if s.headers.len() != 3 {
        return Err(DecodeError::BadHeader);
    }
    if p.stream_serial() != s.serial {
        return Err(DecodeError::BadLink);
    }
    if s.decoder.is_none() {
        let mut params = CodecParameters::new();
        params.for_codec(CODEC_TYPE_VORBIS).with_extra_data(
            [s.headers[0].as_slice(), s.headers[2].as_slice()]
                .concat()
                .into_boxed_slice(),
        );
        s.decoder = Some(
            symphonia::default::get_codecs()
                .make(&params, &DecoderOptions::default())
                .map_err(|_| DecodeError::BadHeader)?,
        );
    }
    let eos = p.last_in_stream();
    let granule = p.absgp_page();
    let packet =
        AudioPacket::new_from_boxed_slice(0, s.decoded_frames, 0, p.data.into_boxed_slice());
    let decoded = s
        .decoder
        .as_mut()
        .unwrap()
        .decode(&packet)
        .map_err(|_| DecodeError::BadLink)?;
    let AudioBufferRef::F32(decoded) = decoded else {
        return Err(DecodeError::UnexpectedSampleFormat);
    };
    let frames = if eos && granule != u64::MAX {
        decoded
            .frames()
            .min(granule.saturating_sub(s.decoded_frames) as usize)
    } else {
        decoded.frames()
    };
    s.pcm.clear();
    s.pcm_at = 0;
    for frame in 0..frames {
        for channel in 0..s.channels {
            let mapped = match s.channels {
                3 => [0, 2, 1][channel],
                5 => [0, 2, 1, 3, 4][channel],
                6 => [0, 2, 1, 4, 5, 3][channel],
                7 => [0, 2, 1, 5, 6, 4, 3][channel],
                8 => [0, 2, 1, 6, 7, 4, 5, 3][channel],
                _ => channel,
            };
            s.pcm.push(decoded.chan(mapped)[frame]);
        }
    }
    s.decoded_frames += frames as u64;
    if eos && granule != u64::MAX {
        s.total = Some(granule);
    }
    Ok(())
}

pub fn parse_comments(data: &[u8]) -> Result<Comments, DecodeError> {
    if !data.starts_with(b"\x03vorbis") {
        return Err(DecodeError::BadHeader);
    }
    let mut at = 7usize;
    let read_length = |at: &mut usize| -> Result<usize, DecodeError> {
        let end = at.checked_add(4).ok_or(DecodeError::BadHeader)?;
        let value = u32::from_le_bytes(
            data.get(*at..end)
                .ok_or(DecodeError::BadHeader)?
                .try_into()
                .unwrap(),
        ) as usize;
        *at = end;
        Ok(value)
    };
    let vendor_len = read_length(&mut at)?;
    let vendor = data
        .get(at..at.checked_add(vendor_len).ok_or(DecodeError::BadHeader)?)
        .ok_or(DecodeError::BadHeader)?;
    at += vendor_len;
    let count = read_length(&mut at)?;
    if count > data.len() / 4 {
        return Err(DecodeError::BadHeader);
    }
    let mut comments = Vec::with_capacity(count);
    for _ in 0..count {
        let len = read_length(&mut at)?;
        comments.push(
            data.get(at..at.checked_add(len).ok_or(DecodeError::BadHeader)?)
                .ok_or(DecodeError::BadHeader)?,
        );
        at += len;
    }
    if data.get(at).is_none_or(|b| b & 1 == 0) {
        return Err(DecodeError::BadHeader);
    }
    Ok(Comments {
        vendor: vendor.to_vec(),
        values: comments.into_iter().map(<[u8]>::to_vec).collect(),
    })
}

pub fn tail_total(bytes: &[u8], serial: u32) -> Option<u64> {
    let mut at = 0usize;
    let mut total = None;
    while let Some(page) = scan_page(&bytes[at..]) {
        if page.flags & 4 != 0 && page.serial == serial {
            total = Some(page.granule);
        }
        at += page.offset + page.len;
    }
    total.filter(|&frames| frames != u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONO: &[u8] = include_bytes!("../../adv-runtime/tests/data/tone-mono.ogg");
    const STEREO: &[u8] = include_bytes!("../../adv-runtime/tests/data/tone-stereo.ogg");

    fn decode_all_linear(input: &[u8]) -> (Format, Vec<u8>) {
        let mut stream = Stream::new(input.to_vec());
        stream.feed_slice(&[]);
        for _ in 0..3 {
            let Next::Packet(p) = stream.next_packet() else {
                panic!("missing header");
            };
            stream.accept_header(p).unwrap();
        }
        let format = stream.format();
        let pcm_fmt = PcmFormat {
            bytes_per_sample: 2,
            byte_order: ByteOrder::Little,
            signed: true,
        };
        let mut out = Vec::new();
        loop {
            match stream.next_packet() {
                Next::Packet(p) => {
                    stream.decode_packet(p).unwrap();
                    let bytes = stream.prepare_pcm(usize::MAX, pcm_fmt).to_vec();
                    stream.consume_samples(bytes.len() / 2);
                    out.extend_from_slice(&bytes);
                }
                Next::Eof => break,
                Next::More => panic!("unexpected More on full buffer"),
                Next::Error(e) => panic!("decode error: {e:?}"),
            }
        }
        (format, out)
    }

    // spec: DEV-AUDIO-3
    #[test]
    fn seek_to_page_matches_linear_decode_sample_for_sample() {
        let pcm_fmt = PcmFormat {
            bytes_per_sample: 2,
            byte_order: ByteOrder::Little,
            signed: true,
        };
        for input in [MONO, STEREO] {
            let (fmt, reference) = decode_all_linear(input);
            let mut stream = Stream::new(input.to_vec());
            stream.feed_slice(&[]);
            for _ in 0..3 {
                let Next::Packet(p) = stream.next_packet() else {
                    panic!("missing header");
                };
                stream.accept_header(p).unwrap();
            }
            let data_offset = stream.data_position() as usize;
            let mut pages = Vec::new();
            let mut at = data_offset;
            while let Some(page) = scan_page(&input[at..]) {
                let abs = at + page.offset;
                if page.serial == fmt.serial && page.granule > 0 && page.has_local_packet {
                    pages.push((abs, page));
                }
                at = abs + page.len;
            }
            assert!(
                !pages.is_empty(),
                "fixture must contain seekable audio pages"
            );
            for &(abs, page) in &pages {
                let page_bytes = &input[abs..abs + page.len];
                stream.seek_to_page(abs as u64, page_bytes).unwrap();
                assert_eq!(stream.pcm_position(), page.granule);
                // Feed the remaining bytes after the sync page and decode to EOF.
                stream.feed_slice(&input[abs + page.len..]);
                stream.feed_slice(&[]);
                let mut tail = Vec::new();
                loop {
                    match stream.next_packet() {
                        Next::Packet(p) => {
                            stream.decode_packet(p).unwrap();
                            let bytes = stream.prepare_pcm(usize::MAX, pcm_fmt).to_vec();
                            stream.consume_samples(bytes.len() / 2);
                            tail.extend_from_slice(&bytes);
                        }
                        Next::Eof => break,
                        Next::More => panic!("unexpected More"),
                        Next::Error(e) => panic!("decode error after seek: {e:?}"),
                    }
                }
                let expected_start = page.granule as usize * fmt.channels * 2;
                assert_eq!(
                    tail,
                    &reference[expected_start..],
                    "sample mismatch seeking to page granule={} channels={}",
                    page.granule,
                    fmt.channels
                );
            }
            // Corrupt CRC must be rejected by seek_to_page.
            let (abs, page) = pages[0];
            let mut bad = input[abs..abs + page.len].to_vec();
            *bad.last_mut().unwrap() ^= 0xff;
            assert_eq!(
                stream.seek_to_page(abs as u64, &bad),
                Err(DecodeError::BadLink)
            );
        }
    }
}
