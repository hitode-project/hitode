//! Damage as a cell bitmap (#116). Every layer of the display chain carries
//! changed pixels in this form, so no layer collapses them into bounds.

use crate::Rect;

/// Side of a damage cell in pixels.
pub const CELL: u32 = 8;

/// Least common multiple of `a` and `b`, treating `0` as `1`.
pub fn lcm(a: u32, b: u32) -> u32 {
    let a = a.max(1);
    let b = b.max(1);
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    (a / x).saturating_mul(b)
}

/// Expands `rect` outward to multiples of `granularity`, clamped to `extent`.
/// Empty rectangles and unit granularities are returned unchanged.
pub fn align_rect(rect: Rect, granularity: (u32, u32), extent: (u32, u32)) -> Rect {
    let gx = granularity.0.max(1);
    let gy = granularity.1.max(1);
    if rect.w == 0 || rect.h == 0 || (gx == 1 && gy == 1) {
        return rect;
    }
    let x = rect.x / gx * gx;
    let y = rect.y / gy * gy;
    let right = rect
        .x
        .saturating_add(rect.w)
        .div_ceil(gx)
        .saturating_mul(gx)
        .min(extent.0);
    let bottom = rect
        .y
        .saturating_add(rect.h)
        .div_ceil(gy)
        .saturating_mul(gy)
        .min(extent.1);
    Rect {
        x,
        y,
        w: right.saturating_sub(x),
        h: bottom.saturating_sub(y),
    }
}

/// Changed pixels of an image, one bit per [`CELL`]-square cell. It covers
/// every changed pixel; cells on the right and bottom edges may be partial.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Region {
    size: (u32, u32),
    /// Words per cell row.
    stride: usize,
    bits: Vec<u64>,
}

impl Region {
    /// Nothing changed in an image of `size` pixels.
    pub fn empty(size: (u32, u32)) -> Self {
        let mut region = Self::default();
        region.reset(size, false);
        region
    }

    /// Everything changed.
    pub fn whole(size: (u32, u32)) -> Self {
        let mut region = Self::default();
        region.reset(size, true);
        region
    }

    /// Reuses this region's backing storage for `size`, cleared or filled whole.
    pub fn reset(&mut self, size: (u32, u32), whole: bool) {
        let (columns, rows) = cells(size);
        let stride = columns.div_ceil(64) as usize;
        let len = stride * rows as usize;
        self.size = size;
        self.stride = stride;
        self.bits.clear();
        self.bits.resize(len, 0);
        if whole {
            self.add(Rect {
                x: 0,
                y: 0,
                w: size.0,
                h: size.1,
            });
        }
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.bits.iter().all(|&w| w == 0)
    }

    pub fn clear(&mut self) {
        self.bits.fill(0);
    }

    pub fn is_whole(&self) -> bool {
        let (columns, rows) = cells(self.size);
        let set: u64 = self.bits.iter().map(|w| u64::from(w.count_ones())).sum();
        set == u64::from(columns) * u64::from(rows)
    }

    /// Marks the cells `rect` touches, clipped to the image.
    pub fn add(&mut self, rect: Rect) {
        self.add_cells::<false>(rect);
    }

    /// Clears all cells touched by `rect`.
    pub fn remove(&mut self, rect: Rect) {
        if let Some((x0, x1, y0, y1)) = self.span(rect) {
            let (w0, w1, first, last) = word_span(x0, x1);
            let stride = self.stride;
            if w0 == w1 {
                let clear = !first;
                let mut idx = y0 as usize * stride + w0;
                for _ in y0..y1 {
                    self.bits[idx] &= clear;
                    idx += stride;
                }
            } else {
                let clear_first = !first;
                let clear_last = !last;
                let mut row_start = y0 as usize * stride;
                for _ in y0..y1 {
                    let row = &mut self.bits[row_start..row_start + stride];
                    row[w0] &= clear_first;
                    if w0 + 1 < w1 {
                        row[w0 + 1..w1].fill(0);
                    }
                    row[w1] &= clear_last;
                    row_start += stride;
                }
            }
        }
    }

    /// Marks `rect` and reports whether it added any cells.
    pub fn add_changed(&mut self, rect: Rect) -> bool {
        self.add_cells::<true>(rect)
    }

