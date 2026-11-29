//! Content evidence for text extraction (WINE-UNIX-8): the pixels of each
//! glyph the host composed into guest memory, kept as templates, and found
//! again byte for byte where a host move reads guest memory.
//!
//! A glyph's template is the bytes of its bitmap rectangle as composed,
//! with whatever lay beneath it. Memory holding those bytes shows that
//! glyph to any reader, whoever wrote them there. An image two codes
//! share shows no one glyph, and one with no two differing pixels side by
//! side cannot be told from a fill; neither is ever found. A search looks
//! for a short strip of differing pixels from each template. Hashes select
//! candidates, and immutable pixels decide equality. An exact repeat of a
//! region with the same templates skips the search.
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
    /// Guest bytes read while learning templates.
    pub learned_bytes: u64,
    /// Bytes passed to exact comparisons while learning templates.
    pub learn_compared_bytes: u64,
    /// Bytes passed to exact comparisons of search candidates and regions.
    pub compared_bytes: u64,
    /// Pixel bytes retained in templates and in the region cache.
    pub template_bytes: usize,
    pub region_bytes: usize,
    /// Strips found, each of which had its rectangle checked.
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
/// The byte limit for one search and for each retained pixel cache.
const LIMIT: usize = 64 << 20;

/// A template's pixels: their depth, width and height, and hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Image {
    bpp: u32,
    size: [i32; 2],
    hash: u64,
}

struct Template {
    pixels: Box<[u8]>,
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
    templates: HashMap<Image, Vec<Template>>,
    /// Each strip's images by depth, strip width and strip key.
    strips: HashMap<(u32, i32, u64), Vec<(Image, usize)>>,
    /// For each depth and strip width, a set of strip key bits that only
    /// strips of some template can hit.
    filters: HashMap<(u32, i32), Vec<u64>>,
    lines: HashMap<u64, Shape>,
    /// Each region's bytes and the template generation at its last search.
    regions: HashMap<(Plane, [i32; 4]), Region>,
    count: usize,
    generation: u64,
    clock: u64,
    pub(super) matching: Matching,
}

