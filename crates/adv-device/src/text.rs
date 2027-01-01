//! Font matching, immutable glyph results and a bounded raster cache. Requests
//! contain text and rendering attributes, never guest pointers or DC handles.
//! Windows uses owned GDI fonts; other hosts use system or guest supplied OpenType
//! fonts through skrifa and zeno, with fontdb providing discovery.
use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use rustc_hash::FxHashMap;

mod monochrome;
mod spacing;

mod portable;

/// Legacy text encodings used to select a font's character repertoire. Reserved
/// selectors are preserved for the native matcher, never guessed as a code page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Encoding {
    Latin,
    Automatic,
    Symbol,
    MacRoman,
    Japanese,
    Korean,
    Johab,
    SimplifiedChinese,
    TraditionalChinese,
    Greek,
    Turkish,
    Vietnamese,
    Hebrew,
    Arabic,
    Baltic,
    Cyrillic,
    Thai,
    EasternEuropean,
    Oem,
    Reserved(u8),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Precision {
    Default,
    String,
    Character,
    Stroke,
    TrueType,
    Device,
    Raster,
    PreferTrueType,
    Outline,
    ScreenOutline,
    PostScript,
    Reserved(u8),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Quality {
    Default,
    Draft,
    Proof,
    Monochrome,
    Antialiased,
    Subpixel,
    SubpixelCompatible,
    Reserved(u8),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Pitch {
    Default,
    Fixed,
    Variable,
    Reserved(u8),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Family {
    Default,
    Serif,
    SansSerif,
    Monospace,
    Script,
    Decorative,
    Reserved(u8),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClipPrecision {
    Default,
    Character,
    Stroke,
    Reserved(u8),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Clipping {
    pub precision: ClipPrecision,
    pub transform_rotation: bool,
    pub force_outline: bool,
    pub disable_association: bool,
    pub embedded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FontRequest {
    /// A platform default is selected directly, rather than guessed by face name.
    pub default: Option<DefaultFont>,
    pub face: String,
    pub height: i32,
    pub width: i32,
    /// Angles in tenths of a degree, preserving logical font matching precision.
    pub baseline_angle: i32,
    pub glyph_angle: i32,
    pub weight: i32,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
    pub encoding: Encoding,
    pub precision: Precision,
    pub clipping: Clipping,
    pub quality: Quality,
    pub pitch: Pitch,
    pub family: Family,
}
/// Installed face discovery. Families keeps the native provider's family/style
/// grouping; Faces preserves its legacy face enumeration policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontEnumeration {
    Families,
    Faces,
    /// Extended enumeration selects a character repertoire as well as a face.
    FamiliesEx(Encoding),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontKind {
    Raster,
    Vector,
    TrueType,
}
#[derive(Clone, Debug)]
pub struct FontDesign {
    pub italic: bool,
    pub bold: bool,
    pub regular: bool,
    pub nonnegative_spacing: bool,
    pub postscript_outline: bool,
    pub truetype_outline: bool,
    pub multiple_master: bool,
    pub type1: bool,
    pub digital_signature: bool,
    pub em_units: u32,
    pub cell_height: u32,
    pub average_width: u32,
}
/// Owned, neutral font data. Text characters remain Unicode until the
/// personality chooses the guest's encoding and packs its callback ABI.
#[derive(Clone, Debug)]
pub struct EnumeratedFont {
    pub font: FontRequest,
    pub metrics: TextMetrics,
    pub characters: [u16; 4],
    pub kind: FontKind,
    pub device: bool,
    pub full_name: String,
    pub style: String,
    pub script: String,
    pub design: Option<FontDesign>,
    pub signature: Option<FontSignature>,
    /// The requested family is not installed; this is the face that draws it.
    pub substitute: bool,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FontSignature {
    pub unicode: [u32; 4],
    pub codepages: [u32; 2],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DefaultFont {
    Console,
    Fixed,
    Variable,
    System,
    Device,
    SystemFixed,
    Interface,
}
#[derive(Clone, Copy, Debug)]
pub enum Horizontal {
    Left,
    Center,
    Right,
}
#[derive(Clone, Copy, Debug)]
pub enum Vertical {
    Top,
    Baseline,
    Bottom,
}
#[derive(Clone, Copy, Debug)]
pub struct TextBox {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
#[derive(Clone, Copy)]
pub struct Paint<'a> {
    pub input: TextInput<'a>,
    pub origin: Point,
    pub horizontal: Horizontal,
    pub vertical: Vertical,
    /// RGB colors resolved by the personality layer.
    pub foreground: [u8; 3],
    pub background: [u8; 3],
    pub opaque_background: bool,
    pub clip: Option<TextBox>,
    pub fill: Option<TextBox>,
}
pub const MAX_PAINT_UNITS: usize = 8192;
/// A bounded patch in logical top-down order; the original pixel format is kept.
pub struct Pixels<'a> {
    pub bounds: crate::surface::Rect,
    pub pitch: u32,
    pub format: crate::surface::PixelFormat,
    pub bytes: &'a mut [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Character {
    Unicode(u32),
    Encoded(u32),
    GlyphIndex(u32),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GlyphFormat {
    Metrics,
    Monochrome,
    QuadraticOutline,
    CubicOutline,
    Gray2,
    Gray4,
    Gray8,
}
/// Signed 16.16 fixed point in row-major order, applied to glyph coordinates as
/// row vectors (x' = x*xx + y*yx, y' = x*xy + y*yy). This retains the exact caller
/// transform without float round trips or backend-specific structure layouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Transform {
    pub xx: i32,
    pub xy: i32,
    pub yx: i32,
    pub yy: i32,
}
impl Transform {
    pub const IDENTITY: Self = Self {
        xx: 65536,
        xy: 0,
        yx: 0,
        yy: 65536,
    };
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GlyphRequest {
    pub character: Character,
    pub format: GlyphFormat,
    pub hinted: bool,
    pub transform: Transform,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlyphMetrics {
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub advance_x: i16,
    pub advance_y: i16,
}

/// Integer logical spacing: left bearing, black width and right bearing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbcWidths {
    pub left: i32,
    pub ink: u32,
    pub right: i32,
}

/// Coverage of the selected face, without linked-font fallback.
pub struct FontCoverage {
    pub flags: u32,
    pub glyphs: u32,
    pub ranges: Vec<(u16, u16)>,
}

/// Owned optional placement arrays; initialized values preserve native partial writes.
pub struct PlacementBuffers {
    pub text: Option<Vec<u16>>,
    pub encoded_text: Option<Vec<u8>>,
    pub order: Option<Vec<u32>>,
    pub advances: Option<Vec<i32>>,
    pub caret: Option<Vec<i32>>,
    pub classes: Option<Vec<u8>>,
    pub glyphs: Option<Vec<u16>>,
    pub capacity: u32,
    pub max_fit: i32,
}
pub struct Placement {
    pub extent: u32,
    pub buffers: Option<PlacementBuffers>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Curve {
    Line(Vec<Point>),
    Quadratic(Vec<Point>),
    Cubic(Vec<Point>),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contour {
    pub start: Point,
    pub curves: Vec<Curve>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GlyphData {
    None,
    Bitmap(Vec<u8>),
    Outline(Vec<Contour>),
}
impl GlyphData {
    fn cache_bytes(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Bitmap(bytes) => bytes.len(),
            Self::Outline(contours) => {
                contours.capacity() * std::mem::size_of::<Contour>()
                    + contours
                        .iter()
                        .map(|contour| {
                            contour.curves.capacity() * std::mem::size_of::<Curve>()
                                + contour
                                    .curves
                                    .iter()
                                    .map(|curve| {
                                        let points = match curve {
                                            Curve::Line(p)
                                            | Curve::Quadratic(p)
                                            | Curve::Cubic(p) => p,
                                        };
                                        points.capacity() * std::mem::size_of::<Point>()
                                    })
                                    .sum::<usize>()
                        })
                        .sum::<usize>()
            }
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Glyph {
    pub metrics: GlyphMetrics,
    pub required_bytes: u32,
    pub data: GlyphData,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextMetrics {
    pub height: i32,
    pub ascent: i32,
    pub descent: i32,
    pub internal_leading: i32,
    pub external_leading: i32,
    pub average_width: i32,
    pub maximum_width: i32,
    pub weight: i32,
    pub overhang: i32,
    pub aspect_x: i32,
    pub aspect_y: i32,
    pub first_character: u8,
    pub last_character: u8,
    pub default_character: u8,
    pub break_character: u8,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
    pub variable_pitch: bool,
    pub vector: bool,
    pub outline: bool,
    pub device: bool,
    pub family: Family,
    pub encoding: Encoding,
}
/// Outline-font design metrics in the realized font's logical coordinate space.
/// Typographic ascent/descent are independent of the cell metrics above. Names
/// remain Unicode; a personality chooses its encoding and structure layout.
#[derive(Clone, Debug)]
pub struct OutlineMetrics {
    pub text: TextMetrics,
    pub panose: [u8; 10],
    pub selection: u32,
    pub embedding: u32,
    pub caret_rise: i32,
    pub caret_run: i32,
    pub italic_angle: i32,
    pub em_units: u32,
    pub ascent: i32,
    pub descent: i32,
    pub line_gap: u32,
    pub cap_height: u32,
    pub x_height: u32,
    pub bounds: TextBox,
    pub mac_ascent: i32,
    pub mac_descent: i32,
    pub mac_line_gap: u32,
    pub minimum_ppem: u32,
    pub subscript_size: Point,
    pub subscript_offset: Point,
    pub superscript_size: Point,
    pub superscript_offset: Point,
    pub strikeout_size: u32,
    pub strikeout_position: i32,
    pub underline_size: i32,
    pub underline_position: i32,
    /// Family, face, style and full names from the same selected outline font.
    pub names: [String; 4],
}
/// Explicitly counted units. Encoded bytes follow the selected font repertoire;
/// UTF-16 keeps surrogate pairs and embedded zero units intact.
#[derive(Clone, Copy)]
pub enum TextInput<'a> {
    Encoded(&'a [u8]),
    Unicode(&'a [u16]),
}
/// The characters of counted UTF-16, each unpaired surrogate as one of its own.
pub fn characters(units: &[u16]) -> impl Iterator<Item = u32> + '_ {
    char::decode_utf16(units.iter().copied())
        .map(|character| character.map_or_else(|e| u32::from(e.unpaired_surrogate()), u32::from))
}
/// Whether cutting `units` before index `at` separates a surrogate pair.
pub fn splits_pair(units: &[u16], at: usize) -> bool {
    at > 0
        && matches!(
            units.get(at - 1..=at),
            Some([0xd800..=0xdbff, 0xdc00..=0xdfff])
        )
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextExtent {
    pub width: i32,
    pub height: i32,
}
/// A Unicode pair and its signed advance adjustment in logical font units.
/// This is a backend result, not a packed guest KERNINGPAIR structure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KerningPair {
    pub first: u16,
    pub second: u16,
    pub adjustment: i32,
}
pub const MAX_KERNING_PAIRS: u32 = 1024 * 1024;
/// The actual portable face and rendering size, for reproducible references.
/// This reports the selected bytes, including a registered guest resource.
#[derive(Clone, Debug, PartialEq)]
pub struct FontResolution {
    pub family: String,
    pub source: String,
    pub face_index: u32,
    pub sha256: String,
    pub font_bytes: usize,
    pub glyph_index: u32,
    pub default_glyph: bool,
    pub em_pixels: f32,
    pub cell_pixels: i32,
    pub horizontal_scale: f32,
    pub profile_sha256: Option<String>,
    pub backend: &'static str,
}
/// Installed files and replacements for missing standard families. Each target
/// lists the physical family's legacy names, including localized spellings.
pub struct FontReplacements {
    pub files: Vec<std::path::PathBuf>,
    pub families: Vec<(Vec<String>, Vec<String>)>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub fonts: usize,
    pub glyphs: usize,
    pub bytes: usize,
    pub hits: u64,
}
#[derive(Debug, PartialEq, Eq)]
pub enum TextError {
    Unavailable,
    Font(String),
    Glyph(String),
}
impl std::fmt::Display for TextError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => f.write_str("No font backend is available on this host"),
            Self::Font(message) | Self::Glyph(message) => f.write_str(message),
        }
    }
}

/// O(1) amortized LRU map backed by an indexed doubly-linked list and a hash map.
pub(crate) struct LruCache<K, V> {
    index: FxHashMap<K, usize>,
    nodes: Vec<LruSlot<K, V>>,
    head: Option<usize>,
    tail: Option<usize>,
    free: Option<usize>,
}

enum LruSlot<K, V> {
    Occupied {
        key: K,
        value: V,
        prev: Option<usize>,
        next: Option<usize>,
    },
    Vacant {
        next_free: Option<usize>,
    },
}

impl<K, V> Default for LruCache<K, V> {
    fn default() -> Self {
        Self {
            index: FxHashMap::default(),
            nodes: Vec::new(),
            head: None,
            tail: None,
            free: None,
        }
    }
}

impl<K, V> LruCache<K, V> {
    pub(crate) fn len(&self) -> usize {
        self.index.len()
    }

    pub(crate) fn clear(&mut self) {
        self.index.clear();
        self.nodes.clear();
        self.head = None;
        self.tail = None;
        self.free = None;
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.nodes.iter().filter_map(|slot| match slot {
            LruSlot::Occupied { value, .. } => Some(value),
            LruSlot::Vacant { .. } => None,
        })
    }

    fn unlink(&mut self, idx: usize) {
        let (prev, next) = match &mut self.nodes[idx] {
            LruSlot::Occupied { prev, next, .. } => (prev.take(), next.take()),
            LruSlot::Vacant { .. } => unreachable!(),
        };
        if let Some(p) = prev {
            match &mut self.nodes[p] {
                LruSlot::Occupied { next: p_next, .. } => *p_next = next,
                LruSlot::Vacant { .. } => unreachable!(),
            }
        } else {
            self.head = next;
        }
        if let Some(n) = next {
            match &mut self.nodes[n] {
                LruSlot::Occupied { prev: n_prev, .. } => *n_prev = prev,
                LruSlot::Vacant { .. } => unreachable!(),
            }
        } else {
            self.tail = prev;
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        match &mut self.nodes[idx] {
            LruSlot::Occupied { prev, next, .. } => {
                *prev = None;
                *next = old_head;
            }
            LruSlot::Vacant { .. } => unreachable!(),
        }
        if let Some(h) = old_head {
            match &mut self.nodes[h] {
                LruSlot::Occupied { prev, .. } => *prev = Some(idx),
                LruSlot::Vacant { .. } => unreachable!(),
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.push_front(idx);
    }
}

impl<K: Eq + Hash, V> LruCache<K, V> {
    pub(crate) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.index.contains_key(key)
    }

    pub(crate) fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let &idx = self.index.get(key)?;
        match &self.nodes[idx] {
            LruSlot::Occupied { value, .. } => Some(value),
            LruSlot::Vacant { .. } => unreachable!(),
        }
    }

    pub(crate) fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let &idx = self.index.get(key)?;
        self.move_to_front(idx);
        match &self.nodes[idx] {
            LruSlot::Occupied { value, .. } => Some(value),
            LruSlot::Vacant { .. } => unreachable!(),
        }
    }

    pub(crate) fn get_key_value<Q>(&mut self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let &idx = self.index.get(key)?;
        self.move_to_front(idx);
        match &self.nodes[idx] {
            LruSlot::Occupied { key, value, .. } => Some((key, value)),
            LruSlot::Vacant { .. } => unreachable!(),
        }
    }

    pub(crate) fn insert(&mut self, key: K, value: V) -> Option<V>
    where
        K: Clone,
    {
        if let Some(&idx) = self.index.get(&key) {
            let old = match &mut self.nodes[idx] {
                LruSlot::Occupied { value: slot, .. } => std::mem::replace(slot, value),
                LruSlot::Vacant { .. } => unreachable!(),
            };
            self.move_to_front(idx);
            return Some(old);
        }
        let idx = if let Some(slot_idx) = self.free {
            self.free = match self.nodes[slot_idx] {
                LruSlot::Vacant { next_free } => next_free,
                LruSlot::Occupied { .. } => unreachable!(),
            };
            self.nodes[slot_idx] = LruSlot::Occupied {
                key: key.clone(),
                value,
                prev: None,
                next: None,
            };
            slot_idx
        } else {
            let slot_idx = self.nodes.len();
            self.nodes.push(LruSlot::Occupied {
                key: key.clone(),
                value,
                prev: None,
                next: None,
            });
            slot_idx
        };
        self.index.insert(key, idx);
        self.push_front(idx);
        None
    }

    pub(crate) fn pop_lru(&mut self) -> Option<(K, V)> {
        let idx = self.tail?;
        self.unlink(idx);
        let next_free = self.free;
        let LruSlot::Occupied { key, value, .. } =
            std::mem::replace(&mut self.nodes[idx], LruSlot::Vacant { next_free })
        else {
            unreachable!();
        };
        self.free = Some(idx);
        self.index.remove(&key);
        Some((key, value))
    }

    pub(crate) fn retain(&mut self, mut pred: impl FnMut(&K, &V) -> bool) {
        let mut cur = self.head;
        while let Some(idx) = cur {
            let (keep, next) = match &self.nodes[idx] {
                LruSlot::Occupied {
                    key, value, next, ..
                } => (pred(key, value), *next),
                LruSlot::Vacant { .. } => unreachable!(),
            };
            if !keep {
                self.unlink(idx);
                let next_free = self.free;
                let LruSlot::Occupied { key, .. } =
                    std::mem::replace(&mut self.nodes[idx], LruSlot::Vacant { next_free })
                else {
                    unreachable!();
                };
                self.free = Some(idx);
                self.index.remove(&key);
            }
            cur = next;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct GlyphKey(Arc<FontRequest>, GlyphRequest);

trait GlyphLookup {
    fn glyph_key(&self) -> (&FontRequest, GlyphRequest);
}

impl PartialEq for dyn GlyphLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.glyph_key() == other.glyph_key()
    }
}

impl Eq for dyn GlyphLookup + '_ {}

impl Hash for dyn GlyphLookup + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.glyph_key().hash(state);
    }
}

impl GlyphLookup for GlyphKey {
    fn glyph_key(&self) -> (&FontRequest, GlyphRequest) {
        (&self.0, self.1)
    }
}

impl GlyphLookup for (&FontRequest, GlyphRequest) {
    fn glyph_key(&self) -> (&FontRequest, GlyphRequest) {
        (self.0, self.1)
    }
}

impl<'a> Borrow<dyn GlyphLookup + 'a> for GlyphKey {
    fn borrow(&self) -> &(dyn GlyphLookup + 'a) {
        self
    }
}

#[derive(Default)]
pub struct Text {
    overrides: Overrides,
    /// The override targets by [`family_key`].
    override_index: BTreeMap<String, String>,

    fonts: LruCache<Arc<FontRequest>, portable::Font>,

    backend: portable::Backend,

    glyphs: LruCache<GlyphKey, Arc<Glyph>>,
    bytes: usize,
    hits: u64,
    /// Snapshots by requested face, mode and language. Cleared with realized
    /// fonts while any callbacks in progress retain their snapshot.
    enumerations: std::sync::Mutex<Vec<(Enumerated, Arc<[EnumeratedFont]>)>>,
    /// Families requested that no face or catalog replacement provides.
    unresolved: std::collections::BTreeSet<String>,
}
/// How many unresolved families a text owner keeps.
const UNRESOLVED_CAPACITY: usize = 32;
type Enumerated = (Option<String>, FontEnumeration, Option<&'static str>);

/// Explicit host font substitutions and text paint quality. Guest outline formats remain unchanged.
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    pub families: BTreeMap<String, String>,
    pub antialiased: Option<bool>,
}
/// Every family name, in each language, of the faces of the font file at
/// `path`, read as an installed file is; none for a missing or incomplete
/// file.
pub fn font_file_families(path: &std::path::Path) -> Vec<String> {
    portable::file_families(path)
}
/// The name a family override matches, as GDI matches family names:
/// ignoring case and the `@` of a vertical face.
pub fn family_key(face: &str) -> String {
    face.strip_prefix('@').unwrap_or(face).to_lowercase()
}
impl Overrides {
    /// The override targets by [`family_key`].
    pub fn index(&self) -> BTreeMap<String, String> {
        self.families
            .iter()
            .map(|(name, target)| (family_key(name), target.clone()))
            .collect()
    }
    /// The face `face` is replaced with under `index`: a vertical face's
    /// replacement is the target's vertical face.
    pub fn target(index: &BTreeMap<String, String>, face: &str) -> Option<String> {
        let target = index.get(&family_key(face))?;
        Some(if face.starts_with('@') && !target.starts_with('@') {
            format!("@{target}")
        } else {
            target.clone()
        })
    }
    /// `request` with its family replaced once. Font creation already
    /// replaced the family of most requests, so a face that is itself a
    /// target stays: overrides never chain, as in DirectWrite.
    fn apply(&self, index: &BTreeMap<String, String>, request: &FontRequest) -> FontRequest {
        let mut result = request.clone();
        let key = family_key(&request.face);
        if !index.values().any(|target| family_key(target) == key)
            && let Some(face) = Self::target(index, &request.face)
        {
            result.face = face;
            result.default = None;
        }
        if let Some(smooth) = self.antialiased {
            result.quality = if smooth {
                Quality::Antialiased
            } else {
                Quality::Monochrome
            };
        }
        result
    }
}

/// A neutral, process-local font-data resource. Never a native or guest handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FontResourceId(u64);
pub const MAX_FONT_RESOURCES: usize = 64;
pub const MAX_FONT_RESOURCE_BYTES: usize = 64 * 1024 * 1024;
/// Each cached native font owns a font and a private measurement DC. Glyph
/// results are immutable and remain valid after the native owner is evicted.
pub const FONT_CACHE_CAPACITY: usize = 128;
/// Start the installed-font scan before the guest first needs it.
pub fn prefetch_system_fonts() {
    portable::prefetch_system_fonts();
}
/// The installed families that guest renderers can use, sorted, as a font
/// menu lists them.
pub fn system_font_families() -> Vec<String> {
    portable::system_font_families()
}
/// Immutable data of one realized OpenType face, including its TTC index.
#[derive(Clone)]
pub struct FontFile {
    pub data: FontData,
    pub index: u32,
}
/// Immutable font file bytes that several owners can share.
pub type FontData = Arc<dyn AsRef<[u8]> + Send + Sync>;
impl FontFile {
    /// The selected sfnt item starts at its TTC directory offset.
    pub fn item_offset(&self) -> usize {
        let bytes = self.data.as_ref().as_ref();
        if bytes.starts_with(b"ttcf") {
            let at = 12 + self.index as usize * 4;
            u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
        } else {
            0
        }
    }
    pub fn table(&self, tag: [u8; 4]) -> Option<&[u8]> {
        let bytes = self.data.as_ref().as_ref();
        let at = self.item_offset();
        let count = u16::from_be_bytes(bytes.get(at + 4..at + 6)?.try_into().ok()?) as usize;
        for entry in bytes
            .get(at + 12..at + 12 + count * 16)?
            .as_chunks::<16>()
            .0
            .iter()
        {
            if entry[..4] == tag {
                let offset = u32::from_be_bytes(entry[8..12].try_into().unwrap()) as usize;
                let len = u32::from_be_bytes(entry[12..16].try_into().unwrap()) as usize;
                return bytes.get(offset..offset + len);
            }
        }
        None
    }
}
impl Text {
    /// Realize a face addressed by owned resource data rather than family matching.
    pub fn resource_font(
        &mut self,
        id: FontResourceId,
        index: u32,
        height: i32,
        simulations: u32,
    ) -> Result<FontRequest, TextError> {
        let request = FontRequest {
            face: format!("resource-{}-{index}", id.0),
            height,
            weight: if simulations & 1 != 0 { 700 } else { 400 },
            italic: simulations & 2 != 0,
            default: None,
            width: 0,
            baseline_angle: 0,
            glyph_angle: 0,
            underline: false,
            strikeout: false,
            encoding: Encoding::Automatic,
            precision: Precision::Default,
            clipping: Clipping {
                precision: ClipPrecision::Default,
                transform_rotation: false,
                force_outline: false,
                disable_association: false,
                embedded: false,
            },
            quality: Quality::Default,
            pitch: Pitch::Default,
            family: Family::Default,
        };
        if self.fonts.get(&request).is_none() {
            let font = self.backend.resource_font(id, index, &request)?;
            while self.fonts.len() >= FONT_CACHE_CAPACITY {
                self.fonts.pop_lru();
            }
            self.fonts.insert(Arc::new(request.clone()), font);
        }
        Ok(request)
    }
    pub fn font_is_linked(&mut self, request: &FontRequest) -> Result<bool, TextError> {
        Ok(self.font(request)?.is_linked())
    }
    pub fn font_file(&mut self, request: &FontRequest) -> Result<FontFile, TextError> {
        Ok(self.font(request)?.file())
    }
    pub fn signature(&mut self, request: &FontRequest) -> Result<FontSignature, TextError> {
        self.font(request)?.signature()
    }
    pub fn glyph_indices(
        &mut self,
        request: &FontRequest,
        units: &[u16],
        missing: u16,
    ) -> Result<Vec<u16>, TextError> {
        self.font(request)?.glyph_indices(units, missing)
    }
    /// The characters the font's cmap maps to glyph index `glyph`, which
    /// turns glyph-index text back into characters.
    pub fn glyph_characters(
        &mut self,
        request: &FontRequest,
        glyph: u32,
    ) -> Result<Vec<u32>, TextError> {
        self.font(request)?.glyph_characters(glyph)
    }
    pub fn char_width_info(&mut self, request: &FontRequest) -> Result<[i32; 2], TextError> {
        self.font(request)?.width_info()
    }
    pub fn simulations(&mut self, request: &FontRequest) -> Result<u32, TextError> {
        Ok(self.font(request)?.simulations())
    }
    /// Export discovery and family matching to a guest font renderer. Prefer
    /// real TrueType outlines for legacy families and require their code page.
    pub fn replacement_fonts(&self) -> Result<FontReplacements, TextError> {
        self.backend.replacement_fonts()
    }
    /// Prefer the catalog's substitutes when the requested family is missing.
    pub fn set_font_replacements(&mut self, replacements: &FontReplacements) {
        self.invalidate_fonts();
        self.backend.replacements = replacements
            .families
            .iter()
            .filter_map(|(aliases, targets)| targets.first().map(|target| (aliases, target)))
            .flat_map(|(aliases, target)| {
                aliases
                    .iter()
                    .map(|alias| (alias.to_lowercase(), target.clone()))
            })
            .collect();
    }
    pub fn set_overrides(&mut self, overrides: Overrides) {
        self.invalidate_fonts();
        self.override_index = overrides.index();
        self.overrides = overrides;
    }

    /// Enumerate current backend fonts without exposing a native DC or font
    /// handle. Memory resources and hidden file resources are not enumerable.
    pub fn enumerate(
        &self,
        face: Option<&str>,
        mode: FontEnumeration,
    ) -> Result<Vec<EnumeratedFont>, TextError> {
        Ok(self.enumeration_snapshot(face, mode)?.to_vec())
    }

    /// A shared snapshot for consumers that enumerate across callbacks.
    pub fn enumeration_snapshot(
        &self,
        face: Option<&str>,
        mode: FontEnumeration,
    ) -> Result<Arc<[EnumeratedFont]>, TextError> {
        let mut cache = self
            .enumerations
            .lock()
            .map_err(|_| TextError::Font("font cache lock poisoned".into()))?;
        let language = self.backend.language;
        if let Some((_, fonts)) =
            cache
                .iter()
                .find(|((known_face, known_mode, known_language), _)| {
                    known_face.as_deref() == face
                        && *known_mode == mode
                        && *known_language == language
                })
        {
            return Ok(Arc::clone(fonts));
        }
        let fonts: Arc<[_]> = self.enumerate_fonts(face, mode)?.into();
        let key = (face.map(str::to_owned), mode, language);
        cache.push((key, Arc::clone(&fonts)));
        Ok(fonts)
    }
    fn enumerate_fonts(
        &self,
        face: Option<&str>,
        mode: FontEnumeration,
    ) -> Result<Vec<EnumeratedFont>, TextError> {
        if let Some(face) = face
            && let Some(target) = Overrides::target(&self.override_index, face)
        {
            let mut fonts = self.backend.enumerate(Some(&target), mode)?;
            for font in &mut fonts {
                font.font.face = face.to_owned();
                font.substitute = true;
            }
            return Ok(fonts);
        }
        self.backend.enumerate(face, mode)
    }
    /// Install owned backend font data. Successful resource changes invalidate
    /// matching and glyph caches; immutable glyph results held by callers live on.
    pub fn add_resource(&mut self, bytes: &[u8]) -> Result<(FontResourceId, u32), TextError> {
        self.register_resource(Arc::new(bytes.to_vec()), None, false)
    }
    /// Register a file image read through the guest filesystem. The backend
    /// owns its private registration and copied data; file visibility is separate
    /// from memory resources, which are always hidden from enumeration.
    pub fn add_file_resource(
        &mut self,
        bytes: &[u8],
        enumerable: bool,
    ) -> Result<(FontResourceId, u32), TextError> {
        self.register_resource(Arc::new(bytes.to_vec()), Some(enumerable), false)
    }
    /// Register a file image that every process of the session shares. The
    /// data is not copied, and a process's own registrations take priority.
    pub fn add_shared_file_resource(
        &mut self,
        data: FontData,
        enumerable: bool,
    ) -> Result<(FontResourceId, u32), TextError> {
        self.register_resource(data, Some(enumerable), true)
    }
    fn register_resource(
        &mut self,
        data: FontData,
        file_visibility: Option<bool>,
        shared: bool,
    ) -> Result<(FontResourceId, u32), TextError> {
        let result = self
            .backend
            .add_resource(data, file_visibility.unwrap_or(false), shared)?;
        self.invalidate_fonts();
        Ok(result)
    }

    /// Unregister before retiring the cached native font references. A failed
    /// backend operation preserves the resource and all existing cache owners.
    pub fn remove_resource(&mut self, id: FontResourceId) -> Result<bool, TextError> {
        let removed = self.backend.remove_resource(id);
        if removed {
            self.invalidate_fonts();
        }
        Ok(removed)
    }
    /// Install private font data addressed only by resource handle (e.g. DirectWrite),
    /// keeping the GDI font catalog, enumeration snapshots and cached glyphs intact.
    pub fn add_direct_resource(
        &mut self,
        bytes: &[u8],
    ) -> Result<(FontResourceId, u32), TextError> {
        self.backend.add_direct_resource(bytes)
    }
    /// Remove a private direct resource and evict only its own cached entries.
    pub fn remove_direct_resource(&mut self, id: FontResourceId) -> Result<bool, TextError> {
        let removed = self.backend.remove_direct_resource(id);
        if removed {
            let prefix = format!("resource-{}-", id.0);
            self.fonts.retain(|req, _| !req.face.starts_with(&prefix));
            let bytes = &mut self.bytes;
            self.glyphs.retain(|key, glyph| {
                let keep = !key.0.face.starts_with(&prefix);
                if !keep {
                    *bytes -= glyph.data.cache_bytes();
                }
                keep
            });
        }
        Ok(removed)
    }
    /// Inspect outline metrics of raw OpenType bytes without modifying the font
    /// catalog or invalidating any caches (used by `NtGdiMakeFontDir`).
    pub fn probe_outline_metrics(
        &self,
        bytes: &[u8],
        index: u32,
        height: i32,
    ) -> Result<OutlineMetrics, TextError> {
        self.backend.probe_outline_metrics(bytes, index, height)
    }
    pub fn resource_stats(&self) -> (usize, usize) {
        self.backend.resource_stats()
    }
    /// Refresh font matching after a resource reference changes without a new
    /// backend registration (for example a personality's repeated add/remove).
    pub fn invalidate_fonts(&mut self) {
        if let Ok(enumerations) = self.enumerations.get_mut() {
            enumerations.clear();
        }
        self.fonts.clear();
        self.glyphs.clear();
        self.bytes = 0;
    }
    /// Rasterize a complete counted run with the same selected font as queries.
    pub fn paint(
        &mut self,
        request: &FontRequest,
        paint: Paint<'_>,
        pixels: Pixels<'_>,
    ) -> Result<(), TextError> {
        self.paint_inner(request, paint, pixels, None)
    }

    /// Paint real monochrome indices, including duplicate palette colours.
    pub fn paint_monochrome(
        &mut self,
        request: &FontRequest,
        paint: Paint<'_>,
        pixels: Pixels<'_>,
        palette: [[u8; 4]; 2],
    ) -> Result<(), TextError> {
        if pixels.format != crate::surface::PixelFormat::Indexed1 {
            return Err(TextError::Font(
                "monochrome text requires one-bit storage".into(),
            ));
        }
        self.paint_indexed(request, paint, pixels, &palette)
    }

    /// Draw monochrome glyphs using the DIB's original RGBQUAD table.
    pub fn paint_indexed(
        &mut self,
        request: &FontRequest,
        paint: Paint<'_>,
        pixels: Pixels<'_>,
        palette: &[[u8; 4]],
    ) -> Result<(), TextError> {
        if palette.is_empty() || palette.len() > pixels.format.colors() {
            return Err(TextError::Font("invalid text palette".into()));
        }
        self.paint_inner(request, paint, pixels, Some(palette))
    }

    fn paint_inner(
        &mut self,
        request: &FontRequest,
        paint: Paint<'_>,
        pixels: Pixels<'_>,
        palette: Option<&[[u8; 4]]>,
    ) -> Result<(), TextError> {
        // Pixels carries no color table. Passing an indexed BITMAPINFO with only
        // the direct-color masks would make GDI read beyond that native buffer.
        if pixels.format.indexed() && palette.is_none() {
            return Err(TextError::Font("indexed text requires a palette".into()));
        }
        let units = match paint.input {
            TextInput::Encoded(bytes) => bytes.len(),
            TextInput::Unicode(units) => units.len(),
        };
        if units > MAX_PAINT_UNITS {
            return Err(TextError::Font("text run exceeds paint limit".into()));
        }
        let row = u64::from(pixels.bounds.w)
            .checked_mul(u64::from(pixels.format.bits()))
            .map(|bits| bits.div_ceil(8));
        let length = pixels.pitch.checked_mul(pixels.bounds.h);
        if row.is_none_or(|row| row > u64::from(pixels.pitch))
            || length.is_none_or(|length| {
                length as usize > pixels.bytes.len() || length > 32 * 1024 * 1024
            })
            || pixels
                .bounds
                .x
                .checked_add(pixels.bounds.w)
                .is_none_or(|n| n > i32::MAX as u32)
            || pixels
                .bounds
                .y
                .checked_add(pixels.bounds.h)
                .is_none_or(|n| n > i32::MAX as u32)
            || pixels.bounds.w == 0
            || pixels.bounds.h == 0
        {
            return Err(TextError::Font("invalid text pixel storage".into()));
        }

        {
            if let Some(palette) = palette {
                monochrome::paint(self, request, paint, pixels, palette)
            } else {
                portable::paint(self, request, paint, pixels)
            }
        }
    }
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            fonts: self.font_count(),
            glyphs: self.glyphs.len(),
            bytes: self.bytes,
            hits: self.hits,
        }
    }
    fn font_count(&self) -> usize {
        self.fonts.len()
    }

    fn font(&mut self, request: &FontRequest) -> Result<&portable::Font, TextError> {
        Ok(self.font_entry(request)?.1)
    }
    fn font_entry(
        &mut self,
        request: &FontRequest,
    ) -> Result<(Arc<FontRequest>, &portable::Font), TextError> {
        if !self.fonts.contains_key(request) {
            let applied = self.overrides.apply(&self.override_index, request);
            let font = self.backend.font(&applied)?;
            if font.unresolved() && self.unresolved.len() < UNRESOLVED_CAPACITY {
                let face = applied.face.strip_prefix('@').unwrap_or(&applied.face);
                self.unresolved.insert(face.to_owned());
            }
            while self.fonts.len() >= FONT_CACHE_CAPACITY {
                self.fonts.pop_lru();
            }
            self.fonts.insert(Arc::new(request.clone()), font);
        }
        let (key, font) = self.fonts.get_key_value(request).unwrap();
        Ok((Arc::clone(key), font))
    }
    /// The families fonts were realized for that no installed face or
    /// catalog replacement provides, at most 32: what a player may supply.
    pub fn unresolved_families(&self) -> &std::collections::BTreeSet<String> {
        &self.unresolved
    }
    /// Name enumerated families in the guest UI language (a BCP 47 tag such
    /// as "zh-Hans") when a font provides it, as GDI does. Native GDI already
    /// follows the real UI language.
    pub fn set_language(&mut self, tag: &'static str) {
        self.backend.language = Some(tag);
    }
    /// The charset of the guest's ANSI code page: default and Macintosh
    /// requests realize it when a face declares it, and extended enumeration
    /// lists it first, as Windows does.
    pub fn set_ansi_encoding(&mut self, encoding: Encoding) {
        if self.backend.ansi != Some(encoding) {
            self.backend.ansi = Some(encoding);
            self.invalidate_fonts();
        }
    }
    /// Use only these discovery directories on portable hosts. This provides a
    /// deterministic font environment for comparisons; guest resources still
    /// take precedence. Default construction discovers system fonts and the
    /// additional directories in ADV_FONT_DIR (the host's path-list syntax).
    pub fn with_font_directories(directories: &[std::path::PathBuf]) -> Self {
        let mut text = Self::default();
        text.backend = portable::Backend::with_directories(directories);
        text
    }
    /// Add the fonts a Windows installation ships in `directory`, for the
    /// families no discovered host font has. Call before adding resources.
    pub fn with_windows_fonts(mut self, directory: &std::path::Path) -> Self {
        self.backend.set_windows_fonts(directory);
        self.invalidate_fonts();
        self
    }
    /// Add the font files installed on the guest machine, each with its
    /// layer, best first. Their faces take priority over the host's for the
    /// same family, after resources, and a better layer's over a worse one's
    /// whatever their weights; they never stand in for other families. A
    /// file that is missing or not a complete OpenType font adds none. Call
    /// before adding resources.
    pub fn with_installed_fonts(mut self, files: &[(std::path::PathBuf, u8)]) -> Self {
        self.backend.set_installed_fonts(files);
        self.invalidate_fonts();
        self
    }
    /// Load a pinned, isolated portable font profile and validate all files,
    /// SHA-256 hashes, collection indices and family names before returning.
    /// Production default construction uses the same profile when
    /// ADV_FONT_PROFILE is set. Guest fonts retain exact-family precedence.
    pub fn with_font_profile(path: &std::path::Path) -> Result<Self, TextError> {
        let backend = portable::Backend::with_profile(path)?;
        let mut text = Self::default();
        text.backend = backend;
        Ok(text)
    }
    /// Resolve a Unicode character using the same primary/coverage/default
    /// selection as metrics, extent and raster queries. This is diagnostic data,
    /// never a font handle or a guest pointer.
    pub fn resolved_character(
        &mut self,
        request: &FontRequest,
        code: u32,
    ) -> Result<FontResolution, TextError> {
        self.font(request)?.resolved_character(code)
    }
    /// Describe the logical font retained by the existing provider. Default
    /// requests use the same selected face/profile as measurement and drawing.
    pub fn logical_font(&mut self, request: &FontRequest) -> Result<FontRequest, TextError> {
        Ok(self.font(request)?.logical_font())
    }
    /// Realize the font as for metrics or drawing and return its paint quality.
    pub fn font_quality(&mut self, request: &FontRequest) -> Result<Quality, TextError> {
        Ok(self.font(request)?.quality())
    }
    pub fn metrics(&mut self, request: &FontRequest) -> Result<TextMetrics, TextError> {
        Ok(self.font(request)?.metrics())
    }
    pub fn outline_metrics(&mut self, request: &FontRequest) -> Result<OutlineMetrics, TextError> {
        let language = self.backend.language;
        self.font(request)?.outline_metrics(language)
    }
    /// Unicode range, default and break characters from the same realized font
    /// that owns numeric metrics and glyph rasterization. These units cannot be
    /// reconstructed by widening the encoded-byte metrics.
    pub fn unicode_metrics(
        &mut self,
        request: &FontRequest,
    ) -> Result<(TextMetrics, [u16; 4]), TextError> {
        self.font(request)?.unicode_metrics()
    }
    /// Measure the entire run with the same owned font used for glyph requests.
    /// Individual glyph advances are insufficient for a shaped or kerned run.
    pub fn extent(
        &mut self,
        request: &FontRequest,
        input: TextInput<'_>,
    ) -> Result<TextExtent, TextError> {
        self.font(request)?.extent(input)
    }
    /// Per-UTF-16-unit horizontal advances for a run, resolving the font once.
    /// Leading surrogates receive width 0 and trailing surrogates the scalar's width.
    pub fn unit_widths(
        &mut self,
        request: &FontRequest,
        units: &[u16],
    ) -> Result<Vec<i32>, TextError> {
        self.font(request)?.unit_widths(units)
    }
    /// Query the selected font's complete Unicode kerning-pair count using the
    /// same realized-font owner as metrics, extents and glyph rasterization.
    pub fn kerning_pair_count(&mut self, request: &FontRequest) -> Result<u32, TextError> {
        Ok(self.font(request)?.kerning_pairs()?.len() as u32)
    }

    /// Copy at most capacity real pairs in provider order. The native provider
    /// supports partial buffers, preserving its signed logical-unit adjustments.
    pub fn kerning_pairs(
        &mut self,
        request: &FontRequest,
        capacity: u32,
    ) -> Result<Vec<KerningPair>, TextError> {
        if capacity == 0 || capacity > MAX_KERNING_PAIRS {
            return Err(TextError::Font("invalid kerning-pair capacity".into()));
        }

        let mut pairs = self.font(request)?.kerning_pairs()?;
        pairs.truncate(capacity as usize);
        Ok(pairs)
    }

    pub fn glyph(
        &mut self,
        font: &FontRequest,
        request: GlyphRequest,
    ) -> Result<Arc<Glyph>, TextError> {
        let lookup = (font, request);
        if let Some(glyph) = self.glyphs.get(&lookup as &dyn GlyphLookup) {
            self.hits += 1;
            return Ok(Arc::clone(glyph));
        }
        let (font_key, result) = match self.font_entry(font) {
            Ok((key, realized)) => (key, realized.glyph(request)),
            Err(error) => (Arc::new(font.clone()), Err(error)),
        };
        let glyph = match result {
            Ok(glyph) => Arc::new(glyph),
            Err(error) => {
                if std::env::var_os("ADV_TEXT_DIAGNOSTICS").is_some() {
                    eprintln!(
                        "adv-text glyph failure: font={font:?} request={request:?} error={error}"
                    );
                }
                return Err(error);
            }
        };
        {
            const CACHE_BYTES: usize = 8 * 1024 * 1024;
            const CACHE_GLYPHS: usize = 4096;
            let bytes = glyph.data.cache_bytes();
            if bytes <= CACHE_BYTES {
                while self.glyphs.len() >= CACHE_GLYPHS || self.bytes + bytes > CACHE_BYTES {
                    let Some((_, evicted)) = self.glyphs.pop_lru() else {
                        break;
                    };
                    self.bytes -= evicted.data.cache_bytes();
                }
                let key = GlyphKey(font_key, request);
                if let Some(old) = self.glyphs.insert(key, Arc::clone(&glyph)) {
                    self.bytes -= old.data.cache_bytes();
                }
                self.bytes += bytes;
            }
            Ok(glyph)
        }
    }

    /// Glyph selectors belong to the selected font, without character fallback.
    pub fn glyph_widths(
        &mut self,
        font: &FontRequest,
        first: u32,
        count: u32,
        indices: Option<&[u16]>,
    ) -> Result<Vec<i32>, TextError> {
        validate_indices(count, indices)?;
        self.font(font)?.glyph_widths(first, count, indices)
    }

    pub fn glyph_abc_widths(
        &mut self,
        font: &FontRequest,
        first: u32,
        count: u32,
        indices: Option<&[u16]>,
    ) -> Result<Vec<AbcWidths>, TextError> {
        validate_indices(count, indices)?;
        if count == 0 {
            return Err(TextError::Font("empty ABC query".into()));
        }
        self.font(font)?.glyph_abc_widths(first, count, indices)
    }

    pub fn character_abc_widths(
        &mut self,
        font: &FontRequest,
        characters: &[Character],
    ) -> Result<Vec<AbcWidths>, TextError> {
        if characters.is_empty() || characters.len() > 65536 {
            return Err(TextError::Font("invalid ABC query length".into()));
        }
        self.font(font)?.character_abc_widths(characters)
    }

    pub fn unicode_ranges(&mut self, font: &FontRequest) -> Result<FontCoverage, TextError> {
        self.font(font)?.unicode_ranges()
    }

    pub fn language_info(&mut self, font: &FontRequest) -> Result<u32, TextError> {
        self.font(font)?.language_info()
    }

    pub fn placement(
        &mut self,
        font: &FontRequest,
        input: TextInput<'_>,
        maximum: i32,
        flags: u32,
        buffers: Option<PlacementBuffers>,
        ansi_codepage: u32,
    ) -> Result<Placement, TextError> {
        self.font(font)?
            .placement(input, maximum, flags, buffers, ansi_codepage)
    }
}

fn validate_indices(count: u32, indices: Option<&[u16]>) -> Result<(), TextError> {
    if count > 65536 || indices.is_some_and(|indices| indices.len() != count as usize) {
        Err(TextError::Font("invalid glyph query length".into()))
    } else {
        Ok(())
    }
}

impl Drop for Text {
    fn drop(&mut self) {
        // Restore/delete cached selections before the resource owners retire.
        self.invalidate_fonts();
    }
}

#[cfg(test)]
mod lru_tests {
    use super::*;

    #[test]
    fn lru_evicts_oldest_entries_and_reuses_slots() {
        let mut cache = LruCache::default();
        cache.insert(1u32, "a");
        cache.insert(2, "b");
        cache.insert(3, "c");
        // Touch 1 so 2 becomes the least-recently-used entry.
        assert_eq!(cache.get(&1), Some(&"a"));
        assert_eq!(cache.pop_lru(), Some((2, "b")));
        assert_eq!(cache.len(), 2);
        // Re-insert reuses freelist slot and becomes MRU.
        cache.insert(4, "d");
        assert_eq!(cache.pop_lru(), Some((3, "c")));
        assert_eq!(cache.pop_lru(), Some((1, "a")));
        assert_eq!(cache.pop_lru(), Some((4, "d")));
        assert_eq!(cache.pop_lru(), None);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn lru_retain_preserves_recency_order() {
        let mut cache = LruCache::default();
        for i in 0..8u32 {
            cache.insert(i, i * 10);
        }
        cache.get(&1);
        cache.retain(|k, _| k % 2 == 1);
        assert_eq!(cache.len(), 4);
        assert_eq!(cache.pop_lru(), Some((3, 30)));
        assert_eq!(cache.pop_lru(), Some((5, 50)));
        assert_eq!(cache.pop_lru(), Some((7, 70)));
        assert_eq!(cache.pop_lru(), Some((1, 10)));
    }

    // spec: DEV-FONT-2
    #[test]
    fn font_and_glyph_caches_evict_lru_instead_of_clearing() {
        let fixture = include_bytes!("../tests/fixtures/font-resource.ttf");
        let mut text = Text::with_font_directories(&[]);
        text.add_file_resource(fixture, true).unwrap();

        let make_font = |height: i32| FontRequest {
            default: None,
            face: "ADV Resource Fixture".into(),
            height,
            width: 0,
            baseline_angle: 0,
            glyph_angle: 0,
            weight: 400,
            italic: false,
            underline: false,
            strikeout: false,
            encoding: Encoding::Latin,
            precision: Precision::Default,
            clipping: Clipping {
                precision: ClipPrecision::Default,
                transform_rotation: false,
                force_outline: false,
                disable_association: false,
                embedded: false,
            },
            quality: Quality::Antialiased,
            pitch: Pitch::Default,
            family: Family::Default,
        };

        // Populate FONT_CACHE_CAPACITY + 10 distinct fonts, keeping height=-10 hot.
        let hot = make_font(-10);
        text.metrics(&hot).unwrap();
        for i in 1..=(FONT_CACHE_CAPACITY as i32 + 10) {
            text.metrics(&make_font(-10 - i)).unwrap();
            if i % 16 == 0 {
                text.metrics(&hot).unwrap();
            }
        }
        assert_eq!(
            text.stats().fonts,
            FONT_CACHE_CAPACITY,
            "font cache must evict single LRU entries rather than clearing"
        );
        assert!(
            text.fonts.contains_key(&hot),
            "recently used font must stay resident across capacity eviction"
        );
        assert!(
            !text.fonts.contains_key(&make_font(-11)),
            "oldest untouched font must be evicted"
        );

        // Glyph cache: push past 4096 glyphs by combining multiple heights and characters,
        // keeping one hot glyph touched, and verify no full-cache wipe occurs.
        let hot_req = GlyphRequest {
            character: Character::Unicode(b'A' as u32),
            format: GlyphFormat::Metrics,
            hinted: true,
            transform: Transform::IDENTITY,
        };
        text.glyph(&hot, hot_req).unwrap();
        let mut inserted = 1usize;
        'outer: for h in 1..=80i32 {
            let f = make_font(-20 - h);
            for ch in 32u32..96u32 {
                text.glyph(
                    &f,
                    GlyphRequest {
                        character: Character::Unicode(ch),
                        format: GlyphFormat::Metrics,
                        hinted: true,
                        transform: Transform::IDENTITY,
                    },
                )
                .unwrap();
                inserted += 1;
                if inserted.is_multiple_of(256) {
                    text.glyph(&hot, hot_req).unwrap();
                }
                if inserted >= 4120 {
                    break 'outer;
                }
            }
        }
        assert_eq!(
            text.stats().glyphs,
            4096,
            "glyph cache must stay at 4096 via LRU eviction instead of wiping to 1"
        );
        let hits_before = text.stats().hits;
        text.glyph(&hot, hot_req).unwrap();
        assert_eq!(
            text.stats().hits,
            hits_before + 1,
            "hot glyph must remain cached after LRU eviction"
        );
    }

    // spec: DEV-FONT-1 DEV-FONT-2
    #[test]
    fn direct_resources_and_probe_do_not_invalidate_cached_fonts_or_glyphs() {
        let single = include_bytes!("../tests/fixtures/font-resource.ttf");
        let collection = include_bytes!("../tests/fixtures/font-resource.ttc");
        let mut text = Text::with_font_directories(&[]);
        text.add_file_resource(single, true).unwrap();

        let req = FontRequest {
            default: None,
            face: "ADV Resource Fixture".into(),
            height: -24,
            width: 0,
            baseline_angle: 0,
            glyph_angle: 0,
            weight: 400,
            italic: false,
            underline: false,
            strikeout: false,
            encoding: Encoding::Latin,
            precision: Precision::Default,
            clipping: Clipping {
                precision: ClipPrecision::Default,
                transform_rotation: false,
                force_outline: false,
                disable_association: false,
                embedded: false,
            },
            quality: Quality::Antialiased,
            pitch: Pitch::Default,
            family: Family::Default,
        };
        let glyph_req = GlyphRequest {
            character: Character::Unicode(b'A' as u32),
            format: GlyphFormat::Gray8,
            hinted: true,
            transform: Transform::IDENTITY,
        };
        text.glyph(&req, glyph_req).unwrap();
        let before = text.stats();
        assert_eq!((before.fonts, before.glyphs), (1, 1));

        // probe_outline_metrics must not touch caches or resource counts.
        let probed = text.probe_outline_metrics(collection, 0, 100).unwrap();
        assert!(probed.em_units > 0);
        assert_eq!(text.stats(), before);
        assert_eq!(text.resource_stats().0, 1);

        // add_direct_resource / remove_direct_resource must preserve existing GDI caches.
        let (direct_id, count) = text.add_direct_resource(collection).unwrap();
        assert!(count >= 1);
        assert_eq!(text.stats(), before);
        let dwrite_req = text.resource_font(direct_id, 0, -16, 0).unwrap();
        text.glyph(
            &dwrite_req,
            GlyphRequest {
                character: Character::GlyphIndex(1),
                format: GlyphFormat::Gray8,
                hinted: true,
                transform: Transform::IDENTITY,
            },
        )
        .unwrap();
        assert_eq!(text.stats().fonts, 2);
        assert_eq!(text.stats().glyphs, 2);

        assert!(text.remove_direct_resource(direct_id).unwrap());
        assert_eq!(text.stats().fonts, 1);
        assert_eq!(text.stats().glyphs, 1);
        let hits = text.stats().hits;
        text.glyph(&req, glyph_req).unwrap();
        assert_eq!(text.stats().hits, hits + 1);
    }
}