    fn add_cells<const TRACK: bool>(&mut self, rect: Rect) -> bool {
        let mut changed = false;
        if let Some((x0, x1, y0, y1)) = self.span(rect) {
            let (w0, w1, first, last) = word_span(x0, x1);
            let stride = self.stride;
            if w0 == w1 {
                let mut idx = y0 as usize * stride + w0;
                for _ in y0..y1 {
                    let word = &mut self.bits[idx];
                    if TRACK {
                        changed |= *word & first != first;
                    }
                    *word |= first;
                    idx += stride;
                }
            } else {
                let mut row_start = y0 as usize * stride;
                for _ in y0..y1 {
                    let row = &mut self.bits[row_start..row_start + stride];
                    if TRACK {
                        changed |= row[w0] & first != first;
                    }
                    row[w0] |= first;
                    for word in &mut row[w0 + 1..w1] {
                        if TRACK {
                            changed |= *word != !0;
                        }
                        *word = !0;
                    }
                    if TRACK {
                        changed |= row[w1] & last != last;
                    }
                    row[w1] |= last;
                    row_start += stride;
                }
            }
        }
        changed
    }

    /// Adds `other`. A region of another size changed an image this region
    /// cannot describe, so everything changed.
    pub fn union(&mut self, other: &Self) {
        if other.size != self.size {
            *self = Self::whole(self.size);
            return;
        }
        for (a, b) in self.bits.iter_mut().zip(&other.bits) {
            *a |= b;
        }
    }

    /// Adds marked cells at the same coordinates inside `rect` and both extents.
    pub fn union_clipped(&mut self, other: &Self, rect: Rect) -> bool {
        let Some((x0, x1, y0, y1)) = other.span(rect) else {
            return false;
        };
        let Some((_, right, _, bottom)) = self.span(rect) else {
            return false;
        };
        let (x1, y1) = (x1.min(right), y1.min(bottom));
        if x0 >= x1 || y0 >= y1 {
            return false;
        }
        let (w0, w1, first, last) = word_span(x0, x1);
        let self_stride = self.stride;
        let other_stride = other.stride;
        let mut changed = false;
        if w0 == w1 {
            let mut dst = y0 as usize * self_stride + w0;
            let mut src = y0 as usize * other_stride + w0;
            for _ in y0..y1 {
                let bits = other.bits[src] & first;
                changed |= self.bits[dst] & bits != bits;
                self.bits[dst] |= bits;
                dst += self_stride;
                src += other_stride;
            }
        } else {
            let mut dst_row = y0 as usize * self_stride;
            let mut src_row = y0 as usize * other_stride;
            for _ in y0..y1 {
                let dst = &mut self.bits[dst_row..dst_row + self_stride];
                let src = &other.bits[src_row..src_row + other_stride];
                let bits = src[w0] & first;
                changed |= dst[w0] & bits != bits;
                dst[w0] |= bits;
                for w in w0 + 1..w1 {
                    let bits = src[w];
                    changed |= dst[w] & bits != bits;
                    dst[w] |= bits;
                }
                let bits = src[w1] & last;
                changed |= dst[w1] & bits != bits;
                dst[w1] |= bits;
                dst_row += self_stride;
                src_row += other_stride;
            }
        }
        changed
    }

    /// Whether every cell touched by `rect` inside this extent is marked.
    pub fn covers_rect(&self, rect: Rect) -> bool {
        let Some((x0, x1, y0, y1)) = self.span(rect) else {
            return true;
        };
        let (w0, w1, first, last) = word_span(x0, x1);
        let stride = self.stride;
        if w0 == w1 {
            let mut idx = y0 as usize * stride + w0;
            for _ in y0..y1 {
                if self.bits[idx] & first != first {
                    return false;
                }
                idx += stride;
            }
            true
        } else {
            let mut row_start = y0 as usize * stride;
            for _ in y0..y1 {
                let row = &self.bits[row_start..row_start + stride];
                if row[w0] & first != first
                    || row[w0 + 1..w1].iter().any(|&w| w != !0)
                    || row[w1] & last != last
                {
                    return false;
                }
                row_start += stride;
            }
            true
        }
    }

    /// Keeps only the cells `other` marks too. A region of another size
    /// cannot narrow this one.
    pub fn intersect(&mut self, other: &Self) {
        if other.size == self.size {
            for (a, b) in self.bits.iter_mut().zip(&other.bits) {
                *a &= b;
            }
        }
    }

