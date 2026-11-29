//! Content evidence for text extraction (WINE-UNIX-8): the pixels of each
//! glyph the host composed into guest memory, kept as templates, and found
//! again byte for byte where a host move reads guest memory.
//!
//! A glyph's template is the bytes of its bitmap rectangle as composed,
//! with whatever lay beneath it. Memory holding those bytes shows that
//! glyph to any reader, whoever wrote them there. An image two codes
//! share shows no one glyph, and one with no two differing pixels side by
//! side cannot be told from a fill; neither is ever found. A search looks
//! for a short strip of differing pixels from each template, then compares
//! the whole rectangle. A region read again with the same bytes and the
//! same templates is not searched again.
use super::evidence::{self, Evidence, Read};
use super::{Code, DrawnLine, FoundGlyph, Plane, Store};
use std::collections::HashMap;

/// The work template searches did, as counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Matching {
    /// Regions searched.
    pub searches: u64,
    /// Regions not searched because their bytes and the templates were
    /// the same as at their last search.
    pub unchanged: u64,
    /// Bytes read for searches and for the checks that skipped them.
    pub bytes: u64,
    /// Strips found, each of which had its whole rectangle compared.
    pub candidates: u64,
    /// Rectangles equal to a template.
    pub matches: u64,
    /// Of those, the ones whose image two codes share.
    pub ambiguous: u64,
}

/// The widest strip a search looks for, in pixels.
const STRIP: i32 = 4;
/// Images kept; past this, the least recently used half is forgotten.
const IMAGES: usize = 8192;
/// Places each image is remembered from.
const OCCURRENCES: usize = 16;
/// Regions whose last search is remembered.
const REGIONS: usize = 256;
/// The most bytes one search reads.
const LIMIT: usize = 64 << 20;

/// A template's pixels: their depth, width and height, and hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Image {
    bpp: u32,
    size: [i32; 2],
    hash: u64,
}

struct Template {
    /// `None` once two codes share the image.
    code: Option<Code>,
    /// Where the strip starts in the image, and its width in pixels.
    strip: [i32; 2],
    width: i32,
    key: u64,
    occurrences: Vec<Occurrence>,
    used: u64,
}

/// A drawn glyph whose image a template is.
#[derive(Clone, Copy)]
struct Occurrence {
    line: u64,
    index: usize,
    /// The image's top-left corner from its line's first glyph origin.
    offset: [i32; 2],
}

/// A drawn line's cells from its first glyph origin, with each code and
/// whether it is blank.
struct Shape(Vec<(Code, [i32; 4], bool)>);

/// One line's glyphs a search found, ready for a [`super::FoundLine`].
pub(super) struct Found {
    pub line: u64,
    pub length: usize,
    pub at: [i32; 2],
    pub glyphs: Vec<FoundGlyph>,
}

#[derive(Default)]
pub(super) struct Templates {
    templates: HashMap<Image, Template>,
    /// Each strip's images by depth, strip width and strip key.
    strips: HashMap<(u32, i32, u64), Vec<Image>>,
    /// For each depth and strip width, a set of strip key bits that only
    /// strips of some template can hit.
    filters: HashMap<(u32, i32), Vec<u64>>,
    lines: HashMap<u64, Shape>,
    /// Each region's bytes and the template generation at its last search.
    regions: HashMap<(Plane, [i32; 4]), (u64, u64)>,
    generation: u64,
    clock: u64,
    pub(super) matching: Matching,
}

impl Templates {
    pub(super) fn is_empty(&self) -> bool {
        self.templates.is_empty()
    }