struct Region {
    hash: u64,
    generation: u64,
    pixels: Vec<u8>,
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
            let Some(pixels) = pixels(plane, rect, read, &mut self.matching.learned_bytes) else {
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
            let exact = self
                .templates
                .get_mut(&image)
                .into_iter()
                .flatten()
                .find(|template| {
                    self.matching.learn_compared_bytes += pixels.len() as u64;
                    *template.pixels == pixels
                });
            if let Some(template) = exact {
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
            self.matching.template_bytes += pixels.len();
            self.count += 1;
            let bucket = self.templates.entry(image).or_default();
            let index = bucket.len();
            bucket.push(Template {
                pixels: pixels.into_boxed_slice(),
                code: Some(glyph.code),
                strip,
                width,
                key,
                occurrences: vec![occurrence],
                used: self.clock,
            });
            self.index(image, index, width, key);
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
            if self.count > IMAGES || self.matching.template_bytes > LIMIT {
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
        let Some(pixels) = pixels(plane, rect, read, &mut self.matching.bytes) else {
            return Vec::new();
        };
        let hash = fast_hash(&pixels);
        if let Some(previous) = self.regions.remove(&(plane, rect)) {
            if previous.hash == hash && previous.generation == self.generation {
                self.matching.compared_bytes += pixels.len() as u64;
                if previous.pixels == pixels {
                    self.regions.insert((plane, rect), previous);
                    self.matching.unchanged += 1;
                    return Vec::new();
                }
            }
            self.matching.region_bytes -= previous.pixels.len();
        }
        self.matching.searches += 1;
        self.clock += 1;
        let pitch = size[0] as usize * depth;
        let mut matched = Vec::new();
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
                    for &(image, index) in images {
                        let template = &self.templates[&image][index];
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
                        if hash_rows(&pixels[at..], pitch, image.size, depth) != image.hash {
                            continue;
                        }
                        let width = image.size[0] as usize * depth;
                        let exact =
                            template
                                .pixels
                                .chunks_exact(width)
                                .enumerate()
                                .all(|(y, row)| {
                                    self.matching.compared_bytes += width as u64;
                                    let start = at + y * pitch;
                                    pixels[start..start + width] == *row
                                });
                        if exact {
                            matched
                                .push(((image, index), [rect[0] + corner[0], rect[1] + corner[1]]));
                        }
                    }
                }
            }
        }
        if self.regions.len() == REGIONS || self.matching.region_bytes + pixels.len() > LIMIT {
            self.regions.clear();
            self.matching.region_bytes = 0;
        }
        self.matching.region_bytes += pixels.len();
        self.regions.insert(
            (plane, rect),
            Region {
                hash,
                generation: self.generation,
                pixels,
            },
        );
        self.matching.matches += matched.len() as u64;
        // Each match is a glyph of some line it was drawn in; the line whose
        // glyphs agree on one place for it most is the one shown.
        let mut kept = Vec::new();
        for ((image, index), corner) in matched {
            let template = &mut self.templates.get_mut(&image).expect("matched")[index];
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
            kept.push(((image, index), corner, code, cell));
        }
        let place = |occurrence: &Occurrence, corner: [i32; 2]| {
            let at = [
                corner[0] - occurrence.offset[0],
                corner[1] - occurrence.offset[1],
            ];
            (occurrence.line, at)
        };
        let mut votes: HashMap<(u64, [i32; 2]), usize> = HashMap::new();
        for ((image, index), corner, _, _) in &kept {
            for occurrence in &self.templates[image][*index].occurrences {
                *votes.entry(place(occurrence, *corner)).or_default() += 1;
            }
        }
        let mut lines: HashMap<(u64, [i32; 2]), Vec<FoundGlyph>> = HashMap::new();
        for ((image, index), corner, code, cell) in kept {
            let occurrences = &self.templates[&image][index].occurrences;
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

    fn index(&mut self, image: Image, index: usize, width: i32, key: u64) {
        self.strips
            .entry((image.bpp, width, key))
            .or_default()
            .push((image, index));
        let filter = self
            .filters
            .entry((image.bpp, width))
            .or_insert_with(|| vec![0; 64]);
        filter[(key >> 58) as usize] |= 1 << ((key >> 52) & 63);
    }

    /// Forget the least recently used half of the images, and the lines
    /// no image is remembered from.
    fn forget(&mut self) {
        let mut used: Vec<_> = self
            .templates
            .values()
            .flatten()
            .map(|template| (template.used, template.pixels.len()))
            .collect();
        used.sort_unstable();
        let mut cut = used[used.len() / 2].0;
        let mut bytes = self.matching.template_bytes;
        for (used, len) in used {
            if used > cut && bytes <= LIMIT {
                break;
            }
            cut = used.max(cut);
            bytes -= len;
        }
        self.templates.retain(|_, bucket| {
            bucket.retain(|template| {
                if template.used > cut {
                    return true;
                }
                self.count -= 1;
                self.matching.template_bytes -= template.pixels.len();
                false
            });
            !bucket.is_empty()
        });
        self.strips.clear();
        self.filters.clear();
        let strips: Vec<_> = self
            .templates
            .iter()
            .flat_map(|(&image, bucket)| {
                bucket
                    .iter()
                    .enumerate()
                    .map(move |(index, template)| (image, index, template.width, template.key))
            })
            .collect();
        for (image, index, width, key) in strips {
            self.index(image, index, width, key);
        }
        let live: std::collections::HashSet<u64> = self
            .templates
            .values()
            .flatten()
            .flat_map(|template| template.occurrences.iter().map(|o| o.line))
            .collect();
        self.lines.retain(|line, _| live.contains(line));
        self.regions.clear();
        self.matching.region_bytes = 0;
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
fn pixels(plane: Plane, rect: [i32; 4], read: Read<'_>, read_bytes: &mut u64) -> Option<Vec<u8>> {
    let depth = depth(plane)?;
    let width = (rect[2] - rect[0]) as usize * depth;
    let len = width.checked_mul((rect[3] - rect[1]) as usize)?;
    if len > LIMIT {
        return None;
    }
    let mut pixels = vec![0; len];
    for (row, y) in pixels.chunks_exact_mut(width).zip(rect[1]..rect[3]) {
        let at = i64::from(plane.bits)
            + i64::from(plane.origin[1] + y) * i64::from(plane.stride)
            + i64::from(plane.origin[0] + rect[0]) * depth as i64;
        if !read(u32::try_from(at).ok()?, row) {
            return None;
        }
        *read_bytes += width as u64;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_records::DrawnGlyph;

    // spec: WINE-UNIX-9
    #[test]
    fn equal_hashes_require_equal_pixels() {
        let plane = Plane {
            bits: 0,
            stride: 4,
            bpp: 8,
            origin: [0; 2],
            size: [4, 2],
        };
        let rect = [0, 0, 4, 2];
        let a = [1, 2, 3, 4, 5, 6, 7, 8];
        let b = [1, 2, 3, 4, 8, 7, 6, 5];
        let mut templates = Templates::default();
        let held = Evidence::default();
        let line = |sequence, code| DrawnLine {
            sequence,
            thread: 1,
            dc: 1,
            plane: Some(plane),
            font: 1,
            face: String::new(),
            height: 2,
            clip: None,
            glyphs: vec![DrawnGlyph {
                code,
                origin: [0; 2],
                ink: rect,
            }],
        };
        let read = |pixels: [u8; 8]| {
            move |at: u32, out: &mut [u8]| {
                out.copy_from_slice(&pixels[at as usize..][..out.len()]);
                true
            }
        };
        templates.learn(&line(1, Code::Unicode(65)), plane, &mut read(a));
        // Put different pixels under the searched hash and the same strip.
        let original = *templates.templates.keys().next().unwrap();
        let collision = Image {
            hash: hash_rows(&b, 4, plane.size, 1),
            ..original
        };
        let bucket = templates.templates.remove(&original).unwrap();
        for entries in templates.strips.values_mut() {
            entries[0].0 = collision;
        }
        templates.templates.insert(collision, bucket);
        let find = |templates: &mut Templates, bytes| {
            templates.find(Store::Memory(plane), rect, &mut read(bytes), &held)
        };
        assert!(find(&mut templates, b).is_empty());
        assert_eq!(templates.matching.candidates, 1);
        assert_eq!(templates.matching.compared_bytes, 8);

        templates.learn(&line(2, Code::Unicode(66)), plane, &mut read(b));
        let found = find(&mut templates, b);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].glyphs[0].code, Code::Unicode(66));
        assert_eq!(templates.matching.learned_bytes, 16);
        assert_eq!(templates.matching.learn_compared_bytes, 8);
        assert_eq!(templates.matching.template_bytes, 16);
        assert_eq!(templates.matching.compared_bytes, 24);

        assert!(find(&mut templates, b).is_empty());
        assert_eq!(templates.matching.unchanged, 1);
        templates.regions.get_mut(&(plane, rect)).unwrap().hash = fast_hash(&a);
        assert!(find(&mut templates, a).is_empty());
        assert_eq!(templates.matching.searches, 3);
        assert_eq!(templates.matching.unchanged, 1);
        assert_eq!(templates.matching.bytes, 32);
        assert_eq!(templates.matching.compared_bytes, 40);
        assert_eq!(templates.matching.region_bytes, 8);
    }
}