    /// Whether any cell `rect` touches is marked.
    pub fn intersects(&self, rect: Rect) -> bool {
        let Some((x0, x1, y0, y1)) = self.span(rect) else {
            return false;
        };
        let (w0, w1, first, last) = word_span(x0, x1);
        let stride = self.stride;
        if w0 == w1 {
            let mut idx = y0 as usize * stride + w0;
            for _ in y0..y1 {
                if self.bits[idx] & first != 0 {
                    return true;
                }
                idx += stride;
            }
            false
        } else {
            let mut row_start = y0 as usize * stride;
            for _ in y0..y1 {
                let row = &self.bits[row_start..row_start + stride];
                if row[w0] & first != 0
                    || row[w0 + 1..w1].iter().any(|&w| w != 0)
                    || row[w1] & last != 0
                {
                    return true;
                }
                row_start += stride;
            }
            false
        }
    }

    /// The smallest rectangle covering every marked cell, clipped to the image.
    pub fn bound(&self) -> Option<Rect> {
        let (columns, rows) = cells(self.size);
        let (mut lo, mut hi, mut top, mut bottom) = (columns, 0, None, 0);
        for y in 0..rows {
            for (a, b) in runs(self.row(y), columns, 1) {
                lo = lo.min(a);
                hi = hi.max(b);
                top.get_or_insert(y);
                bottom = y + 1;
            }
        }
        Some(self.pixels(lo, hi, top?, bottom))
    }

    /// Pixel area covered by all marked cells, without allocating rectangles.
    pub fn area(&self) -> u64 {
        let (columns, rows) = cells(self.size);
        if columns == 0 || rows == 0 {
            return 0;
        }
        let last_w = self.size.0 - (columns - 1) * CELL;
        let last_h = self.size.1 - (rows - 1) * CELL;
        let last_word = (columns as usize - 1) / 64;
        let last_bit = 1u64 << ((columns as usize - 1) % 64);
        let mut total = 0u64;
        for y in 0..rows {
            let row = self.row(y);
            let ones: u32 = row.iter().map(|w| w.count_ones()).sum();
            let last = u32::from(row[last_word] & last_bit != 0);
            let row_w = (ones - last) * CELL + last * last_w;
            let row_h = if y + 1 == rows { last_h } else { CELL };
            total += u64::from(row_w) * u64::from(row_h);
        }
        total
    }

    /// Visits disjoint rectangles covering exactly the marked cells, clipped
    /// to the image, in [`rects`](Self::rects) order.
    pub fn for_each_rect(&self, emit: impl FnMut(Rect)) {
        self.visit_grid((1, 1), usize::MAX, emit);
    }

    /// Visits the minimal union of tiles covering the change, clipped to the image.
    pub fn for_each_aligned_rect(&self, granularity: (u32, u32), emit: impl FnMut(Rect)) {
        self.visit_grid(grid_step(granularity), usize::MAX, emit);
    }

    /// Merge rows within a tile before extracting runs. Only a single row of
    /// the original bitmap is needed, even for a highly fragmented region.
    /// Stop as soon as the open and completed runs cannot fit the part limit.
    fn visit_grid(
        &self,
        (sx, sy): (u32, u32),
        mut remaining: usize,
        mut emit: impl FnMut(Rect),
    ) -> bool {
        let (columns, rows) = cells(self.size);
        if columns == 0 || rows == 0 {
            return true;
        }
        // 16 words cover an 8192-pixel row. Plain cell visits borrow the row.
        let mut local = [0u64; 16];
        let mut wide;
        let scratch = if sy > 1 && self.stride > local.len() {
            wide = vec![0; self.stride];
            &mut wide[..]
        } else {
            &mut local[..]
        };
        // Open runs as (first column, end column, first row), sorted by column.
        let mut open = &mut RunBuffer::default();
        let mut next = &mut RunBuffer::default();
        for y in (0..rows).step_by(sy as usize) {
            let end = (y + sy).min(rows);
            let row = if end == y + 1 {
                self.row(y)
            } else {
                let row = &mut scratch[..self.stride];
                row.copy_from_slice(self.row(y));
                for other in y + 1..end {
                    for (dst, src) in row.iter_mut().zip(self.row(other)) {
                        *dst |= *src;
                    }
                }
                row
            };
            let mut i = 0;
            let current = open.as_slice();
            for (a, b) in runs(row, columns, sx) {
                let mut extended = None;
                while i < current.len() && current[i].0 <= a {
                    let (oa, ob, top) = current[i];
                    if (oa, ob) == (a, b) {
                        extended = Some(top);
                    } else {
                        emit(self.pixels(oa, ob, top, y));
                    }
                    i += 1;
                }
                if remaining != usize::MAX && extended.is_none() {
                    if remaining == 0 {
                        return false;
                    }
                    remaining -= 1;
                }
                next.push((a, b, extended.unwrap_or(y)));
            }
            for &(a, b, top) in &current[i..] {
                emit(self.pixels(a, b, top, y));
            }
            std::mem::swap(&mut open, &mut next);
            next.clear();
        }
        for &(a, b, top) in open.as_slice() {
            emit(self.pixels(a, b, top, rows));
        }
        true
    }