    /// Keep a template of each glyph `line` composed into `plane`.
    pub(super) fn learn(&mut self, line: &DrawnLine, plane: Plane, read: Read<'_>) {
        let Some(depth) = depth(plane) else {
            return;
        };
        let Some(first) = line.glyphs.first() else {
            return;
        };
        let anchor = first.origin;
        let cells = evidence::cells_of(line);
        self.clock += 1;
        let mut learned = false;
        for (index, (glyph, &(rect, blank))) in line.glyphs.iter().zip(&cells).enumerate() {
            let cut = line.clip.is_some_and(|clip| !within(rect, clip));
            if blank || cut || !within(rect, [0, 0, plane.size[0], plane.size[1]]) {
                continue;
            }
            let Some(pixels) = pixels(plane, rect, read) else {
                continue;
            };
            let size = [rect[2] - rect[0], rect[3] - rect[1]];
            let image = Image {
                bpp: plane.bpp,
                size,
                hash: hash_rows(&pixels, size[0] as usize * depth, size, depth),
            };
            let occurrence = Occurrence {
                line: line.sequence,
                index,
                offset: [rect[0] - anchor[0], rect[1] - anchor[1]],
            };
            if let Some(template) = self.templates.get_mut(&image) {
                if template.code != Some(glyph.code) {
                    template.code = None;
                }
                if template.occurrences.len() == OCCURRENCES {
                    template.occurrences.remove(0);
                }
                template.occurrences.push(occurrence);
                template.used = self.clock;
                learned = true;
                continue;
            }
            let Some((strip, width)) = strip(&pixels, size, depth) else {
                continue;
            };
            let at = (strip[1] * size[0] + strip[0]) as usize * depth;
            let key = key(&pixels[at..at + width as usize * depth]);
            self.templates.insert(
                image,
                Template {
                    code: Some(glyph.code),
                    strip,
                    width,
                    key,
                    occurrences: vec![occurrence],
                    used: self.clock,
                },
            );
            self.index(image, width, key);
            learned = true;
        }
        if learned {
            let shape = cells
                .iter()
                .zip(&line.glyphs)
                .map(|(&(rect, blank), glyph)| {
                    let [x, y] = anchor;
                    (
                        glyph.code,
                        [rect[0] - x, rect[1] - y, rect[2] - x, rect[3] - y],
                        blank,
                    )
                })
                .collect();
            self.lines.insert(line.sequence, Shape(shape));
            self.generation += 1;
            if self.templates.len() > IMAGES {
                self.forget();
            }
        }
    }