    /// Disjoint rectangles covering exactly the marked cells, clipped to the
    /// image: runs of cells in each row, merged with identical runs below.
    pub fn rects(&self) -> Vec<Rect> {
        let mut out = Vec::new();
        self.for_each_rect(|r| out.push(r));
        out
    }

    /// Reuses `out` to store at most `max` (at least one) disjoint rectangles
    /// covering every marked cell.
    pub fn parts_into(&self, max: usize, out: &mut Vec<Rect>) {
        self.parts_into_as(max, out);
    }

    /// Writes the covering rectangles in the caller's rectangle type.
    pub fn parts_into_as<R: From<Rect>>(&self, max: usize, out: &mut Vec<R>) {
        self.aligned_parts_into_as(max, (1, 1), out);
    }

    /// Disjoint physical work for a logical change. Round out to whole tiles
    /// before merging runs so two copies never write parts of the same tile.
    /// Only the right and bottom image edges can cut a tile short.
    pub fn aligned_parts(&self, max: usize, granularity: (u32, u32)) -> Vec<Rect> {
        let mut out = Vec::new();
        self.aligned_parts_into_as(max, granularity, &mut out);
        out
    }

    /// As [`Self::aligned_parts`], reusing the caller's rectangle storage.
    pub fn aligned_parts_into_as<R: From<Rect>>(
        &self,
        max: usize,
        granularity: (u32, u32),
        out: &mut Vec<R>,
    ) {
        let max = max.max(1);
        let (mut sx, mut sy) = grid_step(granularity);
        loop {
            out.clear();
            if self.visit_grid((sx, sy), max, |r| out.push(r.into())) {
                return;
            }
            // Keep the native tile grid even under a tight rectangle limit.
            sx = sx.saturating_mul(2);
            sy = sy.saturating_mul(2);
        }
    }

    /// At most `max` (at least one) disjoint rectangles covering every marked
    /// cell: the [`rects`](Self::rects) of the finest grid of `CELL << k`
    /// squares that needs no more of them.
    pub fn parts(&self, max: usize) -> Vec<Rect> {
        self.aligned_parts(max, (1, 1))
    }

    /// Cell range of `rect` clipped to the image, if any.
    fn span(&self, rect: Rect) -> Option<(u32, u32, u32, u32)> {
        let x1 = rect.x.saturating_add(rect.w).min(self.size.0);
        let y1 = rect.y.saturating_add(rect.h).min(self.size.1);
        (rect.x < x1 && rect.y < y1).then(|| {
            (
                rect.x / CELL,
                x1.div_ceil(CELL),
                rect.y / CELL,
                y1.div_ceil(CELL),
            )
        })
    }

    fn row(&self, y: u32) -> &[u64] {
        &self.bits[y as usize * self.stride..][..self.stride]
    }

    fn pixels(&self, x0: u32, x1: u32, y0: u32, y1: u32) -> Rect {
        let (x, y) = (x0 * CELL, y0 * CELL);
        Rect {
            x,
            y,
            w: (x1 * CELL).min(self.size.0) - x,
            h: (y1 * CELL).min(self.size.1) - y,
        }
    }
}

#[inline]
fn word_span(x0: u32, x1: u32) -> (usize, usize, u64, u64) {
    let x0 = x0 as usize;
    let x1 = x1 as usize;
    let w0 = x0 / 64;
    let w1 = (x1 - 1) / 64;
    if w0 == w1 {
        let m = mask(x0 % 64, x1 - w0 * 64);
        (w0, w1, m, m)
    } else {
        let first = mask(x0 % 64, 64);
        let last = mask(0, x1 - w1 * 64);
        (w0, w1, first, last)
    }
}

const INLINE_RUNS: usize = 16;

enum RunBuffer {
    Inline {
        items: [(u32, u32, u32); INLINE_RUNS],
        len: usize,
    },
    Heap(Vec<(u32, u32, u32)>),
}

impl Default for RunBuffer {
    fn default() -> Self {
        Self::Inline {
            items: [(0, 0, 0); INLINE_RUNS],
            len: 0,
        }
    }
}

impl RunBuffer {
    fn push(&mut self, item: (u32, u32, u32)) {
        match self {
            Self::Inline { items, len } if *len < INLINE_RUNS => {
                items[*len] = item;
                *len += 1;
            }
            Self::Inline { items, len } => {
                let mut vec = Vec::with_capacity(INLINE_RUNS * 2);
                vec.extend_from_slice(&items[..*len]);
                vec.push(item);
                *self = Self::Heap(vec);
            }
            Self::Heap(vec) => vec.push(item),
        }
    }

    fn as_slice(&self) -> &[(u32, u32, u32)] {
        match self {
            Self::Inline { items, len } => &items[..*len],
            Self::Heap(vec) => vec,
        }
    }

    fn clear(&mut self) {
        match self {
            Self::Inline { len, .. } => *len = 0,
            Self::Heap(vec) => vec.clear(),
        }
    }
}

fn cells((w, h): (u32, u32)) -> (u32, u32) {
    (w.div_ceil(CELL), h.div_ceil(CELL))
}

/// Bits `lo..hi` of a word, `hi <= 64`.
fn mask(lo: usize, hi: usize) -> u64 {
    let ones = if hi - lo == 64 {
        !0
    } else {
        (1u64 << (hi - lo)) - 1
    };
    ones << lo
}

fn grid_step(granularity: (u32, u32)) -> (u32, u32) {
    (
        lcm(CELL, granularity.0) / CELL,
        lcm(CELL, granularity.1) / CELL,
    )
}