    /// The glyphs `rect` of memory `store` holds byte for byte, by line,
    /// except those `held` already shows there.
    pub(super) fn find(
        &mut self,
        store: Store,
        rect: [i32; 4],
        read: Read<'_>,
        held: &Evidence,
    ) -> Vec<Found> {
        let Store::Memory(plane) = store else {
            return Vec::new();
        };
        let Some(depth) = depth(plane) else {
            return Vec::new();
        };
        let rect = [
            rect[0].max(0),
            rect[1].max(0),
            rect[2].min(plane.size[0]),
            rect[3].min(plane.size[1]),
        ];
        let size = [rect[2] - rect[0], rect[3] - rect[1]];
        if self.templates.is_empty()
            || size[0] <= 0
            || size[1] <= 0
            || size[0] as usize * size[1] as usize * depth > LIMIT
        {
            return Vec::new();
        }
        let Some(pixels) = pixels(plane, rect, read) else {
            return Vec::new();
        };
        self.matching.bytes += pixels.len() as u64;
        let content = (fast_hash(&pixels), self.generation);
        if self.regions.get(&(plane, rect)) == Some(&content) {
            self.matching.unchanged += 1;
            return Vec::new();
        }
        if self.regions.len() == REGIONS {
            self.regions.clear();
        }
        self.regions.insert((plane, rect), content);
        self.matching.searches += 1;
        self.clock += 1;
        let pitch = size[0] as usize * depth;
        let mut matched: Vec<(Image, [i32; 2])> = Vec::new();
        for (&(bpp, width), filter) in &self.filters {
            if bpp != plane.bpp || width > size[0] {
                continue;
            }
            let span = width as usize * depth;
            for y in 0..size[1] {
                let row = &pixels[y as usize * pitch..][..pitch];
                for x in 0..=size[0] - width {
                    let key = key(&row[x as usize * depth..][..span]);
                    if filter[(key >> 58) as usize] & (1 << ((key >> 52) & 63)) == 0 {
                        continue;
                    }
                    let Some(images) = self.strips.get(&(bpp, width, key)) else {
                        continue;
                    };
                    for image in images {
                        let template = &self.templates[image];
                        let corner = [x - template.strip[0], y - template.strip[1]];
                        if corner[0] < 0
                            || corner[1] < 0
                            || corner[0] + image.size[0] > size[0]
                            || corner[1] + image.size[1] > size[1]
                        {
                            continue;
                        }
                        self.matching.candidates += 1;
                        let at = corner[1] as usize * pitch + corner[0] as usize * depth;
                        if hash_rows(&pixels[at..], pitch, image.size, depth) == image.hash {
                            matched.push((*image, [rect[0] + corner[0], rect[1] + corner[1]]));
                        }
                    }
                }
            }
        }
        self.matching.matches += matched.len() as u64;
        // Each match is a glyph of some line it was drawn in; the line whose
        // glyphs agree on one place for it most is the one shown.
        let mut kept = Vec::new();
        for (image, corner) in matched {
            let template = self.templates.get_mut(&image).expect("matched");
            let Some(code) = template.code else {
                self.matching.ambiguous += 1;
                continue;
            };
            let cell = [
                corner[0],
                corner[1],
                corner[0] + image.size[0],
                corner[1] + image.size[1],
            ];
            if held.has(store, cell, code) {
                continue;
            }
            template.used = self.clock;
            kept.push((image, corner, code, cell));
        }
        let place = |occurrence: &Occurrence, corner: [i32; 2]| {
            let at = [
                corner[0] - occurrence.offset[0],
                corner[1] - occurrence.offset[1],
            ];
            (occurrence.line, at)
        };
        let mut votes: HashMap<(u64, [i32; 2]), usize> = HashMap::new();
        for (image, corner, _, _) in &kept {
            for occurrence in &self.templates[image].occurrences {
                *votes.entry(place(occurrence, *corner)).or_default() += 1;
            }
        }
        let mut lines: HashMap<(u64, [i32; 2]), Vec<FoundGlyph>> = HashMap::new();
        for (image, corner, code, cell) in kept {
            let occurrences = &self.templates[&image].occurrences;
            let Some(best) = occurrences.iter().max_by_key(|occurrence| {
                let place = place(occurrence, corner);
                (votes[&place], place.0)
            }) else {
                continue;
            };
            let glyphs = lines.entry(place(best, corner)).or_default();
            if glyphs.iter().all(|glyph| glyph.index != best.index) {
                glyphs.push(FoundGlyph {
                    index: best.index,
                    code,
                    rect: cell,
                    blank: false,
                });
            }
        }
        let mut found: Vec<Found> = lines
            .into_iter()
            .filter_map(|((line, at), mut glyphs)| {
                let Shape(shape) = self.lines.get(&line)?;
                // Blanks between found glyphs keep the line's spacing.
                let first = glyphs.iter().map(|glyph| glyph.index).min()?;
                let last = glyphs.iter().map(|glyph| glyph.index).max()?;
                for (index, &(code, rect, blank)) in shape.iter().enumerate() {
                    if blank && first < index && index < last {
                        let rect = [
                            rect[0] + at[0],
                            rect[1] + at[1],
                            rect[2] + at[0],
                            rect[3] + at[1],
                        ];
                        glyphs.push(FoundGlyph {
                            index,
                            code,
                            rect,
                            blank,
                        });
                    }
                }
                glyphs.sort_by_key(|glyph| glyph.index);
                Some(Found {
                    line,
                    length: shape.len(),
                    at,
                    glyphs,
                })
            })
            .collect();
        found.sort_by_key(|found| (found.at[1], found.at[0], found.line));
        found
    }

    fn index(&mut self, image: Image, width: i32, key: u64) {
        self.strips
            .entry((image.bpp, width, key))
            .or_default()
            .push(image);
        let filter = self
            .filters
            .entry((image.bpp, width))
            .or_insert_with(|| vec![0; 64]);
        filter[(key >> 58) as usize] |= 1 << ((key >> 52) & 63);
    }