/// Runs of marked cells in one row as (first, end) columns. Each group of
/// `step` cells is one tile. Adjacent occupied tiles form one run.
fn runs(row: &[u64], columns: u32, step: u32) -> impl Iterator<Item = (u32, u32)> + '_ {
    // Consume each word once, joining runs across word boundaries before
    // rounding to tiles. Padding in the final word is always zero.
    let mut words = row.iter().copied();
    let mut bits = words.next().unwrap_or(0);
    let mut base = 0;
    let mut cells = std::iter::from_fn(move || {
        while bits == 0 {
            bits = words.next()?;
            base += 64;
        }
        let first = bits.trailing_zeros();
        let start = base + first;
        let mut end = first + (bits >> first).trailing_ones();
        while end == 64 {
            base += 64;
            bits = words.next().unwrap_or(0);
            end = bits.trailing_ones();
        }
        bits &= u64::MAX << end;
        (start < columns).then_some((start, (base + end).min(columns)))
    })
    .peekable();
    std::iter::from_fn(move || {
        let (a, b) = cells.next()?;
        if step == 1 {
            return Some((a, b));
        }
        let start = a / step * step;
        let mut end = b.div_ceil(step) * step;
        while let Some((_, right)) = cells.next_if(|&(left, _)| left < end.saturating_add(step)) {
            if right > end {
                end = right.div_ceil(step) * step;
            }
        }
        Some((start, end.min(columns)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: u32, y: u32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    #[test]
    fn clipped_union_crosses_a_word_boundary_and_respects_both_extents() {
        let mut source = Region::empty((528, 16));
        source.add(rect(496, 0, 32, 16));
        let mut target = Region::empty((640, 24));
        let bounds = rect(504, 8, 48, 16);
        assert!(target.union_clipped(&source, bounds));
        assert!(!target.union_clipped(&source, bounds));
        assert_eq!(target.rects(), [rect(504, 8, 24, 8)]);
        assert!(target.covers_rect(rect(504, 8, 24, 8)));
        assert!(!target.covers_rect(bounds));
    }

    /// Every pixel of the image is covered by `region.rects()` exactly when
    /// its cell is marked, and the rectangles are disjoint.
    fn check(region: &Region, marked: impl Fn(u32, u32) -> bool) {
        let (w, h) = region.size();
        let mut cover = vec![0u8; (w * h) as usize];
        for r in region.rects() {
            for y in r.y..r.y + r.h {
                for x in r.x..r.x + r.w {
                    cover[(y * w + x) as usize] += 1;
                }
            }
        }
        for y in 0..h {
            for x in 0..w {
                let expected = u8::from(marked(x / CELL, y / CELL));
                assert_eq!(cover[(y * w + x) as usize], expected, "pixel {x},{y}");
            }
        }
    }

    #[test]
    fn distant_changes_stay_separate() {
        let mut region = Region::empty((1280, 720));
        region.add(rect(3, 5, 2, 2));
        region.add(rect(1270, 710, 10, 10));
        assert_eq!(region.rects(), [rect(0, 0, 8, 8), rect(1264, 704, 16, 16)]);
        assert_eq!(region.bound(), Some(rect(0, 0, 1280, 720)));
        assert!(region.intersects(rect(7, 7, 1, 1)));
        assert!(!region.intersects(rect(8, 0, 1256, 704)));
    }

    #[test]
    fn rects_cover_irregular_shapes_exactly() {
        // Partial edge cells and a word boundary (columns 63..65).
        let size = (8 * 70 + 3, 8 * 9 + 5);
        let mut region = Region::empty(size);
        let shape = |x: u32, y: u32| (x * 7 + y * 3) % 5 < 2 || (62..66).contains(&x) || y == 9;
        for y in 0..10 {
            for x in 0..71 {
                if shape(x, y) {
                    region.add(rect(x * CELL + 1, y * CELL + 1, 1, 1));
                }
            }
        }
        check(&region, shape);
    }

    #[test]
    fn parts_stay_disjoint_and_cover_every_cell_within_the_limit() {
        let size = (8 * 70 + 3, 8 * 9 + 5);
        let mut region = Region::empty(size);
        let shape = |x: u32, y: u32| (x * 7 + y * 3) % 5 < 2;
        for y in 0..10 {
            for x in 0..71 {
                if shape(x, y) {
                    region.add(rect(x * CELL, y * CELL, 1, 1));
                }
            }
        }
        assert_eq!(region.parts(usize::MAX), region.rects());
        for max in [1, 3, 8, 40] {
            let parts = region.parts(max);
            assert!(parts.len() <= max, "{max}: {}", parts.len());
            let (w, h) = size;
            let mut cover = vec![0u8; (w * h) as usize];
            for r in &parts {
                assert!(r.x + r.w <= w && r.y + r.h <= h, "{r:?}");
                for y in r.y..r.y + r.h {
                    for x in r.x..r.x + r.w {
                        cover[(y * w + x) as usize] += 1;
                    }
                }
            }
            for y in 0..h {
                for x in 0..w {
                    let at = cover[(y * w + x) as usize];
                    assert!(at <= 1, "{max}: pixel {x},{y} in two parts");
                    assert!(at == 1 || !shape(x / CELL, y / CELL), "{max}: {x},{y}");
                }
            }
        }
        // Two distant changes stay two parts.
        let mut two = Region::empty((1280, 720));
        two.add(rect(3, 5, 2, 2));
        two.add(rect(1270, 710, 10, 10));
        assert_eq!(two.parts(8), [rect(0, 0, 8, 8), rect(1264, 704, 16, 16)]);
        assert_eq!(Region::empty((9, 9)).parts(8), []);
    }

    #[test]
    fn whole_and_union_by_size() {
        let size = (100, 50);
        let whole = Region::whole(size);
        assert!(whole.is_whole());
        assert_eq!(whole.rects(), [rect(0, 0, 100, 50)]);
        let mut a = Region::empty(size);
        assert!(a.is_empty() && a.bound().is_none() && a.rects().is_empty());
        let mut b = Region::empty(size);
        b.add(rect(40, 40, 100, 100));
        a.union(&b);
        assert_eq!(a.rects(), [rect(40, 40, 60, 10)]);
        a.union(&Region::empty((101, 50)));
        assert!(a.is_whole());
    }

    // spec: GFX-REC-5
    #[test]
    fn aligned_parts_union_before_copying_and_keep_partial_edges() {
        let size = (131, 75);
        let mut damage = Region::empty(size);
        assert!(damage.aligned_parts(8, (32, 32)).is_empty());
        for r in [rect(8, 8, 1, 1), rect(24, 16, 24, 1), rect(130, 74, 1, 1)] {
            damage.add(r);
        }
        let original = damage.clone();
        assert_eq!(damage.aligned_parts(8, (1, 1)), damage.rects());
        assert_eq!(
            damage.aligned_parts(8, (32, 32)),
            [rect(0, 0, 64, 32), rect(128, 64, 3, 11)]
        );
        assert_eq!(damage.aligned_parts(0, (32, 32)), [rect(0, 0, 131, 75)]);
        assert_eq!(damage, original);
    }

    // spec: GFX-REC-5
    #[test]
    fn aligned_row_visits_match_independent_tile_unions() {
        for size in [(0, 0), (509, 97), (1280, 720), (8193, 77)] {
            let mut damage = Region::empty(size);
            for x in (0..size.0).step_by(53) {
                damage.add(rect(x, (x / 53 * 17) % size.1, 9, 7));
            }
            for tile in [(1, 1), (32, 32), (48, 16), (16, 64)] {
                let mut expected = Region::empty(size);
                damage.for_each_rect(|r| expected.add(align_rect(r, tile, size)));
                let mut actual = Vec::new();
                damage.for_each_aligned_rect(tile, |r| actual.push(r));
                assert_eq!(actual, expected.rects(), "{size:?} {tile:?}");
            }
        }
    }

    // spec: GFX-REC-5
    #[test]
    fn aligned_parts_keep_both_axes_aligned_under_a_rectangle_limit() {
        let size = (643, 153);
        let mut damage = Region::empty(size);
        for i in 0..30 {
            damage.add(rect(i * 21, i * 47 % size.1, 5, 2));
        }
        for granularity in [(16, 16), (32, 32), (64, 64), (12, 16)] {
            for max in [1, 3, 8, usize::MAX] {
                let parts = damage.aligned_parts(max, granularity);
                assert!(parts.len() <= max);
                let mut covered = Region::empty(size);
                for r in parts {
                    assert_eq!(align_rect(r, granularity, size), r);
                    assert!(!covered.intersects(r));
                    covered.add(r);
                }
                for r in damage.rects() {
                    assert!(covered.covers_rect(r));
                }
            }
        }
    }

    #[test]
    fn area_and_reused_buffers_match_rects_on_irregular_and_wide_shapes() {
        let size = (8 * 70 + 3, 8 * 9 + 5);
        let mut region = Region::empty(size);
        let shape = |x: u32, y: u32| (x * 7 + y * 3) % 5 < 2 || (62..66).contains(&x) || y == 9;
        for y in 0..10 {
            for x in 0..71 {
                if shape(x, y) {
                    region.add(rect(x * CELL + 1, y * CELL + 1, 1, 1));
                }
            }
        }
        let expected_area: u64 = region
            .rects()
            .iter()
            .map(|r| u64::from(r.w) * u64::from(r.h))
            .sum();
        assert_eq!(region.area(), expected_area);
        assert_eq!(Region::empty((0, 0)).area(), 0);
        assert_eq!(Region::empty(size).area(), 0);
        assert_eq!(
            Region::whole(size).area(),
            u64::from(size.0) * u64::from(size.1)
        );
        let mut buf = vec![rect(1, 2, 3, 4)];
        region.parts_into(8, &mut buf);
        assert_eq!(buf, region.parts(8));
        region.reset((32, 24), true);
        assert!(region.is_whole());
        assert_eq!(region.area(), 32 * 24);
        region.reset((32, 24), false);
        assert!(region.is_empty());
        assert_eq!(region.area(), 0);
    }

    #[test]
    fn lcm_and_align_rect_round_outward_and_clamp() {
        assert_eq!(lcm(16, 0), 16);
        assert_eq!(lcm(16, 1), 16);
        assert_eq!(lcm(CELL, 16), 16);
        assert_eq!(lcm(CELL, 12), 24);
        assert_eq!(
            align_rect(rect(0, 488, 800, 112), (16, 16), (800, 600)),
            rect(0, 480, 800, 120)
        );
        assert_eq!(
            align_rect(rect(0, 480, 800, 120), (16, 16), (800, 600)),
            rect(0, 480, 800, 120)
        );
        assert_eq!(
            align_rect(rect(0, 488, 800, 112), (1, 1), (800, 600)),
            rect(0, 488, 800, 112)
        );
        assert_eq!(
            align_rect(rect(8, 28, 16, 12), (16, 16), (32, 40)),
            rect(0, 16, 32, 24)
        );
        assert_eq!(
            align_rect(rect(8, 8, 0, 8), (16, 16), (32, 40)),
            rect(8, 8, 0, 8)
        );
    }
}