    /// Forget the least recently used half of the images, and the lines
    /// no image is remembered from.
    fn forget(&mut self) {
        let mut used: Vec<u64> = self.templates.values().map(|t| t.used).collect();
        used.sort_unstable();
        let cut = used[used.len() / 2];
        self.templates.retain(|_, template| template.used > cut);
        self.strips.clear();
        self.filters.clear();
        let strips: Vec<(Image, i32, u64)> = self
            .templates
            .iter()
            .map(|(image, template)| (*image, template.width, template.key))
            .collect();
        for (image, width, key) in strips {
            self.index(image, width, key);
        }
        let live: std::collections::HashSet<u64> = self
            .templates
            .values()
            .flat_map(|template| template.occurrences.iter().map(|o| o.line))
            .collect();
        self.lines.retain(|line, _| live.contains(line));
        self.regions.clear();
        self.generation += 1;
    }
}

/// Bytes per pixel of a plane a search can compare whole bytes in.
fn depth(plane: Plane) -> Option<usize> {
    (plane.bpp >= 8 && plane.bpp.is_multiple_of(8) && plane.bpp <= 32)
        .then_some(plane.bpp as usize / 8)
}

fn within(rect: [i32; 4], bound: [i32; 4]) -> bool {
    rect[0] >= bound[0] && rect[1] >= bound[1] && rect[2] <= bound[2] && rect[3] <= bound[3]
}

/// The bytes of `rect` of `plane`, its rows top to bottom as the device
/// sees them.
fn pixels(plane: Plane, rect: [i32; 4], read: Read<'_>) -> Option<Vec<u8>> {
    let depth = depth(plane)?;
    let width = (rect[2] - rect[0]) as usize * depth;
    let mut pixels = vec![0; width * (rect[3] - rect[1]) as usize];
    for (row, y) in pixels.chunks_exact_mut(width).zip(rect[1]..rect[3]) {
        let at = i64::from(plane.bits)
            + i64::from(plane.origin[1] + y) * i64::from(plane.stride)
            + i64::from(plane.origin[0] + rect[0]) * depth as i64;
        if !read(u32::try_from(at).ok()?, row) {
            return None;
        }
    }
    Some(pixels)
}

/// The first strip, at most [`STRIP`] pixels wide, of pixels that are not
/// all the same, as its corner in the image and its width.
fn strip(pixels: &[u8], size: [i32; 2], depth: usize) -> Option<([i32; 2], i32)> {
    let width = size[0].min(STRIP);
    let pitch = size[0] as usize * depth;
    for y in 0..size[1] {
        for x in 0..=size[0] - width {
            let at = y as usize * pitch + x as usize * depth;
            let strip = &pixels[at..at + width as usize * depth];
            if strip
                .chunks_exact(depth)
                .any(|pixel| pixel != &strip[..depth])
            {
                return Some(([x, y], width));
            }
        }
    }
    None
}

/// A key of at most 16 bytes of pixels.
fn key(bytes: &[u8]) -> u64 {
    let mut word = [0u8; 16];
    word[..bytes.len()].copy_from_slice(bytes);
    let low = u64::from_le_bytes(word[..8].try_into().unwrap());
    let high = u64::from_le_bytes(word[8..].try_into().unwrap());
    let mixed = (low ^ bytes.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ high.wrapping_mul(0xc2b2_ae3d_27d4_eb4f);
    (mixed ^ (mixed >> 29)).wrapping_mul(0x1656_67b1_9e37_79f9)
}

/// A hash of the first `size` pixels of each row of `pixels`, rows
/// `pitch` bytes apart, `depth` bytes a pixel.
fn hash_rows(pixels: &[u8], pitch: usize, size: [i32; 2], depth: usize) -> u64 {
    let width = size[0] as usize * depth;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for y in 0..size[1] as usize {
        for &byte in &pixels[y * pitch..][..width] {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
        }
    }
    hash
}

/// A fast hash of a region's bytes, to tell whether it changed.
fn fast_hash(bytes: &[u8]) -> u64 {
    let mut hash = bytes.len() as u64;
    let (words, rest) = bytes.as_chunks::<8>();
    for word in words {
        let word = u64::from_le_bytes(*word);
        hash = (hash ^ word)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(31);
    }
    for &byte in rest {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
    }
    hash
}
