//! Portable OpenType adapter. Discovery, parsing/hinting and rasterization are
//! delegated to fontdb, skrifa and zeno respectively. No guest ABI is stored here.
use super::*;
use fontdb::{Database, FaceInfo, ID, Source, Style};
use skrifa::{
    FontRef, GlyphId, MetadataProvider,
    instance::{Location, LocationRef, Size},
    outline::{DrawSettings, HintingInstance, OutlinePen, Target},
    raw::{
        TableProvider,
        tables::gsub::{SingleSubst, SubstitutionSubtables},
    },
};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::UNIX_EPOCH,
};
use zeno::{Command, Vector};

#[cfg(target_vendor = "apple")]
mod apple;
mod discovery;
mod enumeration;
mod placement;
mod profile;
mod quadratic;
mod queries;
mod replacements;
mod synthesis;

// System TTCs such as PingFang exceed the guest font-resource budget.
const MAX_SYSTEM_FONT_BYTES: usize = 128 * 1024 * 1024;
const FACE_CACHE_CAPACITY: usize = 128;
const RESOLVED_CACHE_CAPACITY: usize = 4096;
const MISSING_CODES_CAPACITY: usize = 4096;
const FILE_COVERAGE_CAPACITY: usize = 1024;

type FontBytes = Arc<dyn AsRef<[u8]> + Send + Sync>;

/// Compact Unicode coverage summary for one face's cmap, allowing fallback
/// candidate filtering without reading full font files from disk.
struct FaceCoverage {
    is_symbol: bool,
    /// Sorted, non-overlapping inclusive ranges `(start, end)` of Unicode scalars
    /// mapped to a non-zero GlyphId.
    ranges: Vec<(u32, u32)>,
}

impl FaceCoverage {
    fn empty() -> Self {
        Self {
            is_symbol: false,
            ranges: Vec::new(),
        }
    }

    fn from_font(font: &FontRef<'_>) -> Self {
        let charmap = font.charmap();
        let is_symbol = charmap.is_symbol();
        let mut codes: Vec<u32> = charmap
            .mappings()
            .filter_map(|(code, glyph)| (glyph.to_u32() != 0).then_some(code))
            .collect();
        codes.sort_unstable();
        codes.dedup();
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        for code in codes {
            if let Some((_, end)) = ranges.last_mut()
                && *end + 1 == code
            {
                *end = code;
            } else {
                ranges.push((code, code));
            }
        }
        Self { is_symbol, ranges }
    }

    fn contains(&self, code: u32) -> bool {
        let idx = self.ranges.partition_point(|&(_, end)| end < code);
        self.ranges
            .get(idx)
            .is_some_and(|&(start, _)| start <= code)
    }
}

type FileCoverageKey = (PathBuf, u64, u128);
type FileCoverageCache = LruCache<FileCoverageKey, Arc<[Arc<FaceCoverage>]>>;

static FILE_COVERAGE: OnceLock<Mutex<FileCoverageCache>> = OnceLock::new();

fn file_coverage_cache() -> &'static Mutex<FileCoverageCache> {
    FILE_COVERAGE.get_or_init(|| Mutex::new(LruCache::default()))
}

#[derive(Default)]
struct FaceStore {
    faces: LruCache<ID, Arc<Face>>,
    files: BTreeMap<PathBuf, FontBytes>,
    file_order: VecDeque<PathBuf>,
    file_bytes: usize,
    coverage: HashMap<ID, Arc<FaceCoverage>>,
    file_coverages: HashMap<PathBuf, Arc<[Arc<FaceCoverage>]>>,
    missing_codes: LruCache<u32, ()>,
    legacy_families: BTreeMap<ID, Vec<String>>,
    enumeration_spans: BTreeMap<ID, (u16, u16)>,
    #[cfg(target_vendor = "apple")]
    core_descriptors: BTreeMap<ID, Option<apple::CoreDescriptor>>,
}
#[derive(Clone)]
struct Resource {
    faces: Vec<ID>,
    bytes: usize,
    enumerable: bool,
    /// Registered for every process of the session rather than this one.
    /// A process's own registrations take priority over shared ones.
    shared: bool,
}
struct DirectResource {
    faces: Vec<Arc<Face>>,
    bytes: usize,
}
#[derive(Default)]
pub(super) struct Backend {
    database: OnceLock<Result<Discovery, String>>,
    directories: Option<Vec<PathBuf>>,
    profile_path: Option<PathBuf>,
    pub(super) replacements: BTreeMap<String, String>,
    /// Fonts the Windows installation ships (Tahoma, Marlett, Symbol...).
    /// They fill only families the host lacks; a profile ignores them.
    windows: Option<PathBuf>,
    /// Font files installed on the guest machine, with their layers. Their
    /// faces outrank the host's after resources; a profile ignores them.
    installed: Vec<(PathBuf, u8)>,
    resources: BTreeMap<FontResourceId, Resource>,
    direct_resources: BTreeMap<FontResourceId, DirectResource>,
    /// BCP 47 tag of the guest UI language, which names enumerated families.
    pub(super) language: Option<&'static str>,
    /// The charset of the guest's ANSI code page, which DEFAULT_CHARSET
    /// requests realize; Western when unset.
    pub(super) ansi: Option<Encoding>,
    next_resource: u64,
    resource_bytes: usize,
    store: Arc<Mutex<FaceStore>>,
}
/// Installed fonts are scanned once per process; a backend's resources copy
/// the shared database on first change.
static SYSTEM_FONTS: OnceLock<Arc<Database>> = OnceLock::new();
static DIRECTORY_FONTS: Mutex<BTreeMap<PathBuf, Arc<Database>>> = Mutex::new(BTreeMap::new());
static SYSTEM_WITH_WINDOWS: Mutex<BTreeMap<PathBuf, Arc<Database>>> = Mutex::new(BTreeMap::new());
/// A file's path with the length and modification time it was read at, so a
/// file the guest replaces is read again.
type FileStamp = (PathBuf, u64, u128);
/// An installed font file's faces, as last read.
type FileFaces = (FileStamp, Arc<[FaceInfo]>);
/// The faces of each installed font file, by its last stamp.
static INSTALLED_FILES: Mutex<BTreeMap<PathBuf, FileFaces>> = Mutex::new(BTreeMap::new());
/// A discovery database with its installed faces' layers.
type Layered = (Arc<Database>, BTreeMap<ID, u8>);
/// What a layered discovery was built from: the Windows directory and the
/// installed files' stamps and layers.
type LayeredKey = (Option<PathBuf>, Vec<(FileStamp, u8)>);
/// System discovery layered with the installed files of the latest sets.
static SYSTEM_WITH_INSTALLED: Mutex<Vec<(LayeredKey, Layered)>> = Mutex::new(Vec::new());
const LAYERED_CAPACITY: usize = 4;
/// Where installed faces rank among a family's sources: after a process's
/// own resources (0) and the session's (1), each layer in turn, then host
/// and Windows-layer faces.
const INSTALLED_TIER: u8 = 2;

fn file_stamp(path: &std::path::Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some((path.to_owned(), meta.len(), mtime))
}

/// Whether a parsed face has the tables every measurement reads.
fn complete(font: &FontRef<'_>) -> bool {
    font.head().is_ok_and(|head| head.units_per_em() != 0)
        && font.maxp().is_ok()
        && font.hmtx().is_ok()
}

/// The faces of an installed font file, sourced from the file, with its
/// stamp. A missing file, one over the system file limit or one with an
/// incomplete face has none, as a guest resource would be refused.
fn installed_faces(path: &std::path::Path) -> Option<FileFaces> {
    let stamp = file_stamp(path)?;
    if stamp.1 > MAX_SYSTEM_FONT_BYTES as u64 {
        return None;
    }
    let mut files = INSTALLED_FILES.lock().ok()?;
    if let Some((known, faces)) = files.get(path)
        && *known == stamp
    {
        return (!faces.is_empty()).then(|| (stamp, Arc::clone(faces)));
    }
    let data: FontBytes = Arc::new(std::fs::read(path).ok()?);
    let mut probe = Database::new();
    let ids = probe.load_font_source(Source::Binary(data));
    let valid = !ids.is_empty()
        && ids.iter().all(|&id| {
            probe.with_face_data(id, |data, index| {
                FontRef::from_index(data, index).is_ok_and(|font| complete(&font))
            }) == Some(true)
        });
    let faces: Arc<[FaceInfo]> = if valid {
        probe
            .faces()
            .cloned()
            .map(|mut face| {
                face.source = Source::File(path.to_owned());
                face
            })
            .collect()
    } else {
        Arc::new([])
    };
    files.insert(path.to_owned(), (stamp.clone(), Arc::clone(&faces)));
    (!faces.is_empty()).then_some((stamp, faces))
}

/// Every family name, in each language, of an installed font file's faces.
pub(super) fn file_families(path: &std::path::Path) -> Vec<String> {
    installed_faces(path)
        .into_iter()
        .flat_map(|(_, faces)| {
            faces
                .iter()
                .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `host` followed by the installed faces and the Windows faces for
/// families neither has, and the installed faces' layers. Host faces keep
/// their order, so fallback for families no layer has stays the host's.
fn layered(
    host: &Database,
    installed: &[(Arc<[FaceInfo]>, u8)],
    windows: Option<&Database>,
) -> Layered {
    let mut database = host.clone();
    let ids = installed
        .iter()
        .flat_map(|(faces, layer)| faces.iter().map(move |face| (face, *layer)))
        .map(|(face, layer)| (database.push_face_info(face.clone()), layer))
        .collect();
    if let Some(windows) = windows {
        fill_gaps_into(&mut database, windows);
    }
    (Arc::new(database), ids)
}

fn directory_fonts(
    catalogs: &mut BTreeMap<PathBuf, Arc<Database>>,
    directory: &std::path::Path,
) -> Arc<Database> {
    catalogs
        .entry(directory.to_owned())
        .or_insert_with(|| {
            let mut db = Database::new();
            db.load_fonts_dir(directory);
            Arc::new(db)
        })
        .clone()
}

/// Append the faces of `windows` whose families `host` has none of. Host
/// faces keep their IDs and come first, so every family the host has
/// resolves, falls back and enumerates exactly as without the layer.
fn fill_gaps(host: &Database, windows: &Database) -> Database {
    let mut database = host.clone();
    fill_gaps_into(&mut database, windows);
    database
}
fn fill_gaps_into(database: &mut Database, windows: &Database) {
    let known: BTreeSet<String> = database
        .faces()
        .flat_map(|face| face.families.iter().map(|(name, _)| name.to_lowercase()))
        .collect();
    for face in windows.faces() {
        if !face
            .families
            .iter()
            .any(|(name, _)| known.contains(&name.to_lowercase()))
        {
            database.push_face_info(face.clone());
        }
    }
}

fn system_fonts() -> Arc<Database> {
    SYSTEM_FONTS
        .get_or_init(|| {
            let mut db = Database::new();
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            discovery::load_system_fonts(&mut db);
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            db.load_system_fonts();
            // fontdb's system discovery intentionally excludes Android.
            #[cfg(target_os = "android")]
            for directory in ["/system/fonts", "/product/fonts", "/vendor/fonts"] {
                db.load_fonts_dir(directory);
            }
            if let Some(directories) = std::env::var_os("ADV_FONT_DIR") {
                for directory in std::env::split_paths(&directories) {
                    db.load_fonts_dir(directory);
                }
            }
            remove_oversized(&mut db, MAX_SYSTEM_FONT_BYTES as u64);
            Arc::new(db)
        })
        .clone()
}

/// Fallback walks every face for a missing character, so a face whose file
/// is over the data limit, which never loads, is not listed at all.
fn remove_oversized(db: &mut Database, limit: u64) {
    let oversized: Vec<_> = db
        .faces()
        .filter(|face| {
            matches!(&face.source, Source::File(path)
                if std::fs::metadata(path).is_ok_and(|file| file.len() > limit))
        })
        .map(|face| face.id)
        .collect();
    for id in oversized {
        db.remove_face(id);
    }
}

pub(super) fn system_font_families() -> Vec<String> {
    let names: BTreeSet<_> = system_fonts()
        .faces()
        .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
        .filter(|name| listed(name))
        .collect();
    names.into_iter().collect()
}

/// Scan installed fonts on a background thread so the first text call does
/// not wait for it. A pinned font profile replaces the scan.
pub(super) fn prefetch_system_fonts() {
    if std::env::var_os("ADV_FONT_PROFILE").is_none() && SYSTEM_FONTS.get().is_none() {
        let _ = std::thread::Builder::new()
            .name("font-discovery".into())
            .spawn(|| drop(system_fonts()));
    }
}
struct Discovery {
    database: Arc<Database>,
    profile: Option<Arc<profile::Loaded>>,
    families: OnceLock<FamilyIndex>,
    /// Faces of installed font files, with their layers, best first.
    installed: BTreeMap<ID, u8>,
}

#[derive(Default)]
struct FamilyIndex {
    families: BTreeMap<String, Vec<ID>>,
    postscript: BTreeMap<String, Vec<ID>>,
    prefix_lengths: BTreeSet<usize>,
}
impl FamilyIndex {
    fn new(db: &Database) -> Self {
        let mut index = Self::default();
        for face in db.faces() {
            for (name, _) in &face.families {
                let name = name.to_lowercase();
                if !name.is_empty() {
                    index.prefix_lengths.insert(name.len());
                }
                index.families.entry(name).or_default().push(face.id);
            }
            index
                .postscript
                .entry(face.post_script_name.to_lowercase())
                .or_default()
                .push(face.id);
        }
        index
    }

    fn matching_faces(&self, db: &Database, store: &Mutex<FaceStore>, name: &str) -> BTreeSet<ID> {
        let mut matches: BTreeSet<_> = self
            .families
            .get(name)
            .into_iter()
            .flatten()
            .chain(self.postscript.get(name).into_iter().flatten())
            .copied()
            .collect();
        // GDI also accepts legacy family names starting with the typographic
        // family. Read only the name tables of faces with a matching prefix.
        for prefix in self
            .prefix_lengths
            .range(..name.len())
            .filter_map(|&at| name.get(..at))
        {
            for &id in self.families.get(prefix).into_iter().flatten() {
                if !matches.contains(&id) && legacy_matches(db, store, db.face(id).unwrap(), name) {
                    matches.insert(id);
                }
            }
        }
        matches
    }
}

impl Discovery {
    fn new(database: Arc<Database>, profile: Option<Arc<profile::Loaded>>) -> Self {
        Self {
            database,
            profile,
            families: OnceLock::new(),
            installed: BTreeMap::new(),
        }
    }
    fn layered((database, installed): Layered) -> Self {
        Self {
            installed,
            ..Self::new(database, None)
        }
    }

    fn matching_faces(&self, store: &Mutex<FaceStore>, name: &str) -> BTreeSet<ID> {
        self.families
            .get_or_init(|| FamilyIndex::new(&self.database))
            .matching_faces(&self.database, store, name)
    }
}
impl Backend {
    pub(super) fn with_directories(directories: &[PathBuf]) -> Self {
        Self {
            directories: Some(directories.to_vec()),
            ..Self::default()
        }
    }
    pub(super) fn set_windows_fonts(&mut self, directory: &std::path::Path) {
        debug_assert!(self.resources.is_empty());
        self.windows = Some(directory.to_owned());
        self.database = OnceLock::new();
        self.store = Arc::default();
    }
    pub(super) fn set_installed_fonts(&mut self, files: &[(PathBuf, u8)]) {
        debug_assert!(self.resources.is_empty());
        self.installed = files.to_vec();
        self.database = OnceLock::new();
        self.store = Arc::default();
    }
    pub(super) fn with_profile(path: &std::path::Path) -> Result<Self, TextError> {
        let backend = Self {
            profile_path: Some(path.to_owned()),
            ..Self::default()
        };
        backend.discovery()?;
        Ok(backend)
    }
    fn discovery(&self) -> Result<&Discovery, TextError> {
        self.database
            .get_or_init(|| {
                let path = self.profile_path.clone().or_else(|| {
                    self.directories
                        .is_none()
                        .then(|| std::env::var_os("ADV_FONT_PROFILE").map(PathBuf::from))
                        .flatten()
                });
                if let Some(path) = path {
                    let mut db = Database::new();
                    let profile =
                        Arc::new(profile::Loaded::load(&path, &mut db).map_err(|error| {
                            format!("font profile {}: {error}", path.display())
                        })?);
                    return Ok(Discovery::new(Arc::new(db), Some(profile)));
                }
                let installed: Vec<_> = self
                    .installed
                    .iter()
                    .filter_map(|(path, layer)| {
                        installed_faces(path)
                            .map(|(stamp, faces)| ((stamp, *layer), (faces, *layer)))
                    })
                    .collect();
                if let Some(directories) = &self.directories {
                    let mut catalogs = DIRECTORY_FONTS.lock().map_err(|e| e.to_string())?;
                    let mut database = Database::new();
                    for directory in directories {
                        for face in directory_fonts(&mut catalogs, directory).faces() {
                            database.push_face_info(face.clone());
                        }
                    }
                    let windows = self
                        .windows
                        .as_ref()
                        .map(|windows| directory_fonts(&mut catalogs, windows));
                    if !installed.is_empty() {
                        let faces: Vec<_> = installed.into_iter().map(|(_, faces)| faces).collect();
                        return Ok(Discovery::layered(layered(
                            &database,
                            &faces,
                            windows.as_deref(),
                        )));
                    }
                    if let Some(windows) = windows {
                        database = fill_gaps(&database, &windows);
                    }
                    return Ok(Discovery::new(Arc::new(database), None));
                }
                if !installed.is_empty() {
                    let (stamps, faces): (Vec<_>, Vec<_>) = installed.into_iter().unzip();
                    let key = (self.windows.clone(), stamps);
                    let mut layers = SYSTEM_WITH_INSTALLED.lock().map_err(|e| e.to_string())?;
                    if let Some((_, found)) = layers.iter().find(|(known, _)| *known == key) {
                        return Ok(Discovery::layered(found.clone()));
                    }
                    let windows = match &self.windows {
                        Some(windows) => Some(directory_fonts(
                            &mut *DIRECTORY_FONTS.lock().map_err(|e| e.to_string())?,
                            windows,
                        )),
                        None => None,
                    };
                    let found = layered(&system_fonts(), &faces, windows.as_deref());
                    if layers.len() >= LAYERED_CAPACITY {
                        layers.remove(0);
                    }
                    layers.push((key, found.clone()));
                    return Ok(Discovery::layered(found));
                }
                if let Some(windows) = &self.windows {
                    let fonts = directory_fonts(
                        &mut *DIRECTORY_FONTS.lock().map_err(|e| e.to_string())?,
                        windows,
                    );
                    let mut layered = SYSTEM_WITH_WINDOWS.lock().map_err(|e| e.to_string())?;
                    let database = layered
                        .entry(windows.clone())
                        .or_insert_with(|| Arc::new(fill_gaps(&system_fonts(), &fonts)))
                        .clone();
                    return Ok(Discovery::new(database, None));
                }
                Ok(Discovery::new(system_fonts(), None))
            })
            .as_ref()
            .map_err(|error| TextError::Font(error.clone()))
    }
    pub(super) fn resource_stats(&self) -> (usize, usize) {
        (
            self.resources.len() + self.direct_resources.len(),
            self.resource_bytes,
        )
    }
    fn parse_resource_probe(data: FontBytes) -> Result<(FontBytes, Database), TextError> {
        let source = Source::Binary(Arc::clone(&data));
        let mut probe = Database::new();
        let probed = probe.load_font_source(source);
        if probed.is_empty()
            || probed.iter().any(|&id| {
                probe.with_face_data(id, |data, index| {
                    FontRef::from_index(data, index).is_ok_and(|font| complete(&font))
                }) != Some(true)
            })
        {
            return Err(TextError::Font("invalid OpenType font resource".into()));
        }
        Ok((data, probe))
    }
    pub(super) fn add_direct_resource(
        &mut self,
        bytes: &[u8],
    ) -> Result<(FontResourceId, u32), TextError> {
        if bytes.is_empty()
            || self.resources.len() + self.direct_resources.len() >= MAX_FONT_RESOURCES
            || bytes.len() > MAX_FONT_RESOURCE_BYTES.saturating_sub(self.resource_bytes)
        {
            return Err(TextError::Font("font resource budget exceeded".into()));
        }
        let next = self
            .next_resource
            .checked_add(1)
            .ok_or_else(|| TextError::Font("font resource identity exhausted".into()))?;
        let (data, probe) = Self::parse_resource_probe(Arc::new(bytes.to_vec()))?;
        let faces: Vec<Arc<Face>> = probe
            .faces()
            .cloned()
            .map(|info| {
                Arc::new(Face {
                    data: Arc::clone(&data),
                    index: info.index,
                    info,
                    source: "guest resource".to_owned(),
                    sha256: OnceLock::new(),
                    unicode_span: OnceLock::new(),
                    vertical_subst: OnceLock::new(),
                })
            })
            .collect();
        let count = faces.len() as u32;
        let id = FontResourceId(next);
        self.direct_resources.insert(
            id,
            DirectResource {
                faces,
                bytes: bytes.len(),
            },
        );
        self.next_resource = next;
        self.resource_bytes += bytes.len();
        Ok((id, count))
    }
    pub(super) fn remove_direct_resource(&mut self, id: FontResourceId) -> bool {
        let Some(resource) = self.direct_resources.remove(&id) else {
            return false;
        };
        self.resource_bytes -= resource.bytes;
        true
    }
    pub(super) fn probe_outline_metrics(
        &self,
        bytes: &[u8],
        index: u32,
        height: i32,
    ) -> Result<OutlineMetrics, TextError> {
        if bytes.is_empty() || bytes.len() > MAX_FONT_RESOURCE_BYTES {
            return Err(TextError::Font("font resource budget exceeded".into()));
        }
        let (data, probe) = Self::parse_resource_probe(Arc::new(bytes.to_vec()))?;
        let info = probe
            .faces()
            .find(|face| face.index == index)
            .cloned()
            .ok_or_else(|| TextError::Font("invalid collection index".into()))?;
        let face_id = info.id;
        let face = Arc::new(Face {
            data,
            index: info.index,
            info,
            source: "guest resource".to_owned(),
            sha256: OnceLock::new(),
            unicode_span: OnceLock::new(),
            vertical_subst: OnceLock::new(),
        });
        let request = FontRequest {
            face: format!("probe-{index}"),
            height,
            weight: 400,
            italic: false,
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
        let font = Font::new(
            self,
            &request,
            Arc::new(probe),
            vec![face_id],
            face,
            None,
            None,
            false,
            false,
        )?;
        font.outline_metrics(self.language)
    }
    pub(super) fn add_resource(
        &mut self,
        data: FontBytes,
        enumerable: bool,
        shared: bool,
    ) -> Result<(FontResourceId, u32), TextError> {
        let bytes = data.as_ref().as_ref();
        if bytes.is_empty()
            || self.resources.len() + self.direct_resources.len() >= MAX_FONT_RESOURCES
            || bytes.len() > MAX_FONT_RESOURCE_BYTES.saturating_sub(self.resource_bytes)
        {
            return Err(TextError::Font("font resource budget exceeded".into()));
        }
        let next = self
            .next_resource
            .checked_add(1)
            .ok_or_else(|| TextError::Font("font resource identity exhausted".into()))?;
        // Parse before changing the live database. fontdb owns the input and
        // enumerates TTC faces; skrifa validates every accepted face's tables.
        let length = bytes.len();
        let (_, probe) = Self::parse_resource_probe(data)?;
        self.discovery()?;
        let discovery = self.database.get_mut().unwrap().as_mut().unwrap();
        discovery.families.take();
        let db = Arc::make_mut(&mut discovery.database);
        let faces: Vec<_> = probe
            .faces()
            .cloned()
            .map(|face| db.push_face_info(face))
            .collect();
        let count = faces.len() as u32;
        let id = FontResourceId(next);
        self.resources.insert(
            id,
            Resource {
                faces,
                bytes: length,
                enumerable,
                shared,
            },
        );
        self.next_resource = next;
        self.resource_bytes += length;
        self.store = Arc::default();
        Ok((id, count))
    }
    pub(super) fn remove_resource(&mut self, id: FontResourceId) -> bool {
        let Some(resource) = self.resources.remove(&id) else {
            return false;
        };
        let discovery = self.database.get_mut().unwrap().as_mut().unwrap();
        discovery.families.take();
        let db = Arc::make_mut(&mut discovery.database);
        for face in resource.faces {
            db.remove_face(face);
        }
        self.resource_bytes -= resource.bytes;
        self.store = Arc::default();
        true
    }
    pub(super) fn font(&self, request: &FontRequest) -> Result<Font, TextError> {
        validate_font(request)?;
        if let Some(name) = request.face.strip_prefix("resource-")
            && let Some((id, index)) = name.split_once('-')
            && let (Ok(id), Ok(index)) = (id.parse::<u64>(), index.parse::<u32>())
        {
            return self.resource_font(FontResourceId(id), index, request);
        }

        let discovery = self.discovery()?;
        let db = Arc::clone(&discovery.database);
        let profile = discovery.profile.clone();
        // A process's own resources come first, then the session's, then
        // installed files of a requested family, then every other face.
        let resources: BTreeMap<_, u8> = self
            .resources
            .values()
            .flat_map(|resource| {
                let tier = u8::from(resource.shared);
                resource.faces.iter().map(move |&id| (id, tier))
            })
            .collect();
        let tier = |id: &ID| {
            resources.get(id).copied().unwrap_or_else(|| {
                discovery
                    .installed
                    .get(id)
                    .map_or(INSTALLED_TIER + 3, |layer| INSTALLED_TIER + layer)
            })
        };
        let name = normalized_name(&request.face);
        let exact = discovery.matching_faces(&self.store, &name);
        if let Some(profile) = &profile {
            let mut guests = Vec::new();
            if !resources.is_empty() && request.default.is_none() {
                guests.extend(
                    db.faces().filter(|face| {
                        resources.contains_key(&face.id) && exact.contains(&face.id)
                    }),
                );
            }
            guests.sort_by_key(|face| {
                (
                    tier(&face.id),
                    usize::from((face.style != Style::Normal) != request.italic),
                    (i32::from(face.weight.0) - normalized_weight(request)).unsigned_abs(),
                    face.index,
                )
            });
            let mut candidates: Vec<_> = guests.into_iter().map(|face| face.id).collect();
            if let Some(replacements) = profile.candidates(request) {
                candidates.extend_from_slice(replacements);
            }
            let primary = candidates.first().copied().ok_or_else(|| TextError::Font(format!(
                "strict font profile has no guest font or replacement rule for face={:?} default={:?}",
                request.face, request.default
            )))?;
            let face = load_face(&db, &self.store, primary, Some(profile))?;
            let mut font = Font::new(
                self,
                request,
                db,
                candidates,
                face,
                Some(profile.clone()),
                None,
                false,
                false,
            )?;
            font.keeps_requested_name = request.default.is_none()
                && !exact.contains(&primary)
                && keeps_requested_name(&name);
            return Ok(font);
        }
        let replacement = self
            .replacements
            .get(&name)
            .filter(|_| request.default.is_none());
        let mut regular;
        let request = if request.default.is_none()
            && normalized_weight(request) < 400
            && exact.is_empty()
            && is_windows_family(&name, self.ansi)
        {
            // The standard families have no face lighter than regular: GDI
            // lists the light ones as families of their own. A thin LOGFONT
            // request still selects regular, so a substitute does the same.
            regular = request.clone();
            regular.weight = 400;
            &regular
        } else {
            request
        };
        let mut names = families(request);
        if let Some(replacement) = replacement {
            names.insert(1, replacement.clone());
        }
        let mut fallback_sample = None;
        let mut ranks = BTreeMap::new();
        for (rank, family) in names.iter().enumerate() {
            for id in discovery.matching_faces(&self.store, &normalized_name(family)) {
                // The catalog picks a substitute for the family's usual charset.
                // A different CJK request may need the regional fallback instead.
                if rank == 1
                    && replacement.is_some()
                    && is_cjk_encoding(request.encoding)
                    && !load_face(&db, &self.store, id, None).is_ok_and(|face| {
                        face.font().is_ok_and(|font| {
                            replacements::covers_encoding(&font, request.encoding)
                        })
                    })
                {
                    fallback_sample = replacements::encoding_sample(request.encoding);
                    continue;
                }
                ranks.entry(id).or_insert(rank);
            }
        }
        let mut candidates: Vec<_> = db.faces().collect();
        let weight = normalized_weight(request);
        let fixed_pitch = fixed(request);
        let priority = |face: &FaceInfo| {
            // Installed faces of other families fall back after every host
            // face, so they never change the host's fallback.
            let rank = ranks.get(&face.id).copied().unwrap_or_else(|| {
                names.len()
                    + usize::from(!face.monospaced && fixed_pitch)
                    + 2 * usize::from(discovery.installed.contains_key(&face.id))
            });
            (
                rank,
                tier(&face.id),
                usize::from((face.style != Style::Normal) != request.italic),
                (i32::from(face.weight.0) - weight).unsigned_abs(),
            )
        };
        candidates.sort_by_cached_key(|face| priority(face));
        // The rejected catalog face can still tie for first among generic
        // fallbacks. Prefer coverage to registration order within that tie.
        if let Some(sample) = fallback_sample
            && let Some(first) = candidates.first()
            && !ranks.contains_key(&first.id)
            && let Some(index) = candidates
                .iter()
                .take_while(|face| priority(face) == priority(first))
                .position(|face| {
                    face_coverage(&db, &self.store, face.id).is_ok_and(|coverage| {
                        !coverage.is_symbol && coverage.contains(u32::from(sample))
                    })
                })
        {
            candidates[..=index].rotate_right(1);
        }
        let candidates: Vec<_> = candidates.into_iter().map(|face| face.id).collect();
        let primary = candidates.first().copied().ok_or_else(|| {
            TextError::Font("no OpenType fonts found; install fonts or set ADV_FONT_DIR".into())
        })?;
        let face = load_face(&db, &self.store, primary, None)?;
        let substitute = request.default.is_none() && !exact.contains(&primary);
        let cell = if substitute && !name.is_empty() {
            ideographic_ascent(&face.font()?)
        } else {
            None
        };
        let duospace = substitute
            && (is_fixed_cjk_family(&name)
                || (fixed_pitch
                    && !is_proportional_cjk_family(&name)
                    && (is_cjk_encoding(request.encoding)
                        || face.font().ok().is_some_and(|font| {
                            let cp = font
                                .os2()
                                .ok()
                                .and_then(|os2| os2.ul_code_page_range_1())
                                .unwrap_or(0);
                            replacements::covers_cjk(&font, cp)
                        }))));
        let mut font = Font::new(
            self, request, db, candidates, face, None, cell, duospace, true,
        )?;
        font.unresolved =
            substitute && replacement.is_none() && !name.is_empty() && !is_bitmap_family(&name);
        font.keeps_requested_name = substitute && keeps_requested_name(&name);
        Ok(font)
    }
    pub(super) fn resource_font(
        &self,
        id: FontResourceId,
        index: u32,
        request: &FontRequest,
    ) -> Result<Font, TextError> {
        if let Some(direct) = self.direct_resources.get(&id) {
            let face = direct
                .faces
                .iter()
                .find(|face| face.index == index)
                .cloned()
                .ok_or_else(|| TextError::Font("invalid collection index".into()))?;
            let face_id = face.info.id;
            return Font::new(
                self,
                request,
                Arc::new(Database::new()),
                vec![face_id],
                face,
                None,
                None,
                false,
                false,
            );
        }
        let discovery = self.discovery()?;
        let resource = self
            .resources
            .get(&id)
            .ok_or_else(|| TextError::Font("invalid font resource".into()))?;
        let face_id = resource
            .faces
            .iter()
            .copied()
            .find(|id| {
                discovery
                    .database
                    .face(*id)
                    .is_some_and(|f| f.index == index)
            })
            .ok_or_else(|| TextError::Font("invalid collection index".into()))?;
        let face = load_face(
            &discovery.database,
            &self.store,
            face_id,
            discovery.profile.as_deref(),
        )?;
        Font::new(
            self,
            request,
            discovery.database.clone(),
            vec![face_id],
            face,
            discovery.profile.clone(),
            None,
            false,
            false,
        )
    }
    pub(super) fn enumerate(
        &self,
        face: Option<&str>,
        mode: FontEnumeration,
    ) -> Result<Vec<EnumeratedFont>, TextError> {
        if face.is_some_and(|name| name.contains('\0') || name.encode_utf16().count() > 32767) {
            return Err(TextError::Font("invalid enumeration face name".into()));
        }
        let discovery = self.discovery()?;
        let db = &discovery.database;
        if db.faces().next().is_none() {
            return Err(TextError::Font("no OpenType fonts found".into()));
        }
        let mut output = Vec::new();
        // A full enumeration reports each family once, preferring its regular
        // style, as GDI does; extended enumeration does so per character set.
        let mut seen = BTreeMap::new();
        // Among a family's faces, the one drawing selects is reported: a
        // process's resources, then the session's, then installed files.
        let shared: BTreeMap<_, _> = self
            .resources
            .values()
            .flat_map(|resource| {
                let priority = u8::from(resource.shared);
                resource.faces.iter().map(move |&id| (id, priority))
            })
            .collect();
        let priority = |id: ID| {
            shared.get(&id).copied().unwrap_or_else(|| {
                discovery
                    .installed
                    .get(&id)
                    .map_or(INSTALLED_TIER + 3, |layer| INSTALLED_TIER + layer)
            })
        };
        let hidden: BTreeSet<_> = self
            .resources
            .values()
            .filter(|resource| !resource.enumerable)
            .flat_map(|resource| resource.faces.iter().copied())
            .collect();
        let named = face.filter(|name| !name.is_empty());
        let present = |name: &str| {
            !discovery
                .matching_faces(&self.store, &normalized_name(name))
                .is_empty()
        };
        // A family the host lacks enumerates as the face that draws it, under
        // the requested name, so a presence check agrees with drawing.
        let substitute = |name: &str| {
            let mut request = enumeration_request(db.faces().next()?, name.to_owned());
            (request.weight, request.italic) = (400, false);
            (request.pitch, request.family) = (Pitch::Default, Family::Default);
            if let FontEnumeration::FamiliesEx(encoding) = mode {
                request.encoding = encoding;
            }
            let id = self.font(&request).ok()?.primary.info.id;
            Some((db.face(id)?, Some(name.to_owned())))
        };
        let named_matches = named.map(|name| {
            (
                name,
                discovery.matching_faces(&self.store, &normalized_name(name)),
            )
        });
        let faces: Vec<_> = match named_matches {
            Some((name, matches)) if matches.is_empty() => substitute(name).into_iter().collect(),
            Some((_, matches)) => {
                // win32u takes the first full name as the real face name, so
                // the source selection prefers leads, then Wine's style
                // order, with regular before bold.
                let mut faces: Vec<_> = db
                    .faces()
                    .filter(|info| matches.contains(&info.id))
                    .map(|info| (info, None))
                    .collect();
                faces.sort_by_key(|(info, _)| {
                    (
                        priority(info.id),
                        u8::from(info.weight.0 >= 700) + 2 * u8::from(info.style != Style::Normal),
                    )
                });
                faces
            }
            // Windows always ships its standard families, so a full enumeration
            // lists the missing ones the same way.
            None => db
                .faces()
                .map(|info| (info, None))
                .chain(
                    WINDOWS_FAMILIES
                        .iter()
                        .filter(|family| !family.names().any(present))
                        .filter_map(|family| substitute(family.name(self.language))),
                )
                .collect(),
        };
        for (info, forced) in faces
            .into_iter()
            .filter(|(info, _)| !hidden.contains(&info.id))
        {
            if output.len() >= 8192 {
                return Err(TextError::Font("font enumeration budget exceeded".into()));
            }
            let data = self
                .store
                .lock()
                .map_err(|_| TextError::Font("font cache lock poisoned".into()))
                .and_then(|mut store| source_bytes(&mut store, &info.source));
            let result = data
                .ok()
                .map(|data| -> Result<_, TextError> {
                    let (bytes, index) = (data.as_ref().as_ref(), info.index);
                    let font = FontRef::from_index(bytes, index).map_err(font_error)?;
                    let name = forced
                        .clone()
                        .unwrap_or_else(|| reported_family(&font, info, named, self.language));
                    let mut request = enumeration_request(info, name);
                    if mode == FontEnumeration::Families {
                        let bits = font
                            .os2()
                            .ok()
                            .and_then(|os2| os2.ul_code_page_range_1())
                            .unwrap_or(0);
                        let ansi = self.ansi.unwrap_or(Encoding::Latin);
                        if let Some((_, encoding, _)) = enumeration::declared(bits, ansi).next() {
                            request.encoding = encoding;
                        }
                    }
                    let signature = matches!(mode, FontEnumeration::FamiliesEx(_)).then(|| {
                        font.os2()
                            .ok()
                            .map(|os2| FontSignature {
                                unicode: [
                                    os2.ul_unicode_range_1(),
                                    os2.ul_unicode_range_2(),
                                    os2.ul_unicode_range_3(),
                                    os2.ul_unicode_range_4(),
                                ],
                                codepages: [
                                    os2.ul_code_page_range_1().unwrap_or(0),
                                    os2.ul_code_page_range_2().unwrap_or(0),
                                ],
                            })
                            .unwrap_or_default()
                    });
                    let cell = forced
                        .as_ref()
                        .filter(|_| discovery.profile.is_none())
                        .and_then(|_| ideographic_ascent(&font));
                    let duospace = forced
                        .as_ref()
                        .filter(|_| discovery.profile.is_none())
                        .is_some_and(|name| is_fixed_cjk_family(&normalized_name(name)));
                    if duospace {
                        request.pitch = Pitch::Fixed;
                        request.family = Family::Monospace;
                    }
                    let (_, _, metrics) = font_metrics(&font, &request, cell, duospace)?;
                    let substitute_fallback = forced.is_some()
                        && matches!(
                            mode,
                            FontEnumeration::FamiliesEx(encoding)
                                if named.is_some() || replacements::covers_encoding(&font, encoding)
                        );
                    let unscaled = font.metrics(Size::unscaled(), LocationRef::default());
                    let (asc, desc) = cell_units(&font, f32::from(unscaled.units_per_em), cell);
                    let (first, last) = self.enumeration_span(info.id, &font)?;
                    let string = |id| {
                        font.localized_strings(id)
                            .english_or_first()
                            .map(|s| s.to_string())
                            .unwrap_or_default()
                    };
                    Ok((
                        EnumeratedFont {
                            font: request,
                            metrics,
                            characters: [first, last, b'?' as u16, b' ' as u16],
                            kind: FontKind::TrueType,
                            device: false,
                            full_name: string(skrifa::string::StringId::FULL_NAME),
                            style: string(skrifa::string::StringId::SUBFAMILY_NAME),
                            script: String::new(),
                            signature,
                            design: (mode != FontEnumeration::Faces).then_some(FontDesign {
                                italic: info.style != Style::Normal,
                                bold: info.weight.0 >= 700,
                                regular: info.style == Style::Normal && info.weight.0 < 700,
                                nonnegative_spacing: true,
                                postscript_outline: font.cff().is_ok() || font.cff2().is_ok(),
                                truetype_outline: font.glyf().is_ok(),
                                multiple_master: !font.axes().is_empty(),
                                type1: false,
                                digital_signature: font.dsig().is_ok(),
                                em_units: u32::from(unscaled.units_per_em),
                                cell_height: (asc + desc).round() as u32,
                                average_width: unscaled
                                    .average_width
                                    .unwrap_or(0.0)
                                    .max(0.0)
                                    .round() as u32,
                            }),
                            substitute: forced.is_some(),
                        },
                        substitute_fallback,
                    ))
                })
                .ok_or_else(|| TextError::Font("font discovery file became unreadable".into()));
            // Windows leaves out fonts it cannot use; one bad file must not
            // end enumeration of the rest.
            let Ok(Ok((result, substitute_fallback))) = result else {
                continue;
            };
            if named.is_none() && !listed(&result.font.face) {
                continue;
            }
            let fonts = match mode {
                FontEnumeration::FamiliesEx(encoding) => enumeration::repertoires(
                    result,
                    encoding,
                    self.ansi.unwrap_or(Encoding::Latin),
                    substitute_fallback,
                ),
                _ => vec![result],
            };
            for font in fonts {
                if named.is_none() {
                    // Only extended enumeration lists a family once per charset.
                    let charset = match mode {
                        FontEnumeration::FamiliesEx(_) => font.font.encoding,
                        _ => Encoding::Automatic,
                    };
                    let key = (font.font.face.to_lowercase(), charset);
                    let regular = font.design.as_ref().is_none_or(|design| design.regular);
                    let rank = priority(info.id);
                    if let Some(&(at, known)) = seen.get(&key) {
                        let current: &EnumeratedFont = &output[at];
                        let current_regular = current.design.as_ref().is_none_or(|d| d.regular);
                        // Selection takes the best source first, then its
                        // regular face.
                        if rank < known || (rank == known && regular && !current_regular) {
                            output[at] = font;
                            seen.insert(key, (at, rank));
                        }
                        continue;
                    }
                    seen.insert(key, (output.len(), rank));
                }
                if output.len() >= 8192 {
                    return Err(TextError::Font("font enumeration budget exceeded".into()));
                }
                output.push(font);
            }
        }
        Ok(output)
    }

    fn enumeration_span(&self, id: ID, font: &FontRef<'_>) -> Result<(u16, u16), TextError> {
        let mut store = self
            .store
            .lock()
            .map_err(|_| TextError::Font("font cache lock poisoned".into()))?;
        Ok(*store.enumeration_spans.entry(id).or_insert_with(|| {
            let charmap = font.charmap();
            let mut codes = charmap.mappings().map(|(code, _)| code.min(65535) as u16);
            let first = codes.next().unwrap_or(0);
            (first, codes.last().unwrap_or(first))
        }))
    }
}

/// A family every Windows installation ships, with its name in the UI
/// language that localizes it.
struct WindowsFamily(&'static str, Option<(&'static str, &'static str)>);
impl WindowsFamily {
    fn name(&self, language: Option<&str>) -> &'static str {
        match self.1 {
            Some((tag, local)) if language == Some(tag) => local,
            _ => self.0,
        }
    }
    fn names(&self) -> impl Iterator<Item = &'static str> {
        let legacy = match self.0 {
            "MS Gothic" => Some("MS ゴシック"),
            "MS PGothic" => Some("MS Pゴシック"),
            "MS Mincho" => Some("MS 明朝"),
            "MS PMincho" => Some("MS P明朝"),
            _ => None,
        };
        std::iter::once(self.0)
            .chain(self.1.map(|(_, local)| local))
            .chain(legacy)
    }
}
const WINDOWS_FAMILIES: &[WindowsFamily] = &[
    WindowsFamily("Arial", None),
    WindowsFamily("Courier New", None),
    WindowsFamily("Times New Roman", None),
    WindowsFamily("Tahoma", None),
    WindowsFamily("Verdana", None),
    WindowsFamily("Microsoft Sans Serif", None),
    WindowsFamily("Segoe UI", None),
    WindowsFamily("MS Gothic", Some(("ja-JP", "ＭＳ ゴシック"))),
    WindowsFamily("MS PGothic", Some(("ja-JP", "ＭＳ Ｐゴシック"))),
    WindowsFamily("MS UI Gothic", None),
    WindowsFamily("MS Mincho", Some(("ja-JP", "ＭＳ 明朝"))),
    WindowsFamily("MS PMincho", Some(("ja-JP", "ＭＳ Ｐ明朝"))),
    WindowsFamily("Meiryo", Some(("ja-JP", "メイリオ"))),
    WindowsFamily("Meiryo UI", None),
    WindowsFamily("Yu Gothic", Some(("ja-JP", "游ゴシック"))),
    WindowsFamily("Yu Mincho", Some(("ja-JP", "游明朝"))),
    WindowsFamily("SimSun", Some(("zh-Hans", "宋体"))),
    WindowsFamily("NSimSun", Some(("zh-Hans", "新宋体"))),
    WindowsFamily("SimHei", Some(("zh-Hans", "黑体"))),
    WindowsFamily("Microsoft YaHei", Some(("zh-Hans", "微软雅黑"))),
    WindowsFamily("MingLiU", Some(("zh-Hant", "細明體"))),
    WindowsFamily("PMingLiU", Some(("zh-Hant", "新細明體"))),
    WindowsFamily("Gulim", Some(("ko-KR", "굴림"))),
    WindowsFamily("Batang", Some(("ko-KR", "바탕"))),
];

fn is_windows_family(name: &str, ansi: Option<Encoding>) -> bool {
    let known = |name: &str| {
        WINDOWS_FAMILIES
            .iter()
            .any(|family| family.names().any(|alias| normalized_name(alias) == name))
    };
    if known(name) {
        return true;
    }
    // A translation can switch the ANSI code page to GBK but leave the
    // Japanese LOGFONTA name in Shift JIS. Recover only its weight policy:
    // the requested name and Chinese repertoire still govern selection.
    if ansi != Some(Encoding::SimplifiedChinese) || name.is_ascii() {
        return false;
    }
    let (bytes, _, errors) = encoding_rs::GBK.encode(name);
    !errors
        && encoding_rs::SHIFT_JIS
            .decode_without_bom_handling_and_without_replacement(&bytes)
            .is_some_and(|original| known(&normalized_name(&original)))
}

/// Whether a full enumeration lists a family. A leading period marks a
/// host-private family that host font menus also leave out.
fn listed(family: &str) -> bool {
    !family.is_empty() && !family.starts_with('.')
}

/// Cached vertical glyph substitution for `@`-prefixed faces (DEV-FONT-10).
/// Most OpenType CJK fonts express `vert` via uniform GSUB single substitutions
/// extracted once per face; AAT `morx` or script-dependent GSUB faces cache
/// per-codepoint `rustybuzz` results on demand instead of reparsing every glyph.
enum VerticalSubst {
    None,
    Map(HashMap<u32, u32>),
    /// No GSUB `vert` feature (or no GSUB/morx/mort tables): apply HarfBuzz's
    /// Unicode vertical presentation form fallback directly via the face cmap.
    UnicodeFallback,
    CachedFallback(Mutex<HashMap<u32, GlyphId>>),
}

/// HarfBuzz / Rustybuzz Unicode vertical presentation form fallback table used
/// when shaping `Direction::TopToBottom` on a face without a GSUB `vert` feature.
fn unicode_vertical_fallback(c: char) -> Option<char> {
    Some(match u32::from(c) >> 8 {
        0x20 => match c {
            '\u{2013}' => '\u{fe32}',
            '\u{2014}' => '\u{fe31}',
            '\u{2025}' => '\u{fe30}',
            '\u{2026}' => '\u{fe19}',
            _ => return None,
        },
        0x30 => match c {
            '\u{3001}' => '\u{fe11}',
            '\u{3002}' => '\u{fe12}',
            '\u{3008}' => '\u{fe3f}',
            '\u{3009}' => '\u{fe40}',
            '\u{300a}' => '\u{fe3d}',
            '\u{300b}' => '\u{fe3e}',
            '\u{300c}' => '\u{fe41}',
            '\u{300d}' => '\u{fe42}',
            '\u{300e}' => '\u{fe43}',
            '\u{300f}' => '\u{fe44}',
            '\u{3010}' => '\u{fe3b}',
            '\u{3011}' => '\u{fe3c}',
            '\u{3014}' => '\u{fe39}',
            '\u{3015}' => '\u{fe3a}',
            '\u{3016}' => '\u{fe17}',
            '\u{3017}' => '\u{fe18}',
            _ => return None,
        },
        0xfe => match c {
            '\u{fe4f}' => '\u{fe34}',
            _ => return None,
        },
        0xff => match c {
            '\u{ff01}' => '\u{fe15}',
            '\u{ff08}' => '\u{fe35}',
            '\u{ff09}' => '\u{fe36}',
            '\u{ff0c}' => '\u{fe10}',
            '\u{ff1a}' => '\u{fe13}',
            '\u{ff1b}' => '\u{fe14}',
            '\u{ff1f}' => '\u{fe16}',
            '\u{ff3b}' => '\u{fe47}',
            '\u{ff3d}' => '\u{fe48}',
            '\u{ff3f}' => '\u{fe33}',
            '\u{ff5b}' => '\u{fe37}',
            '\u{ff5d}' => '\u{fe38}',
            _ => return None,
        },
        _ => return None,
    })
}

fn extract_single_subst(
    lookup: &skrifa::raw::tables::gsub::SubstitutionLookup<'_>,
) -> Option<HashMap<u32, u32>> {
    let SubstitutionSubtables::Single(subtables) = lookup.subtables().ok()? else {
        return None;
    };
    let mut map = HashMap::new();
    for subtable in subtables.iter() {
        match subtable.ok()? {
            SingleSubst::Format1(f1) => {
                let delta = f1.delta_glyph_id();
                for gid in f1.coverage().ok()?.iter() {
                    let src = u32::from(gid.to_u16());
                    let dst = u32::from(gid.to_u16().wrapping_add_signed(delta));
                    map.entry(src).or_insert(dst);
                }
            }
            SingleSubst::Format2(f2) => {
                let subs = f2.substitute_glyph_ids();
                for (i, gid) in f2.coverage().ok()?.iter().enumerate() {
                    let dst = u32::from(subs.get(i)?.get().to_u16());
                    map.entry(u32::from(gid.to_u16())).or_insert(dst);
                }
            }
        }
    }
    Some(map)
}

fn build_vertical_subst(font: &FontRef<'_>) -> VerticalSubst {
    let Ok(gsub) = font.gsub() else {
        if font.table_data(skrifa::Tag::new(b"morx")).is_some()
            || font.table_data(skrifa::Tag::new(b"mort")).is_some()
        {
            return VerticalSubst::CachedFallback(Mutex::new(HashMap::new()));
        }
        return VerticalSubst::UnicodeFallback;
    };
    let Ok(script_list) = gsub.script_list() else {
        return VerticalSubst::UnicodeFallback;
    };
    let Ok(feature_list) = gsub.feature_list() else {
        return VerticalSubst::UnicodeFallback;
    };
    let Ok(lookup_list) = gsub.lookup_list() else {
        return VerticalSubst::UnicodeFallback;
    };
    let feature_records = feature_list.feature_records();
    let global_vert_feature = feature_records
        .iter()
        .enumerate()
        .find(|(_, rec)| rec.feature_tag() == skrifa::Tag::new(b"vert"))
        .map(|(i, _)| i as u16);

    let default_tags = [
        skrifa::Tag::new(b"rvrn"),
        skrifa::Tag::new(b"ccmp"),
        skrifa::Tag::new(b"locl"),
        skrifa::Tag::new(b"rlig"),
        skrifa::Tag::new(b"vert"),
        skrifa::Tag::new(b"Harf"),
        skrifa::Tag::new(b"Buzz"),
    ];

    let collect_single_lookups =
        |lang_sys: Option<skrifa::raw::tables::layout::LangSys<'_>>| -> Option<Vec<u16>> {
            let mut features = BTreeSet::new();
            let mut has_vert = false;
            if let Some(lang) = lang_sys {
                let req = lang.required_feature_index();
                if req != 0xffff {
                    features.insert(req);
                }
                for idx in lang.feature_indices() {
                    let idx = idx.get();
                    if let Some(rec) = feature_records.get(usize::from(idx)) {
                        let tag = rec.feature_tag();
                        if tag == skrifa::Tag::new(b"vert") {
                            has_vert = true;
                        }
                        if default_tags.contains(&tag) {
                            features.insert(idx);
                        }
                    }
                }
            }
            if !has_vert && let Some(idx) = global_vert_feature {
                features.insert(idx);
            }
            let mut lookup_indices = BTreeSet::new();
            for feature_idx in features {
                let rec = feature_records.get(usize::from(feature_idx))?;
                let feature = rec.feature(feature_list.offset_data()).ok()?;
                for lookup_idx in feature.lookup_list_indices() {
                    lookup_indices.insert(lookup_idx.get());
                }
            }
            let mut single_lookups = Vec::new();
            for lookup_idx in lookup_indices {
                let lookup = lookup_list.lookups().get(usize::from(lookup_idx)).ok()?;
                match lookup.subtables().ok()? {
                    SubstitutionSubtables::Single(_) => {
                        if lookup.lookup_flag().to_bits() != 0 {
                            return None;
                        }
                        single_lookups.push(lookup_idx);
                    }
                    SubstitutionSubtables::Ligature(subtables) => {
                        // A 1-glyph buffer can never trigger a multi-glyph ligature.
                        for subtable in subtables.iter() {
                            let sub = subtable.ok()?;
                            for set in sub.ligature_sets().iter() {
                                for lig in set.ok()?.ligatures().iter() {
                                    if lig.ok()?.component_glyph_ids().is_empty() {
                                        return None;
                                    }
                                }
                            }
                        }
                    }
                    SubstitutionSubtables::EmptyExtension => {}
                    _ => return None,
                }
            }
            Some(single_lookups)
        };

    // Require every script's default LangSys (and the global fallback when a
    // character's script is absent) to yield the exact same SingleSubst lookup
    // sequence so one flat map matches rustybuzz for every scalar.
    let Some(expected) = collect_single_lookups(None) else {
        return VerticalSubst::CachedFallback(Mutex::new(HashMap::new()));
    };
    for record in script_list.script_records() {
        let Ok(script) = record.script(script_list.offset_data()) else {
            return VerticalSubst::CachedFallback(Mutex::new(HashMap::new()));
        };
        let lang = match script.default_lang_sys() {
            Some(Ok(lang)) => Some(lang),
            Some(Err(_)) => return VerticalSubst::CachedFallback(Mutex::new(HashMap::new())),
            None => None,
        };
        let Some(lookups) = collect_single_lookups(lang) else {
            return VerticalSubst::CachedFallback(Mutex::new(HashMap::new()));
        };
        if lookups != expected {
            return VerticalSubst::CachedFallback(Mutex::new(HashMap::new()));
        }
    }
    if expected.is_empty() {
        return if global_vert_feature.is_none() {
            VerticalSubst::UnicodeFallback
        } else {
            VerticalSubst::None
        };
    }
    if global_vert_feature.is_none() {
        // Other default GSUB lookups exist without `vert`, so Rustybuzz applies
        // Unicode vertical fallback before GSUB; delegate to the cached shaper.
        return VerticalSubst::CachedFallback(Mutex::new(HashMap::new()));
    }
    let mut composed: HashMap<u32, u32> = HashMap::new();
    for lookup_idx in expected {
        let Ok(lookup) = lookup_list.lookups().get(usize::from(lookup_idx)) else {
            return VerticalSubst::CachedFallback(Mutex::new(HashMap::new()));
        };
        let Some(step) = extract_single_subst(&lookup) else {
            return VerticalSubst::CachedFallback(Mutex::new(HashMap::new()));
        };
        for target in composed.values_mut() {
            if let Some(&next) = step.get(target) {
                *target = next;
            }
        }
        for (src, dst) in step {
            composed.entry(src).or_insert(dst);
        }
    }
    composed.retain(|src, dst| src != dst);
    if composed.is_empty() {
        VerticalSubst::None
    } else {
        VerticalSubst::Map(composed)
    }
}

struct Face {
    data: FontBytes,
    index: u32,
    info: FaceInfo,
    source: String,
    /// Only diagnostics and resolution reports name the bytes; hashing every
    /// face that font enumeration loads cost seconds at startup.
    sha256: std::sync::OnceLock<String>,
    /// First and last cmap codes below U+FFFF. A CJK cmap maps tens of
    /// thousands of codes, and GetTextMetricsW asks for these on every call.
    unicode_span: std::sync::OnceLock<Option<(u32, u32)>>,
    /// Cached GSUB `vert` single-substitution mapping (or fallback cache) built once per face.
    vertical_subst: std::sync::OnceLock<VerticalSubst>,
}
impl Face {
    fn vertical_glyph_id(
        &self,
        font: &FontRef<'_>,
        code: u32,
        c: char,
        glyph: GlyphId,
    ) -> Result<GlyphId, TextError> {
        let subst = self
            .vertical_subst
            .get_or_init(|| build_vertical_subst(font));
        match subst {
            VerticalSubst::None => Ok(glyph),
            VerticalSubst::UnicodeFallback => Ok(unicode_vertical_fallback(c)
                .and_then(|vert| font.charmap().map(vert))
                .unwrap_or(glyph)),
            VerticalSubst::Map(map) => Ok(map
                .get(&glyph.to_u32())
                .copied()
                .map_or(glyph, GlyphId::new)),
            VerticalSubst::CachedFallback(cache) => {
                let mut cache = cache
                    .lock()
                    .map_err(|_| TextError::Glyph("vertical subst cache lock poisoned".into()))?;
                if let Some(&mapped) = cache.get(&code) {
                    return Ok(mapped);
                }
                let rb_face = rustybuzz::Face::from_slice(self.data.as_ref().as_ref(), self.index)
                    .ok_or_else(|| TextError::Font("invalid vertical face".into()))?;
                let mut buffer = rustybuzz::UnicodeBuffer::new();
                buffer.add(c, 0);
                buffer.set_direction(rustybuzz::Direction::TopToBottom);
                buffer.guess_segment_properties();
                let shaped = rustybuzz::shape(&rb_face, &[], buffer);
                let mapped = shaped
                    .glyph_infos()
                    .first()
                    .map_or(glyph, |g| GlyphId::new(g.glyph_id));
                if cache.len() < 4096 {
                    cache.insert(code, mapped);
                }
                Ok(mapped)
            }
        }
    }
    fn unicode_span(&self) -> Result<Option<(u32, u32)>, TextError> {
        if let Some(span) = self.unicode_span.get() {
            return Ok(*span);
        }
        let font = self.font()?;
        let mut codes = font
            .charmap()
            .mappings()
            .map(|(code, _)| code)
            .filter(|&code| code <= 0xfffe);
        let span = codes
            .next()
            .map(|first| (first, codes.last().unwrap_or(first)));
        Ok(*self.unicode_span.get_or_init(|| span))
    }
    fn sha256(&self) -> &str {
        self.sha256
            .get_or_init(|| profile::hash(self.data.as_ref().as_ref()))
    }
    fn font(&self) -> Result<FontRef<'_>, TextError> {
        FontRef::from_index(self.data.as_ref().as_ref(), self.index).map_err(font_error)
    }
}
fn font_error(error: impl std::fmt::Display) -> TextError {
    TextError::Font(format!("OpenType font: {error}"))
}
fn diagnostic(
    request: &FontRequest,
    face: &Face,
    role: &str,
    em: f32,
    cell: i32,
    profile: Option<&profile::Loaded>,
) {
    if std::env::var_os("ADV_TEXT_DIAGNOSTICS").is_none() {
        return;
    }
    let family = face
        .info
        .families
        .first()
        .map(|name| name.0.as_str())
        .unwrap_or("");
    let source = &face.source;
    let sha256 = face.sha256();
    let profile_sha256 = profile
        .map(|profile| profile.sha256.as_str())
        .unwrap_or("uncontrolled");
    let font_bytes = face.data.as_ref().as_ref().len();
    eprintln!(
        "adv-text {role}: requested={:?} default={:?} resolved={family:?} source={source:?} face_index={} sha256={sha256} font_bytes={font_bytes} height={} width={} weight={} italic={} em={em:.3} cell={cell} backend=portable/skrifa+zeno profile_sha256={profile_sha256}",
        request.face,
        request.default,
        face.index,
        request.height,
        request.width,
        request.weight,
        request.italic
    );
}
fn touch_file(order: &mut VecDeque<PathBuf>, path: &std::path::Path) {
    if let Some(pos) = order.iter().position(|entry| entry == path) {
        order.remove(pos);
        order.push_back(path.to_path_buf());
    }
}
fn file_bytes(path: &std::path::Path) -> Result<FontBytes, TextError> {
    #[cfg(target_vendor = "apple")]
    if let Some(bytes) = apple::system_font_bytes(path) {
        return Ok(bytes);
    }
    Ok(Arc::new(std::fs::read(path).map_err(font_error)?))
}

/// A face source's bytes. Files come through the store's bounded cache, so a
/// collection's faces and repeated lookups read the file once.
fn source_bytes(store: &mut FaceStore, source: &Source) -> Result<FontBytes, TextError> {
    let path = match source {
        Source::Binary(bytes) => return Ok(Arc::clone(bytes)),
        Source::File(path) => path,
    };
    if let Some(bytes) = store.files.get(path).cloned() {
        touch_file(&mut store.file_order, path);
        return Ok(bytes);
    }
    let length = std::fs::metadata(path).map_err(font_error)?.len();
    if length > MAX_SYSTEM_FONT_BYTES as u64 {
        return Err(TextError::Font("system font exceeds data limit".into()));
    }
    let bytes = file_bytes(path)?;
    let length = bytes.as_ref().as_ref().len();
    if length > MAX_SYSTEM_FONT_BYTES {
        return Err(TextError::Font("system font exceeds data limit".into()));
    }
    // Keep a bounded number of shared collection files. Font owners
    // independently retain data after an entry is evicted.
    while store.files.len() >= 32 || store.file_bytes + length > MAX_SYSTEM_FONT_BYTES {
        let Some(old) = store.file_order.pop_front() else {
            break;
        };
        if let Some(evicted) = store.files.remove(&old) {
            store.file_bytes -= evicted.as_ref().as_ref().len();
        }
        let evicted_source = old.display().to_string();
        store.faces.retain(|_, face| face.source != evicted_source);
    }
    store.file_bytes += length;
    store.file_order.push_back(path.clone());
    store.files.insert(path.clone(), Arc::clone(&bytes));
    Ok(bytes)
}

fn load_file_coverages(path: &std::path::Path) -> Result<Arc<[Arc<FaceCoverage>]>, TextError> {
    let meta = std::fs::metadata(path).map_err(font_error)?;
    let len = meta.len();
    if len > MAX_SYSTEM_FONT_BYTES as u64 {
        return Err(TextError::Font("system font exceeds data limit".into()));
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let key = (path.to_path_buf(), len, mtime);
    {
        let mut cache = file_coverage_cache()
            .lock()
            .map_err(|_| TextError::Font("font coverage cache lock poisoned".into()))?;
        if let Some(coverages) = cache.get(&key) {
            return Ok(Arc::clone(coverages));
        }
    }
    let cmaps = discovery::file_cmaps(path).map_err(font_error)?;
    let mut parsed: HashMap<usize, Arc<FaceCoverage>> = HashMap::new();
    let empty = Arc::new(FaceCoverage::empty());
    let mut coverages = Vec::with_capacity(cmaps.len());
    for cmap in cmaps {
        match cmap {
            None => coverages.push(Arc::clone(&empty)),
            Some(bytes) => {
                let ptr = bytes.as_ptr() as usize;
                if let Some(existing) = parsed.get(&ptr) {
                    coverages.push(Arc::clone(existing));
                } else {
                    let font = FontRef::new(&bytes).map_err(font_error)?;
                    let cov = Arc::new(FaceCoverage::from_font(&font));
                    parsed.insert(ptr, Arc::clone(&cov));
                    coverages.push(cov);
                }
            }
        }
    }
    let coverages: Arc<[Arc<FaceCoverage>]> = Arc::from(coverages);
    let mut cache = file_coverage_cache()
        .lock()
        .map_err(|_| TextError::Font("font coverage cache lock poisoned".into()))?;
    while cache.len() >= FILE_COVERAGE_CAPACITY {
        cache.pop_lru();
    }
    cache.insert(key, Arc::clone(&coverages));
    Ok(coverages)
}

fn face_coverage(
    db: &Database,
    store: &Mutex<FaceStore>,
    id: ID,
) -> Result<Arc<FaceCoverage>, TextError> {
    let source_and_index = {
        let mut guard = store
            .lock()
            .map_err(|_| TextError::Font("font cache lock poisoned".into()))?;
        if let Some(cov) = guard.coverage.get(&id) {
            return Ok(Arc::clone(cov));
        }
        if let Some(face) = guard.faces.peek(&id).cloned() {
            let cov = Arc::new(FaceCoverage::from_font(&face.font()?));
            guard.coverage.insert(id, Arc::clone(&cov));
            return Ok(cov);
        }
        let info = db
            .face(id)
            .ok_or_else(|| TextError::Font("font face no longer registered".into()))?;
        match &info.source {
            Source::Binary(bytes) => {
                let font =
                    FontRef::from_index(bytes.as_ref().as_ref(), info.index).map_err(font_error)?;
                let cov = Arc::new(FaceCoverage::from_font(&font));
                guard.coverage.insert(id, Arc::clone(&cov));
                return Ok(cov);
            }
            Source::File(path) => {
                if let Some(file_covs) = guard.file_coverages.get(path) {
                    let cov = file_covs
                        .get(info.index as usize)
                        .cloned()
                        .ok_or_else(|| TextError::Font("invalid font face index".into()))?;
                    guard.coverage.insert(id, Arc::clone(&cov));
                    return Ok(cov);
                }
                if let Some(bytes) = guard.files.get(path).cloned() {
                    let font = FontRef::from_index(bytes.as_ref().as_ref(), info.index)
                        .map_err(font_error)?;
                    let cov = Arc::new(FaceCoverage::from_font(&font));
                    guard.coverage.insert(id, Arc::clone(&cov));
                    return Ok(cov);
                }
                (path.clone(), info.index)
            }
        }
    };
    let (path, index) = source_and_index;
    let file_covs = load_file_coverages(&path)?;
    let cov = file_covs
        .get(index as usize)
        .cloned()
        .ok_or_else(|| TextError::Font("invalid font face index".into()))?;
    let mut guard = store
        .lock()
        .map_err(|_| TextError::Font("font cache lock poisoned".into()))?;
    guard.file_coverages.insert(path, file_covs);
    guard.coverage.insert(id, Arc::clone(&cov));
    Ok(cov)
}

fn load_face(
    db: &Database,
    store: &Mutex<FaceStore>,
    id: ID,
    profile: Option<&profile::Loaded>,
) -> Result<Arc<Face>, TextError> {
    let mut store = store
        .lock()
        .map_err(|_| TextError::Font("font cache lock poisoned".into()))?;
    if let Some(face) = store.faces.get(&id).cloned() {
        if let Source::File(path) = &face.info.source {
            touch_file(&mut store.file_order, path);
        }
        return Ok(face);
    }
    let info = db
        .face(id)
        .ok_or_else(|| TextError::Font("font face no longer registered".into()))?
        .clone();
    let data = source_bytes(&mut store, &info.source)?;
    let source = match &info.source {
        Source::Binary(_) => profile
            .and_then(|profile| profile.paths.get(&id))
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "guest resource".to_owned()),
        Source::File(path) => path.display().to_string(),
    };
    let face = Arc::new(Face {
        data,
        index: info.index,
        info,
        source,
        sha256: std::sync::OnceLock::new(),
        unicode_span: std::sync::OnceLock::new(),
        vertical_subst: std::sync::OnceLock::new(),
    });
    face.font()?;
    while store.faces.len() >= FACE_CACHE_CAPACITY {
        store.faces.pop_lru();
    }
    store.faces.insert(id, Arc::clone(&face));
    Ok(face)
}

fn validate_font(request: &FontRequest) -> Result<(), TextError> {
    if request.height.unsigned_abs() > 16384 || request.width.unsigned_abs() > 16384 {
        return Err(TextError::Font("invalid font dimensions".into()));
    }
    Ok(())
}
fn normalized_name(name: &str) -> String {
    name.trim_start_matches('@').to_lowercase()
}
fn legacy_matches(db: &Database, store: &Mutex<FaceStore>, face: &FaceInfo, name: &str) -> bool {
    if let Ok(guard) = store.lock()
        && let Some(cached) = guard.legacy_families.get(&face.id)
    {
        return cached.iter().any(|family| family == name);
    }
    let names: Vec<String> = match &face.source {
        Source::File(path) => discovery::face_metadata(path, face.index, false)
            .ok()
            .and_then(|(data, _)| {
                FontRef::new(&data)
                    .ok()
                    .map(|font| legacy_families(&font).map(|f| f.to_lowercase()).collect())
            })
            .unwrap_or_default(),
        Source::Binary(_) => db
            .with_face_data(face.id, |data, index| {
                FontRef::from_index(data, index)
                    .ok()
                    .map(|font| legacy_families(&font).map(|f| f.to_lowercase()).collect())
                    .unwrap_or_default()
            })
            .unwrap_or_default(),
    };
    let matched = names.iter().any(|family| family == name);
    if let Ok(mut guard) = store.lock() {
        guard.legacy_families.insert(face.id, names);
    }
    matched
}
/// The family name GDI reports for a face: the requested spelling when it
/// names the face, else the legacy family in the guest UI language, else in
/// English. A vertical request keeps its `@`.
fn reported_family(
    font: &FontRef<'_>,
    info: &FaceInfo,
    requested: Option<&str>,
    language: Option<&str>,
) -> String {
    let vertical = requested.is_some_and(|name| name.starts_with('@'));
    let strings = || font.localized_strings(skrifa::string::StringId::FAMILY_NAME);
    let family = requested
        .and_then(|name| {
            let name = normalized_name(name);
            legacy_families(font)
                .chain(info.families.iter().map(|family| family.0.clone()))
                .find(|family| family.to_lowercase() == name)
        })
        .or_else(|| {
            strings()
                .find(|name| language.is_some() && name.language() == language)
                .or_else(|| strings().english_or_first())
                .map(|name| name.to_string())
        })
        .or_else(|| info.families.first().map(|family| family.0.clone()))
        .unwrap_or_default();
    if vertical {
        format!("@{family}")
    } else {
        family
    }
}
/// The name ID 1 family in every language the font provides.
fn legacy_families<'a>(font: &FontRef<'a>) -> impl Iterator<Item = String> + 'a {
    font.localized_strings(skrifa::string::StringId::FAMILY_NAME)
        .map(|name| name.to_string())
}
fn is_cjk_encoding(encoding: Encoding) -> bool {
    matches!(
        encoding,
        Encoding::Japanese
            | Encoding::SimplifiedChinese
            | Encoding::TraditionalChinese
            | Encoding::Korean
            | Encoding::Johab
    )
}
/// The bitmap families every Windows installs as `.fon` files, which no
/// player supplies.
fn is_bitmap_family(name: &str) -> bool {
    matches!(
        name,
        "system"
            | "terminal"
            | "fixedsys"
            | "ms sans serif"
            | "ms serif"
            | "small fonts"
            | "courier"
            | "modern"
            | "roman"
            | "script"
    )
}
/// Whether the outline metrics of a missing family's substitute name the
/// requested family. The aliases every Windows registers under
/// `FontSubstitutes` name no font of their own, so GDI reports the real family.
fn keeps_requested_name(name: &str) -> bool {
    let regional = ["arial ", "courier new ", "times new roman "]
        .iter()
        .find_map(|family| name.strip_prefix(family))
        .is_some_and(|region| matches!(region, "baltic" | "ce" | "cyr" | "greek" | "tur"));
    !(name.is_empty()
        || regional
        || matches!(
            name,
            "ms shell dlg" | "ms shell dlg 2" | "helv" | "helvetica" | "times" | "tms rmn"
        ))
}
/// Standard Windows CJK families with a strict 1:2 halfwidth-to-fullwidth grid.
fn is_fixed_cjk_family(name: &str) -> bool {
    matches!(
        name,
        "ms gothic"
            | "ｍｓ ゴシック"
            | "ms ゴシック"
            | "ms mincho"
            | "ｍｓ 明朝"
            | "ms 明朝"
            | "simsun"
            | "宋体"
            | "nsimsun"
            | "新宋体"
            | "simsun-extb"
            | "simhei"
            | "黑体"
            | "fangsong"
            | "仿宋"
            | "fangsong_gb2312"
            | "kaiti"
            | "楷体"
            | "kaiti_gb2312"
            | "mingliu"
            | "細明體"
            | "细明体"
            | "mingliu_hkscs"
            | "mingliu-extb"
            | "gulim"
            | "굴림"
            | "gulimche"
            | "굴림체"
            | "batang"
            | "바탕"
            | "batangche"
            | "바탕체"
            | "dotum"
            | "돋움"
            | "dotumche"
            | "돋움체"
            | "gungsuh"
            | "궁서"
            | "gungsuhche"
            | "궁서체"
    )
}
/// Standard Windows CJK families with proportional Latin advances.
fn is_proportional_cjk_family(name: &str) -> bool {
    matches!(
        name,
        "ms pgothic"
            | "ｍｓ ｐゴシック"
            | "ms pゴシック"
            | "ms ui gothic"
            | "ms pmincho"
            | "ｍｓ ｐ明朝"
            | "ms p明朝"
            | "meiryo"
            | "メイリオ"
            | "meiryo ui"
            | "yu gothic"
            | "游ゴシック"
            | "yu gothic ui"
            | "yu mincho"
            | "游明朝"
            | "microsoft yahei"
            | "微软雅黑"
            | "microsoft yahei ui"
            | "dengxian"
            | "等线"
            | "pmingliu"
            | "新細明體"
            | "pmingliu-extb"
            | "microsoft jhenghei"
            | "microsoft jhenghei ui"
            | "微軟正黑體"
            | "malgun gothic"
    )
}
fn duospace_fullwidth(code: u32, raw_advance: f32, em: f32) -> bool {
    match code {
        0x0000..=0x007f | 0xff61..=0xffdc | 0xffe8..=0xffee => false,
        0x00a7..=0x00a8
        | 0x00b0..=0x00b1
        | 0x00b7
        | 0x00d7
        | 0x00f7
        | 0x0391..=0x0451
        | 0x1100..=0x115f
        | 0x2010..=0x2027
        | 0x2030..=0x203e
        | 0x2100..=0x27bf
        | 0x2e80..=0xa4cf
        | 0xac00..=0xd7af
        | 0xf900..=0xfaff
        | 0xfe10..=0xfe6f
        | 0xff01..=0xff60
        | 0xffe0..=0xffe6
        | 0x20000..=0x3ffff => true,
        _ => raw_advance >= em * 0.75,
    }
}
fn fixed(request: &FontRequest) -> bool {
    matches!(request.pitch, Pitch::Fixed)
        || matches!(request.family, Family::Monospace)
        || matches!(
            request.default,
            Some(DefaultFont::Console | DefaultFont::Fixed | DefaultFont::SystemFixed)
        )
        || is_fixed_cjk_family(&normalized_name(&request.face))
}
/// Windows widens a face without a bold design by exactly one pixel, at
/// every size: the glyph extends to the right only (DEV-FONT-7).
fn synthetic_bold(request: &FontRequest, font: &FontRef<'_>, weight: u16) -> bool {
    normalized_weight(request) >= 600
        && weight < 600
        && font.axes().get_by_tag(skrifa::Tag::new(b"wght")).is_none()
}
fn normalized_weight(request: &FontRequest) -> i32 {
    if request.weight == 0 {
        400
    } else {
        request.weight.clamp(1, 1000)
    }
}
fn macos_cjk_families(region: &str) -> &'static [&'static str] {
    match region {
        "SC" => &[
            "PingFang SC",
            "Hiragino Sans GB",
            "Heiti SC",
            "Songti SC",
            "STHeiti",
        ],
        "TC" => &["PingFang TC", "Songti TC"],
        "KR" => &["Apple SD Gothic Neo", "AppleMyungjo"],
        _ => &[],
    }
}

fn families(request: &FontRequest) -> Vec<String> {
    let name = request.face.trim_start_matches('@').to_lowercase();
    let named_sans = matches!(
        name.as_str(),
        "simhei"
            | "黑体"
            | "黑體"
            | "微软雅黑"
            | "dengxian"
            | "等线"
            | "microsoft jhenghei"
            | "microsoft jhenghei ui"
            | "微軟正黑體"
            | "dotum"
            | "gulim"
            | "malgun gothic"
            | "돋움"
            | "굴림"
            | "ms gothic"
            | "ms pgothic"
            | "ｍｓ ゴシック"
            | "ｍｓ ｐゴシック"
    );
    let serif = !named_sans
        && (request.family == Family::Serif
            || name.contains("mincho")
            || name.contains("明朝")
            || name.contains("times")
            || (name.contains("serif") && !name.contains("sans"))
            || matches!(
                name.as_str(),
                "simsun"
                    | "nsimsun"
                    | "simsun-extb"
                    | "宋体"
                    | "新宋体"
                    | "宋體"
                    | "mingliu"
                    | "pmingliu"
                    | "mingliu-extb"
                    | "pmingliu-extb"
                    | "細明體"
                    | "新細明體"
                    | "batang"
                    | "바탕"
            ));
    // The repertoire chooses the regional CJK glyph forms before name-based
    // heuristics. Explicit installed/guest family names remain the first choice.
    let region = match request.encoding {
        Encoding::Japanese => Some("JP"),
        Encoding::SimplifiedChinese => Some("SC"),
        Encoding::TraditionalChinese => Some("TC"),
        Encoding::Korean | Encoding::Johab => Some("KR"),
        _ if matches!(
            name.as_str(),
            "simsun"
                | "nsimsun"
                | "simsun-extb"
                | "simhei"
                | "fangsong"
                | "kaiti"
                | "dengxian"
                | "宋体"
                | "新宋体"
                | "黑体"
                | "仿宋"
                | "楷体"
                | "等线"
                | "微软雅黑"
        ) =>
        {
            Some("SC")
        }
        _ if matches!(
            name.as_str(),
            "mingliu"
                | "pmingliu"
                | "mingliu-extb"
                | "pmingliu-extb"
                | "細明體"
                | "新細明體"
                | "microsoft jhenghei"
                | "microsoft jhenghei ui"
                | "微軟正黑體"
        ) =>
        {
            Some("TC")
        }
        _ if matches!(
            name.as_str(),
            "batang" | "dotum" | "gulim" | "malgun gothic" | "바탕" | "돋움" | "굴림"
        ) =>
        {
            Some("KR")
        }
        _ if name.contains("gothic")
            || name.contains("mincho")
            || name.contains("ゴシック")
            || name.contains("明朝") =>
        {
            Some("JP")
        }
        _ => None,
    };
    let japanese = region == Some("JP");
    let mut names = Vec::new();
    if request.default.is_none() && !request.face.is_empty() {
        names.push(request.face.clone());
    }
    if let Some(region) = region.filter(|&region| region != "JP") {
        if !serif && fixed(request) {
            names.push(format!("Noto Sans Mono CJK {region}"));
        }
        names.push(format!(
            "Noto {} CJK {region}",
            if serif { "Serif" } else { "Sans" }
        ));
        if serif {
            names.push(format!("Noto Sans CJK {region}"));
        }
        names.push(format!(
            "Noto {} {region}",
            if serif { "Serif" } else { "Sans" }
        ));
        names.extend(
            macos_cjk_families(region)
                .iter()
                .map(|name| (*name).to_owned()),
        );
    }
    if japanese {
        names.extend(
            if serif {
                &[
                    "Noto Serif CJK JP",
                    "Noto Serif JP",
                    "Hiragino Mincho ProN",
                    "IPAMincho",
                    "TakaoMincho",
                    "Noto Sans CJK JP",
                    "Droid Serif",
                ][..]
            } else if fixed(request) {
                &[
                    "Noto Sans Mono CJK JP",
                    "Noto Sans CJK JP",
                    "Noto Sans JP",
                    "Hiragino Kaku Gothic ProN",
                    "IPAGothic",
                    "TakaoGothic",
                    "Droid Sans Japanese",
                    "Droid Sans Fallback",
                ][..]
            } else {
                &[
                    "Noto Sans CJK JP",
                    "Noto Sans JP",
                    "Hiragino Kaku Gothic ProN",
                    "IPAGothic",
                    "TakaoGothic",
                    "Droid Sans Japanese",
                    "Droid Sans Fallback",
                ][..]
            }
            .iter()
            .map(|s| (*s).to_owned()),
        );
    }
    names.extend(
        if fixed(request) && !japanese {
            &[
                "Noto Sans Mono",
                "DejaVu Sans Mono",
                "Liberation Mono",
                "Menlo",
                "Courier New",
            ][..]
        } else if serif {
            &[
                "Noto Serif",
                "Liberation Serif",
                "DejaVu Serif",
                "Times New Roman",
                "Times",
            ][..]
        } else {
            &[
                "Roboto",
                "Noto Sans",
                "Liberation Sans",
                "DejaVu Sans",
                "Helvetica",
                "Arial",
            ][..]
        }
        .iter()
        .map(|s| (*s).to_owned()),
    );
    // Keep same-region coverage first even if the intended family is missing.
    let regions = match region {
        Some("SC") => ["SC", "TC", "JP", "KR"],
        Some("TC") => ["TC", "SC", "JP", "KR"],
        Some("KR") => ["KR", "JP", "SC", "TC"],
        _ => ["JP", "TC", "SC", "KR"],
    };
    for region in regions {
        if serif {
            names.push(format!("Noto Serif CJK {region}"));
        }
        names.push(format!("Noto Sans CJK {region}"));
        names.extend(
            macos_cjk_families(region)
                .iter()
                .map(|name| (*name).to_owned()),
        );
    }
    names.push("Droid Sans Fallback".to_owned());
    names
}
fn location(font: &FontRef<'_>, request: &FontRequest) -> Location {
    font.axes().location([
        (
            "wght",
            if request.weight == 0 {
                400.0
            } else {
                request.weight as f32
            },
        ),
        ("ital", u8::from(request.italic) as f32),
        ("slnt", if request.italic { -12.0 } else { 0.0 }),
    ])
}
fn ideographic_ascent(font: &FontRef<'_>) -> Option<f32> {
    let os2 = font.os2().ok()?;
    let upem = f32::from(font.head().ok()?.units_per_em());
    let ascent = f32::from(os2.s_typo_ascender());
    let descent = -f32::from(os2.s_typo_descender());
    let win_ascent = f32::from(os2.us_win_ascent());
    let win_descent = f32::from(os2.us_win_descent());
    // The Windows bounds can pad both sides of a CJK face's one-em
    // typographic box. Do not borrow that padding for a missing family.
    if ascent + descent != upem
        || ascent <= 0.0
        || descent < 0.0
        || win_ascent < ascent
        || win_descent < descent
        || win_ascent + win_descent == upem
        || !replacements::covers_cjk(font, os2.ul_code_page_range_1().unwrap_or(0))
    {
        return None;
    }
    Some(ascent)
}

fn cell_units(font: &FontRef<'_>, upem: f32, ideographic_ascent: Option<f32>) -> (f32, f32) {
    if let Some(ascent) = ideographic_ascent {
        return (ascent, upem - ascent);
    }
    if let Ok(os2) = font.os2() {
        let (asc, desc) = (os2.us_win_ascent() as f32, os2.us_win_descent() as f32);
        if asc + desc > 0.0 {
            return (asc, desc);
        }
    }
    let m = font.metrics(Size::unscaled(), LocationRef::default());
    (m.ascent.max(0.0), (-m.descent).max(0.0))
}
fn font_metrics(
    font: &FontRef<'_>,
    request: &FontRequest,
    ideographic_ascent: Option<f32>,
    duospace: bool,
) -> Result<(f32, f32, TextMetrics), TextError> {
    let loc = location(font, request);
    let units = font.metrics(Size::unscaled(), &loc);
    let upem = f32::from(units.units_per_em);
    let (asc, desc) = cell_units(font, upem, ideographic_ascent);
    if upem == 0.0 || asc + desc <= 0.0 {
        return Err(TextError::Font("font has invalid em/cell metrics".into()));
    }
    let em = if request.height < 0 {
        -request.height as f32
    } else if request.height > 0 {
        request.height as f32 * upem / (asc + desc)
    } else {
        16.0
    };
    let scale = em / upem;
    let m = font.metrics(Size::new(em), &loc);
    let average = if duospace {
        em * 0.5
    } else {
        m.average_width.unwrap_or(em * 0.5).abs().max(1.0)
    };
    let xscale = if request.width != 0 {
        request.width.unsigned_abs() as f32 / average
    } else {
        1.0
    };
    let orientation = request.glyph_angle.rem_euclid(1800);
    let rotated_truetype = orientation != 0 && font.glyf().is_ok();
    let ascent = (asc * scale).round() as i32;
    let descent = (desc * scale).round() as i32;
    let (ascent, descent) = if rotated_truetype {
        // GDI pads rotated TrueType cells by one pixel at either edge.
        // Oblique angles use the outline box instead of the Windows cell.
        if orientation == 900 {
            (ascent + 1, descent + 1)
        } else {
            let head = font.head().map_err(font_error)?;
            (
                (f32::from(head.y_max()) * scale).round() as i32 + 1,
                (-f32::from(head.y_min()) * scale).round() as i32 + 1,
            )
        }
    } else if request.height > 0 {
        (ascent, request.height - ascent)
    } else if ideographic_ascent.is_some() {
        (ascent, em.round() as i32 - ascent)
    } else {
        (ascent, descent)
    };
    let height = ascent + descent;
    let internal_leading = height - em.round() as i32;
    let metrics = TextMetrics {
        height,
        ascent,
        descent,
        internal_leading: if rotated_truetype {
            internal_leading
        } else {
            internal_leading.max(0)
        },
        external_leading: m.leading.max(0.0).round() as i32,
        average_width: (average * xscale).round().max(1.0) as i32,
        maximum_width: if duospace {
            (em * xscale).ceil() as i32
        } else {
            (m.max_width.unwrap_or(em).max(em) * xscale).ceil() as i32
        },
        weight: if request.weight == 0 {
            400
        } else {
            request.weight
        },
        overhang: 0,
        aspect_x: 96,
        aspect_y: 96,
        first_character: 0,
        last_character: 255,
        default_character: b'?',
        break_character: b' ',
        italic: request.italic,
        underline: request.underline,
        strikeout: request.strikeout,
        variable_pitch: !duospace && !m.is_monospace,
        vector: true,
        outline: true,
        device: false,
        family: request.family,
        encoding: request.encoding,
    };
    Ok((em, xscale, metrics))
}
fn enumeration_request(info: &FaceInfo, face: String) -> FontRequest {
    FontRequest {
        default: None,
        face,
        height: -16,
        width: 0,
        baseline_angle: 0,
        glyph_angle: 0,
        weight: i32::from(info.weight.0),
        italic: info.style != Style::Normal,
        underline: false,
        strikeout: false,
        encoding: Encoding::Automatic,
        precision: Precision::TrueType,
        clipping: Clipping {
            precision: ClipPrecision::Default,
            transform_rotation: false,
            force_outline: false,
            disable_association: false,
            embedded: false,
        },
        quality: Quality::Antialiased,
        pitch: if info.monospaced {
            Pitch::Fixed
        } else {
            Pitch::Variable
        },
        family: if info.monospaced {
            Family::Monospace
        } else {
            Family::Default
        },
    }
}

/// A face, a glyph and the character it stands for, if known.
type AdvanceKey = (ID, u32, Option<u32>);

pub(super) struct Font {
    request: FontRequest,
    database: Arc<Database>,
    store: Arc<Mutex<FaceStore>>,
    candidates: Vec<ID>,
    primary: Arc<Face>,
    profile: Option<Arc<profile::Loaded>>,
    resolved: Mutex<LruCache<u32, (Arc<Face>, GlyphId)>>,
    /// Advances by face, glyph and character: games measure the same text
    /// every frame, and each measurement parses the font's tables.
    advances: Mutex<LruCache<AdvanceKey, f32>>,
    hints: Mutex<BTreeMap<(ID, bool), HintingInstance>>,
    #[cfg(target_vendor = "apple")]
    core_fonts: Mutex<BTreeMap<ID, apple::CoreFont>>,
    em: f32,
    xscale: f32,
    duospace: bool,
    full_database_candidates: bool,
    metrics: TextMetrics,
    /// No face and no catalog replacement provides the requested family.
    unresolved: bool,
    /// The primary face stands in for a missing family that enumeration
    /// lists under the requested name.
    keeps_requested_name: bool,
}
impl Font {
    #[expect(
        clippy::too_many_arguments,
        reason = "internal constructor carries selected face state"
    )]
    fn new(
        backend: &Backend,
        request: &FontRequest,
        database: Arc<Database>,
        candidates: Vec<ID>,
        primary: Arc<Face>,
        profile: Option<Arc<profile::Loaded>>,
        cell: Option<f32>,
        duospace: bool,
        full_database_candidates: bool,
    ) -> Result<Self, TextError> {
        let font = primary.font()?;
        let (em, xscale, mut metrics) = font_metrics(&font, request, cell, duospace)?;
        metrics.encoding = realized(
            request.encoding,
            backend.ansi.unwrap_or(Encoding::Latin),
            &font,
        );
        if synthetic_bold(request, &font, primary.info.weight.0) {
            metrics.average_width += 1;
            metrics.maximum_width += 1;
        }
        diagnostic(
            request,
            &primary,
            "match",
            em,
            metrics.height,
            profile.as_deref(),
        );
        Ok(Self {
            request: request.clone(),
            database,
            store: Arc::clone(&backend.store),
            candidates,
            primary,
            profile,
            resolved: Mutex::default(),
            advances: Mutex::default(),
            hints: Mutex::default(),
            #[cfg(target_vendor = "apple")]
            core_fonts: Mutex::default(),
            em,
            xscale,
            duospace,
            full_database_candidates,
            metrics,
            unresolved: false,
            keeps_requested_name: false,
        })
    }
    pub(super) fn unresolved(&self) -> bool {
        self.unresolved
    }
    pub(super) fn metrics(&self) -> TextMetrics {
        self.metrics.clone()
    }
    /// GetTextMetricsW's UTF-16 first, last, default and break characters of
    /// the primary face, by the rules native GDI shows (recorded in Wine's
    /// gdi32 font tests). First and last span the Unicode cmap below U+FFFF;
    /// break follows OS/2 usFirstCharIndex and default is the code before it.
    /// Symbol cmaps report the F000 private-use page.
    pub(super) fn unicode_metrics(&self) -> Result<(TextMetrics, [u16; 4]), TextError> {
        let font = self.primary.font()?;
        let (first, last) = self.primary.unicode_span()?.unwrap_or((0, 0));
        let characters = if font.charmap().is_symbol() || (0xf000..0xf100).contains(&first) {
            [0, 0xf0ff, 0x1f, 0x20]
        } else {
            let os2_first = font.os2().map_or(0x20, |os2| os2.us_first_char_index());
            let break_character = match os2_first {
                0 | 1 => os2_first + 2,
                0x100.. => 0x20,
                code => code,
            };
            [
                first as u16,
                last as u16,
                break_character - 1,
                break_character,
            ]
        };
        Ok((self.metrics(), characters))
    }
    /// GDI's outline metrics of the primary face: typographic values from
    /// OS/2 (falling back to hhea and head when a face has no OS/2 table),
    /// Mac values from hhea, the box and minimum size from head and
    /// the underline and italic angle from post, scaled to this font's em
    /// as GDI scales them. Names are family, full (ID 4), subfamily (ID 2)
    /// and unique (ID 3); the family is the one enumeration reports.
    pub(super) fn outline_metrics(
        &self,
        language: Option<&str>,
    ) -> Result<OutlineMetrics, TextError> {
        let font = self.primary.font()?;
        let (hhea, head) = (
            font.hhea().map_err(font_error)?,
            font.head().map_err(font_error)?,
        );
        let os2 = font.os2().ok();
        let units = f32::from(head.units_per_em());
        if units == 0.0 {
            return Err(TextError::Font("font has no em square".into()));
        }
        let y = |value: i16| (f32::from(value) * self.em / units).round() as i32;
        let x = |value: i16| (f32::from(value) * self.em * self.xscale / units).round() as i32;
        let strikeout_size = os2.as_ref().map_or(0, |os2| os2.y_strikeout_size());
        let (italic_angle, underline_size, underline_position) = match font.post() {
            Ok(post) => (
                (post.italic_angle().to_f32() * 10.0).round() as i32,
                y(post.underline_thickness().to_i16()),
                y(post.underline_position().to_i16()),
            ),
            Err(_) => (0, y(strikeout_size), -y(strikeout_size)),
        };
        let mut panose = [0; 10];
        if let Some(os2) = &os2 {
            let bytes = os2.panose_10();
            panose[..bytes.len().min(10)].copy_from_slice(&bytes[..bytes.len().min(10)]);
        }
        // Simulated italic and bold, and underline and strikeout, show in
        // the selection flags; only the embedding bits of fsType remain.
        let mut selection = os2.as_ref().map_or_else(
            || {
                let mac_style = head.mac_style().bits();
                u32::from(mac_style & 2 != 0)
                    | (u32::from(mac_style & 1 != 0) << 5)
                    | (u32::from(mac_style & 3 == 0) << 6)
            },
            |os2| u32::from(os2.fs_selection().bits()),
        );
        if self.request.italic {
            selection |= 1;
        }
        if self.request.underline {
            selection |= 1 << 1;
        }
        if self.request.strikeout {
            selection |= 1 << 4;
        }
        if self.request.weight >= 600 {
            selection |= 1 << 5;
        }
        let name = |id| {
            font.localized_strings(id)
                .english_or_first()
                .map(|name| name.to_string())
                .unwrap_or_default()
        };
        // A presence check compares this name with the one enumeration listed.
        let family = if self.keeps_requested_name {
            self.request.face.clone()
        } else {
            let requested = self
                .request
                .default
                .is_none()
                .then_some(&*self.request.face);
            reported_family(&font, &self.primary.info, requested, language)
        };
        let point = |px: i16, py: i16| Point { x: x(px), y: y(py) };
        let mac_ascent = y(hhea.ascender().to_i16());
        let mac_descent = y(hhea.descender().to_i16());
        let mac_line_gap = y(hhea.line_gap().to_i16()).max(0) as u32;
        Ok(OutlineMetrics {
            text: self.metrics.clone(),
            panose,
            selection,
            embedding: os2
                .as_ref()
                .map_or(0, |os2| u32::from(os2.fs_type() & 0x30e)),
            caret_rise: i32::from(hhea.caret_slope_rise()),
            caret_run: i32::from(hhea.caret_slope_run()),
            italic_angle,
            em_units: u32::from(head.units_per_em()),
            ascent: os2
                .as_ref()
                .map_or(mac_ascent, |os2| y(os2.s_typo_ascender())),
            descent: os2
                .as_ref()
                .map_or(mac_descent, |os2| y(os2.s_typo_descender())),
            line_gap: os2
                .as_ref()
                .map_or(mac_line_gap, |os2| y(os2.s_typo_line_gap()).max(0) as u32),
            cap_height: os2
                .as_ref()
                .and_then(|os2| os2.s_cap_height())
                .map_or(0, |value| y(value).max(0) as u32),
            x_height: os2
                .as_ref()
                .and_then(|os2| os2.sx_height())
                .map_or(0, |value| y(value).max(0) as u32),
            bounds: TextBox {
                left: x(head.x_min()),
                top: y(head.y_max()),
                right: x(head.x_max()),
                bottom: y(head.y_min()),
            },
            mac_ascent,
            mac_descent,
            mac_line_gap,
            minimum_ppem: u32::from(head.lowest_rec_ppem()),
            subscript_size: os2.as_ref().map_or(Point { x: 0, y: 0 }, |os2| {
                point(os2.y_subscript_x_size(), os2.y_subscript_y_size())
            }),
            subscript_offset: os2.as_ref().map_or(Point { x: 0, y: 0 }, |os2| {
                point(os2.y_subscript_x_offset(), os2.y_subscript_y_offset())
            }),
            superscript_size: os2.as_ref().map_or(Point { x: 0, y: 0 }, |os2| {
                point(os2.y_superscript_x_size(), os2.y_superscript_y_size())
            }),
            superscript_offset: os2.as_ref().map_or(Point { x: 0, y: 0 }, |os2| {
                point(os2.y_superscript_x_offset(), os2.y_superscript_y_offset())
            }),
            strikeout_size: y(strikeout_size).max(0) as u32,
            strikeout_position: os2.as_ref().map_or(0, |os2| y(os2.y_strikeout_position())),
            underline_size,
            underline_position,
            names: [
                family,
                name(skrifa::string::StringId::FULL_NAME),
                name(skrifa::string::StringId::SUBFAMILY_NAME),
                name(skrifa::string::StringId::UNIQUE_ID),
            ],
        })
    }
    pub(super) fn quality(&self) -> Quality {
        self.request.quality
    }
    pub(super) fn logical_font(&self) -> FontRequest {
        let mut logical = self.request.clone();
        if logical.default.is_some() {
            // Describe the already selected default face and cell size. Font
            // discovery/profile selection has one owner in this provider.
            logical.default = None;
            logical.face = self
                .primary
                .info
                .families
                .first()
                .map(|name| name.0.clone())
                .unwrap_or_default();
            logical.height = self.metrics.height;
            logical.weight = self.metrics.weight;
            logical.pitch = if self.primary.info.monospaced {
                Pitch::Fixed
            } else {
                Pitch::Variable
            };
            logical.family = self.metrics.family;
        }
        logical
    }
    pub(super) fn resolved_character(&self, code: u32) -> Result<FontResolution, TextError> {
        let (face, glyph) = self.resolve(code)?;
        let mapped = face
            .font()?
            .charmap()
            .map(code)
            .filter(|glyph| glyph.to_u32() != 0);
        Ok(FontResolution {
            family: face
                .info
                .families
                .first()
                .map(|name| name.0.clone())
                .unwrap_or_default(),
            source: face.source.clone(),
            face_index: face.index,
            sha256: face.sha256().to_owned(),
            font_bytes: face.data.as_ref().as_ref().len(),
            glyph_index: glyph.to_u32(),
            default_glyph: code == 0 || mapped != Some(glyph),
            em_pixels: self.em,
            cell_pixels: self.metrics.height,
            horizontal_scale: self.xscale,
            profile_sha256: self.profile.as_ref().map(|profile| profile.sha256.clone()),
            backend: "portable/skrifa+zeno",
        })
    }
    fn default_glyph(&self) -> Result<(Arc<Face>, GlyphId), TextError> {
        let font = self.primary.font()?;
        let glyph = font
            .os2()
            .ok()
            .and_then(|os2| os2.us_default_char())
            .filter(|&code| code != 0)
            .and_then(|code| font.charmap().map(u32::from(code)))
            .filter(|glyph| glyph.to_u32() != 0)
            .unwrap_or(GlyphId::new(0));
        Ok((Arc::clone(&self.primary), glyph))
    }
    fn resolve(&self, code: u32) -> Result<(Arc<Face>, GlyphId), TextError> {
        // Counted runs retain NUL, including the selected face's default
        // glyph advance and outline rather than terminating the run. An
        // unpaired surrogate is an unmapped character of its own.
        if code == 0 || matches!(code, 0xd800..=0xdfff) {
            return self.default_glyph();
        }
        {
            let mut resolved = self
                .resolved
                .lock()
                .map_err(|_| TextError::Glyph("font resolution lock poisoned".into()))?;
            if let Some(found) = resolved.get(&code) {
                return Ok(found.clone());
            }
        }
        if char::from_u32(code).is_none() {
            return Err(TextError::Glyph("invalid Unicode scalar".into()));
        }
        let mut found = None;
        let primary_id = self.primary.info.id;
        // Check whether this codepoint is already known missing across the entire
        // non-symbol database generation (only valid for non-profile fonts whose
        // candidate list covers the full database).
        let can_use_negative_cache =
            self.full_database_candidates && !self.request.clipping.disable_association;
        let mut checked_negative = false;
        for &id in &self.candidates {
            if id == primary_id {
                let charmap = self.primary.font()?.charmap();
                if let Some(glyph) = charmap.map(code).filter(|glyph| glyph.to_u32() != 0) {
                    found = Some((Arc::clone(&self.primary), glyph));
                    break;
                }
                if self.request.clipping.disable_association {
                    break;
                }
                continue;
            }
            if can_use_negative_cache && !checked_negative {
                checked_negative = true;
                let mut store = self
                    .store
                    .lock()
                    .map_err(|_| TextError::Font("font cache lock poisoned".into()))?;
                if store.missing_codes.get(&code).is_some() {
                    break;
                }
            }
            let cov = face_coverage(&self.database, &self.store, id)?;
            // A symbol font maps ASCII into its private range; Windows never
            // links one for another font's text.
            if cov.is_symbol {
                continue;
            }
            if cov.contains(code) {
                let face = load_face(&self.database, &self.store, id, self.profile.as_deref())?;
                if let Some(glyph) = face
                    .font()?
                    .charmap()
                    .map(code)
                    .filter(|glyph| glyph.to_u32() != 0)
                {
                    found = Some((face, glyph));
                    break;
                }
            }
            if self.request.clipping.disable_association {
                break;
            }
        }
        if found.is_none() && can_use_negative_cache {
            let mut store = self
                .store
                .lock()
                .map_err(|_| TextError::Font("font cache lock poisoned".into()))?;
            while store.missing_codes.len() >= MISSING_CODES_CAPACITY {
                store.missing_codes.pop_lru();
            }
            store.missing_codes.insert(code, ());
        }
        // Missing coverage is a supported default-glyph result, as in GDI.
        // Unsupported font formats and malformed scalar inputs remain errors.
        let found = match found {
            Some(found) => found,
            None => {
                if std::env::var_os("ADV_TEXT_DIAGNOSTICS").is_some() {
                    eprintln!(
                        "adv-text missing coverage: requested={:?} code=U+{code:04X} selected_default_glyph=true",
                        self.request.face
                    );
                }
                self.default_glyph()?
            }
        };
        let mut resolved = self
            .resolved
            .lock()
            .map_err(|_| TextError::Glyph("font resolution lock poisoned".into()))?;
        if std::env::var_os("ADV_TEXT_DIAGNOSTICS").is_some()
            && found.0.info.id != primary_id
            && !resolved
                .values()
                .any(|(face, _)| face.info.id == found.0.info.id)
        {
            diagnostic(
                &self.request,
                &found.0,
                "fallback",
                self.em,
                self.metrics.height,
                self.profile.as_deref(),
            );
        }
        while resolved.len() >= RESOLVED_CACHE_CAPACITY {
            resolved.pop_lru();
        }
        resolved.insert(code, found.clone());
        Ok(found)
    }
    fn vertical_glyph(
        &self,
        font: &FontRef<'_>,
        glyph: GlyphId,
        code: Option<u32>,
        substituted: bool,
    ) -> bool {
        if !self.request.face.starts_with('@') {
            return false;
        }
        if substituted {
            return true;
        }
        let fullwidth = || {
            let loc = location(font, &self.request);
            font.glyph_metrics(Size::new(self.em), &loc)
                .advance_width(glyph)
                .is_some_and(|advance| advance >= self.em * 0.75)
        };
        match code {
            Some(0x0000..=0x007f | 0xff61..=0xffdc | 0xffe8..=0xffee) => false,
            Some(
                0x2010..=0x206f
                | 0x2100..=0x27bf
                | 0x3000..=0xd7ff
                | 0xe000..=0xfaff
                | 0xfe10..=0xfe6f
                | 0xff01..=0xff60
                | 0xffe0..=0xffe6
                | 0x20000..=0x3ffff,
            ) => true,
            Some(0x0080..=0x1fff) => {
                matches!(
                    self.metrics.encoding,
                    Encoding::SimplifiedChinese | Encoding::TraditionalChinese | Encoding::Korean
                ) && fullwidth()
            }
            Some(_) => false,
            None => fullwidth(),
        }
    }
    fn vertical_origin(
        &self,
        font: &FontRef<'_>,
        glyph: GlyphId,
        commands: &[Command],
    ) -> Result<(f32, f32), TextError> {
        let upem = f32::from(font.head().map_err(font_error)?.units_per_em());
        let scale = self.em / upem;
        let os2 = font.os2().ok();
        let fallback_tx = os2
            .as_ref()
            .filter(|table| table.s_typo_ascender() > 0)
            .map_or(self.metrics.ascent as f32, |table| {
                f32::from(table.s_typo_ascender()) * scale
            });
        let tx = if let Ok(vorg) = font.vorg() {
            f32::from(vorg.vertical_origin_y(glyph)) * scale
        } else if let Ok(vmtx) = font.vmtx()
            && let Some(tsb) = vmtx.side_bearing(glyph)
        {
            if let (Ok(glyf), Ok(loca)) = (font.glyf(), font.loca(None))
                && let Ok(Some(record)) = loca.get_glyf(glyph, &glyf)
            {
                (f32::from(record.y_max()) + f32::from(tsb)) * scale
            } else if !commands.is_empty() {
                zeno::bounds(commands, zeno::Fill::NonZero, None).max.y + f32::from(tsb) * scale
            } else {
                fallback_tx
            }
        } else {
            fallback_tx
        };
        let ty = os2
            .as_ref()
            .filter(|table| table.s_typo_ascender() > 0 && table.s_typo_descender() <= 0)
            .map_or(-(self.metrics.descent as f32), |table| {
                f32::from(table.s_typo_descender()) * scale
            });
        Ok((tx.round(), ty.round()))
    }
    fn duospace_target(
        &self,
        font: &FontRef<'_>,
        glyph: GlyphId,
        code: Option<u32>,
        vertical: bool,
    ) -> Option<(f32, f32)> {
        if !self.duospace || vertical {
            return None;
        }
        let code = code.filter(|&code| code != 0)?;
        if font.charmap().map(code) != Some(glyph) {
            return None;
        }
        let loc = location(font, &self.request);
        let raw = font
            .glyph_metrics(Size::new(self.em), &loc)
            .advance_width(glyph)?;
        let full = duospace_fullwidth(code, raw, self.em);
        let cell_width = (self.em * if full { 1.0 } else { 0.5 } * self.xscale).round();
        Some((raw * self.xscale, cell_width))
    }
    fn advance(&self, face: &Face, glyph: GlyphId, code: Option<u32>) -> Result<f32, TextError> {
        let key = (face.info.id, glyph.to_u32(), code);
        let mut advances = self
            .advances
            .lock()
            .map_err(|_| TextError::Glyph("glyph advance lock poisoned".into()))?;
        if let Some(&advance) = advances.get(&key) {
            return Ok(advance);
        }
        let font = face.font()?;
        let vertical = self.vertical_glyph(&font, glyph, code, false);
        let advance = self.advance_in_font(face, &font, glyph, code, vertical)?;
        while advances.len() >= RESOLVED_CACHE_CAPACITY {
            advances.pop_lru();
        }
        advances.insert(key, advance);
        Ok(advance)
    }
    fn advance_in_font(
        &self,
        face: &Face,
        font: &FontRef<'_>,
        glyph: GlyphId,
        code: Option<u32>,
        vertical: bool,
    ) -> Result<f32, TextError> {
        let bold = if synthetic_bold(&self.request, font, face.info.weight.0) {
            1.0
        } else {
            0.0
        };
        if vertical
            && let Ok(vmtx) = font.vmtx()
            && let Some(advance) = vmtx.advance(glyph)
        {
            let scale = self.em / f32::from(font.head().map_err(font_error)?.units_per_em());
            return Ok((f32::from(advance) * scale * self.xscale).round() + bold);
        }

        if let Some((_, cell_width)) = self.duospace_target(font, glyph, code, vertical) {
            return Ok(cell_width + bold);
        }
        let loc = location(font, &self.request);
        font.glyph_metrics(Size::new(self.em), &loc)
            .advance_width(glyph)
            .map(|n| (n * self.xscale).round() + bold)
            .ok_or_else(|| TextError::Glyph("invalid glyph advance".into()))
    }
    pub(super) fn run(&self, input: TextInput<'_>) -> Result<Vec<u32>, TextError> {
        match input {
            TextInput::Unicode(units) => Ok(characters(units).collect()),
            TextInput::Encoded(bytes) => {
                let (decoded, errors) =
                    codec(self.request.encoding)?.decode_without_bom_handling(bytes);
                if errors {
                    return Err(TextError::Font("invalid counted encoded text".into()));
                }
                Ok(decoded.chars().map(u32::from).collect())
            }
        }
    }
    pub(super) fn extent(&self, input: TextInput<'_>) -> Result<TextExtent, TextError> {
        let run = self.run(input)?;
        self.extent_run(&run)
    }
    fn extent_run(&self, run: &[u32]) -> Result<TextExtent, TextError> {
        if run.is_empty() {
            return Ok(TextExtent::default());
        }
        let mut width = 0i64;
        for &code in run {
            let (face, glyph) = self.resolve(code)?;
            width += self.advance(&face, glyph, Some(code))? as i64;
        }
        Ok(TextExtent {
            width: i32::try_from(width)
                .map_err(|_| TextError::Font("text extent overflow".into()))?,
            height: self.metrics.height,
        })
    }
    pub(super) fn unit_widths(&self, units: &[u16]) -> Result<Vec<i32>, TextError> {
        let mut widths = Vec::with_capacity(units.len());
        for code in characters(units) {
            if code > 0xffff {
                widths.push(0);
            }
            let (face, glyph) = self.resolve(code)?;
            let advance = self.advance(&face, glyph, Some(code))? as i64;
            let w = i32::try_from(advance)
                .map_err(|_| TextError::Font("text extent overflow".into()))?;
            widths.push(w);
        }
        Ok(widths)
    }
    pub(super) fn unicode_ranges(&self) -> Result<FontCoverage, TextError> {
        let font = self.primary.font()?;
        let codes: BTreeSet<_> = font
            .charmap()
            .mappings()
            .filter(|&(code, glyph)| code <= 65535 && glyph.to_u32() != 0)
            .map(|(code, _)| code as u16)
            .collect();
        let mut ranges: Vec<(u16, u16)> = Vec::new();
        for code in codes {
            if let Some((first, count)) = ranges.last_mut()
                && *count != u16::MAX
                && u32::from(*first) + u32::from(*count) == u32::from(code)
            {
                *count += 1;
            } else {
                ranges.push((code, 1));
            }
        }
        Ok(FontCoverage {
            flags: 0,
            glyphs: ranges.iter().map(|&(_, count)| u32::from(count)).sum(),
            ranges,
        })
    }

    fn spacing_index(&self, index: u32) -> Result<GlyphId, TextError> {
        let font = self.primary.font()?;
        let loc = location(&font, &self.request);
        let glyph = GlyphId::new(index);
        Ok(
            if font
                .glyph_metrics(Size::new(self.em), &loc)
                .advance_width(glyph)
                .is_some()
            {
                glyph
            } else {
                GlyphId::new(0)
            },
        )
    }

    pub(super) fn glyph_widths(
        &self,
        first: u32,
        count: u32,
        indices: Option<&[u16]>,
    ) -> Result<Vec<i32>, TextError> {
        (0..count)
            .map(|at| {
                let index = indices.map_or_else(
                    || first.saturating_add(at),
                    |indices| u32::from(indices[at as usize]),
                );
                Ok(self.advance(&self.primary, self.spacing_index(index)?, None)? as i32)
            })
            .collect()
    }

    pub(super) fn glyph_abc_widths(
        &self,
        first: u32,
        count: u32,
        indices: Option<&[u16]>,
    ) -> Result<Vec<AbcWidths>, TextError> {
        let characters: Vec<_> = (0..count)
            .map(|at| {
                Character::GlyphIndex(indices.map_or_else(
                    || first.saturating_add(at),
                    |indices| u32::from(indices[at as usize]),
                ))
            })
            .collect();
        self.character_abc_widths(&characters)
    }

    pub(super) fn character_abc_widths(
        &self,
        characters: &[Character],
    ) -> Result<Vec<AbcWidths>, TextError> {
        if !self.metrics.outline {
            return Err(TextError::Font("ABC query requires a scalable font".into()));
        }
        characters
            .iter()
            .map(|&character| {
                let character = match character {
                    Character::GlyphIndex(index) => {
                        Character::GlyphIndex(self.spacing_index(index)?.to_u32())
                    }
                    character => character,
                };
                let glyph = self.glyph(GlyphRequest {
                    character,
                    format: GlyphFormat::Metrics,
                    hinted: true,
                    transform: Transform::IDENTITY,
                })?;
                let metrics = glyph.metrics;
                Ok(AbcWidths {
                    left: metrics.origin_x,
                    ink: metrics.width,
                    right: i32::from(metrics.advance_x) - metrics.origin_x - metrics.width as i32,
                })
            })
            .collect()
    }

    #[cfg(target_vendor = "apple")]
    fn draw_apple_outline(
        &self,
        face: &Face,
        font: &FontRef<'_>,
        glyph: GlyphId,
        pen: &mut Pen,
    ) -> Result<(), TextError> {
        let mut core_fonts = self
            .core_fonts
            .lock()
            .map_err(|_| TextError::Glyph("CoreText font cache lock poisoned".into()))?;
        let core_font = match core_fonts.entry(face.info.id) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let cached = self
                    .store
                    .lock()
                    .map_err(|_| TextError::Glyph("font cache lock poisoned".into()))?
                    .core_descriptors
                    .get(&face.info.id)
                    .cloned();
                let descriptor = match cached {
                    Some(descriptor) => descriptor,
                    None => {
                        let resolved = apple::descriptor_for_face(face)?;
                        self.store
                            .lock()
                            .map_err(|_| TextError::Glyph("font cache lock poisoned".into()))?
                            .core_descriptors
                            .insert(face.info.id, resolved.clone());
                        resolved
                    }
                };
                entry.insert(apple::create_font(
                    face,
                    font,
                    descriptor.as_ref(),
                    self.em,
                    &self.request,
                )?)
            }
        };
        apple::draw_outline(core_font, glyph, pen)
    }

    pub(super) fn glyph(&self, request: GlyphRequest) -> Result<Glyph, TextError> {
        let (face, glyph, code) = match request.character {
            Character::GlyphIndex(index) => (Arc::clone(&self.primary), GlyphId::new(index), None),
            Character::Unicode(code) => {
                let (face, glyph) = self.resolve(code)?;
                (face, glyph, Some(code))
            }
            Character::Encoded(code) => {
                // GDI ignores the high word of an ANSI glyph selector. SBCS
                // repertoires also ignore the high byte; DBCS uses it only
                // when it is a lead byte in the selected repertoire.
                let bytes = (code as u16).to_be_bytes();
                let lead = match self.request.encoding {
                    Encoding::Japanese => matches!(bytes[0], 0x81..=0x9f | 0xe0..=0xfc),
                    Encoding::Korean
                    | Encoding::SimplifiedChinese
                    | Encoding::TraditionalChinese => matches!(bytes[0], 0x81..=0xfe),
                    _ => false,
                };
                let bytes = if lead { &bytes[..] } else { &bytes[1..] };
                // GDI's ANSI glyph conversion substitutes '?' for an invalid
                // packed DBCS sequence. Counted run decoding stays strict.
                let (decoded, errors) =
                    codec(self.request.encoding)?.decode_without_bom_handling(bytes);
                let decoded = if errors { "?" } else { decoded.as_ref() };
                let mut chars = decoded.chars();
                let code = chars
                    .next()
                    .filter(|_| chars.next().is_none())
                    .map(u32::from)
                    .ok_or_else(|| {
                        TextError::Glyph("encoded glyph does not decode to one scalar".into())
                    })?;
                let (face, glyph) = self.resolve(code)?;
                (face, glyph, Some(code))
            }
        };
        let font = face.font()?;
        let base_glyph = glyph;
        let glyph = if self.request.face.starts_with('@')
            && let Some(code) = code
            && code > 0x7f
            && let Some(c) = char::from_u32(code)
        {
            face.vertical_glyph_id(&font, code, c, glyph)?
        } else {
            glyph
        };
        let vertical = self.vertical_glyph(&font, glyph, code, glyph != base_glyph);

        let loc = location(&font, &self.request);
        let outlines = font.outline_glyphs();
        let italic = self.request.italic
            && face.info.style == Style::Normal
            && font.axes().get_by_tag(skrifa::Tag::new(b"ital")).is_none()
            && font.axes().get_by_tag(skrifa::Tag::new(b"slnt")).is_none();
        let fit = self.duospace_target(&font, glyph, code, vertical);
        let mut pen = Pen {
            commands: Vec::new(),
            transform: Transform::IDENTITY,
            xscale: self.xscale,
            italic: italic && fit.is_none(),
        };
        if let Some(outline) = outlines.get(glyph) {
            if request.hinted {
                let mono = request.format == GlyphFormat::Monochrome
                    || self.request.quality == Quality::Monochrome;
                let mut hints = self
                    .hints
                    .lock()
                    .map_err(|_| TextError::Glyph("font hinter lock poisoned".into()))?;
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    hints.entry((face.info.id, mono))
                {
                    let hint = HintingInstance::new(
                        &outlines,
                        Size::new(self.em),
                        &loc,
                        if mono {
                            Target::Mono
                        } else {
                            Target::Smooth {
                                mode: Default::default(),
                                symmetric_rendering: false,
                                preserve_linear_metrics: true,
                            }
                        },
                    )
                    .map_err(|e| TextError::Glyph(format!("font hinting: {e}")))?;
                    entry.insert(hint);
                }
                outline
                    .draw(
                        DrawSettings::hinted(&hints[&(face.info.id, mono)], false),
                        &mut pen,
                    )
                    .map_err(|e| TextError::Glyph(format!("glyph outline: {e}")))?;
            } else {
                outline
                    .draw(DrawSettings::unhinted(Size::new(self.em), &loc), &mut pen)
                    .map_err(|e| TextError::Glyph(format!("glyph outline: {e}")))?;
            }
        } else {
            #[cfg(target_vendor = "apple")]
            if font.table_data(skrifa::Tag::new(b"hvgl")).is_some() {
                self.draw_apple_outline(&face, &font, glyph, &mut pen)?;
            } else {
                return Err(TextError::Glyph(
                    "glyph has no supported scalable outline (embedded bitmap/color fonts unsupported)"
                        .into(),
                ));
            }
            #[cfg(not(target_vendor = "apple"))]
            return Err(TextError::Glyph(
                "glyph has no supported scalable outline (embedded bitmap/color fonts unsupported)"
                    .into(),
            ));
        }
        if let Some((raw_advance, cell_width)) = fit {
            synthesis::fit_horizontal(&mut pen.commands, raw_advance, cell_width);
            if italic {
                synthesis::shear_italic(&mut pen.commands, self.xscale);
            }
        }
        if synthetic_bold(&self.request, &font, face.info.weight.0) {
            synthesis::embolden(&mut pen.commands, 1.0);
        }
        if vertical && !pen.commands.is_empty() {
            let (tx, ty) = self.vertical_origin(&font, glyph, &pen.commands)?;
            for command in &mut pen.commands {
                *command = synthesis::rotate_vertical(*command, tx, ty);
            }
        }
        let matrix = compose(rotation(self.request.glyph_angle), request.transform);
        if matrix != Transform::IDENTITY {
            for command in &mut pen.commands {
                *command = synthesis::transform(*command, matrix);
            }
        }
        let advance = self.advance_in_font(&face, &font, glyph, code, vertical)?;
        let (advance_x, advance_y) = transform_point(
            compose(rotation(self.request.baseline_angle), request.transform),
            advance,
            0.0,
        );
        let advance = |n: f32| {
            i16::try_from(n.round() as i32)
                .map_err(|_| TextError::Glyph("glyph advance overflow".into()))
        };
        let bounds = zeno::bounds(&pen.commands, zeno::Fill::NonZero, None);
        let (left, bottom, right, top) = if pen.commands.is_empty() {
            (0.0, 0.0, 0.0, 0.0)
        } else {
            (
                bounds.min.x.floor(),
                bounds.min.y.floor(),
                bounds.max.x.ceil(),
                bounds.max.y.ceil(),
            )
        };
        // GDI clips an upright glyph to its font's cell, so no box reaches
        // above the ascent or below the descent (DEV-FONT-8).
        let (bottom, top) = if matrix == Transform::IDENTITY {
            let ascent = self.metrics.ascent as f32;
            let bottom = bottom.max(-(self.metrics.descent as f32)).min(ascent);
            (bottom, top.min(ascent).max(bottom))
        } else {
            (bottom, top)
        };
        if [left, bottom, right, top]
            .iter()
            .any(|n| !n.is_finite() || n.abs() > 32767.0)
        {
            return Err(TextError::Glyph("transformed glyph bounds overflow".into()));
        }
        let metrics = GlyphMetrics {
            width: (right - left) as u32,
            height: (top - bottom) as u32,
            origin_x: left as i32,
            origin_y: top as i32,
            advance_x: advance(advance_x)?,
            // Outline coordinates point upwards; cell advances use the
            // top-down pixel coordinate system of the text API.
            advance_y: advance(-advance_y)?,
        };
        let (data, required_bytes) = match request.format {
            // GGO_METRICS has a positive success result even for spaces;
            // Microsoft's API does not define that native result as a bitmap
            // allocation size. The portable result names the 20-byte metrics
            // record, without publishing any glyph payload.
            GlyphFormat::Metrics => (GlyphData::None, 20),
            GlyphFormat::QuadraticOutline | GlyphFormat::CubicOutline => {
                let contours = contours(&pen.commands, request.format)?;
                let bytes = contours
                    .iter()
                    .try_fold(0u32, |sum, contour| {
                        contour
                            .curves
                            .iter()
                            .try_fold(sum.checked_add(16)?, |sum, curve| {
                                let n = match curve {
                                    Curve::Line(p) | Curve::Quadratic(p) | Curve::Cubic(p) => {
                                        p.len()
                                    }
                                };
                                sum.checked_add(4 + u32::try_from(n).ok()?.checked_mul(8)?)
                            })
                    })
                    .ok_or_else(|| TextError::Glyph("glyph outline size overflow".into()))?;
                (GlyphData::Outline(contours), bytes)
            }
            format => {
                let width = metrics.width as usize;
                let height = metrics.height as usize;
                let row = if format == GlyphFormat::Monochrome {
                    width.div_ceil(8)
                } else {
                    width
                };
                let pitch = (row + 3) & !3;
                let size = pitch.checked_mul(height).ok_or_else(|| {
                    TextError::Glyph("glyph bitmap exceeds allocation limit".into())
                })?;
                let coverage_size = width
                    .checked_mul(height)
                    .filter(|&n| {
                        n.checked_add(size)
                            .is_some_and(|total| total <= 16 * 1024 * 1024)
                    })
                    .ok_or_else(|| {
                        TextError::Glyph("glyph coverage and bitmap exceed allocation limit".into())
                    })?;
                let mut bitmap = vec![0; size];
                if width != 0 && height != 0 {
                    let path: Vec<_> = pen
                        .commands
                        .iter()
                        .map(|command| command.transform(&zeno::Transform::scale(1.0, -1.0)))
                        .collect();
                    let mut coverage = vec![0; coverage_size];
                    zeno::Mask::new(&path)
                        .size(metrics.width, metrics.height)
                        .offset([-left, top])
                        .render_into(&mut coverage, None);
                    let levels = match format {
                        GlyphFormat::Gray2 => 4,
                        GlyphFormat::Gray4 => 16,
                        _ => 64,
                    };
                    for y in 0..height {
                        for x in 0..width {
                            let value = coverage[y * width + x];
                            if format == GlyphFormat::Monochrome {
                                if value >= 128 {
                                    bitmap[y * pitch + x / 8] |= 0x80 >> (x % 8);
                                }
                            } else {
                                bitmap[y * pitch + x] =
                                    ((u32::from(value) * levels + 127) / 255) as u8;
                            }
                        }
                    }
                }
                (GlyphData::Bitmap(bitmap), size as u32)
            }
        };
        Ok(Glyph {
            metrics,
            required_bytes,
            data,
        })
    }
}

fn codec(encoding: Encoding) -> Result<&'static encoding_rs::Encoding, TextError> {
    use encoding_rs::{
        BIG5, EUC_KR, GBK, MACINTOSH, SHIFT_JIS, WINDOWS_874, WINDOWS_1250, WINDOWS_1251,
        WINDOWS_1252, WINDOWS_1253, WINDOWS_1254, WINDOWS_1255, WINDOWS_1256, WINDOWS_1257,
        WINDOWS_1258,
    };
    Ok(match encoding {
        Encoding::Latin | Encoding::Automatic => WINDOWS_1252,
        Encoding::Japanese => SHIFT_JIS,
        Encoding::Korean => EUC_KR,
        Encoding::SimplifiedChinese => GBK,
        Encoding::TraditionalChinese => BIG5,
        Encoding::Greek => WINDOWS_1253,
        Encoding::Turkish => WINDOWS_1254,
        Encoding::Vietnamese => WINDOWS_1258,
        Encoding::Hebrew => WINDOWS_1255,
        Encoding::Arabic => WINDOWS_1256,
        Encoding::Baltic => WINDOWS_1257,
        Encoding::Cyrillic => WINDOWS_1251,
        Encoding::Thai => WINDOWS_874,
        Encoding::EasternEuropean => WINDOWS_1250,
        Encoding::MacRoman => MACINTOSH,
        Encoding::Symbol | Encoding::Johab | Encoding::Oem | Encoding::Reserved(_) => {
            return Err(TextError::Font(
                "portable encoded repertoire is unsupported; supply decoded Unicode".into(),
            ));
        }
    })
}
/// The charset a request realizes, as GDI's font mapper reports it: a
/// default or Macintosh request takes the ANSI code page's charset when the
/// face declares it and Western otherwise; Windows never realizes Macintosh.
fn realized(requested: Encoding, ansi: Encoding, font: &FontRef<'_>) -> Encoding {
    if !matches!(
        requested,
        Encoding::Automatic | Encoding::MacRoman | Encoding::Reserved(_)
    ) {
        return requested;
    }
    let codepages = font
        .os2()
        .ok()
        .and_then(|os2| os2.ul_code_page_range_1())
        .unwrap_or(0);
    if enumeration::declares(codepages, ansi) {
        ansi
    } else {
        Encoding::Latin
    }
}
fn rotation(angle: i32) -> Transform {
    let angle = (angle.rem_euclid(3600) as f64 / 10.0).to_radians();
    let (sin, cos) = angle.sin_cos();
    Transform {
        xx: (cos * 65536.0).round() as i32,
        xy: (sin * 65536.0).round() as i32,
        yx: (-sin * 65536.0).round() as i32,
        yy: (cos * 65536.0).round() as i32,
    }
}
fn compose(a: Transform, b: Transform) -> Transform {
    let mul = |x: i32, y: i32, z: i32, w: i32| {
        ((i64::from(x) * i64::from(y) + i64::from(z) * i64::from(w)) / 65536) as i32
    };
    Transform {
        xx: mul(a.xx, b.xx, a.xy, b.yx),
        xy: mul(a.xx, b.xy, a.xy, b.yy),
        yx: mul(a.yx, b.xx, a.yy, b.yx),
        yy: mul(a.yx, b.xy, a.yy, b.yy),
    }
}
fn transform_point(matrix: Transform, x: f32, y: f32) -> (f32, f32) {
    (
        (matrix.xx as f32 * x + matrix.yx as f32 * y) / 65536.0,
        (matrix.xy as f32 * x + matrix.yy as f32 * y) / 65536.0,
    )
}
struct Pen {
    commands: Vec<Command>,
    transform: Transform,
    xscale: f32,
    italic: bool,
}
impl Pen {
    fn point(&self, x: f32, y: f32) -> Vector {
        let (x, y) = transform_point(
            self.transform,
            (x + if self.italic { y * 0.21256 } else { 0.0 }) * self.xscale,
            y,
        );
        Vector::new(x, y)
    }
}
impl OutlinePen for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.commands.push(Command::MoveTo(self.point(x, y)));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.commands.push(Command::LineTo(self.point(x, y)));
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.commands
            .push(Command::QuadTo(self.point(x1, y1), self.point(x, y)));
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.commands.push(Command::CurveTo(
            self.point(x1, y1),
            self.point(x2, y2),
            self.point(x, y),
        ));
    }
    fn close(&mut self) {
        self.commands.push(Command::Close);
    }
}
fn contours(commands: &[Command], format: GlyphFormat) -> Result<Vec<Contour>, TextError> {
    let point = |p: Vector| Point {
        x: (p.x * 65536.0).round() as i32,
        y: (p.y * 65536.0).round() as i32,
    };
    let mut contours: Vec<Contour> = Vec::new();
    let mut current = Vector::ZERO;
    for &command in commands {
        let curve = match command {
            Command::MoveTo(p) => {
                contours.push(Contour {
                    start: point(p),
                    curves: Vec::new(),
                });
                current = p;
                continue;
            }
            Command::LineTo(p) => {
                current = p;
                Curve::Line(vec![point(p)])
            }
            Command::QuadTo(control, p) => {
                let curve = if format == GlyphFormat::CubicOutline {
                    Curve::Cubic(vec![
                        point(current + (control - current) * (2.0 / 3.0)),
                        point(p + (control - p) * (2.0 / 3.0)),
                        point(p),
                    ])
                } else {
                    Curve::Quadratic(vec![point(control), point(p)])
                };
                current = p;
                curve
            }
            Command::CurveTo(a, b, p) => {
                if format == GlyphFormat::QuadraticOutline {
                    let contour = contours
                        .last_mut()
                        .ok_or_else(|| TextError::Glyph("invalid outline path".into()))?;
                    quadratic::append([current, a, b, p], &mut contour.curves);
                    current = p;
                    continue;
                }
                current = p;
                Curve::Cubic(vec![point(a), point(b), point(p)])
            }
            Command::Close => {
                if let Some(contour) = contours.last() {
                    current = Vector::new(
                        contour.start.x as f32 / 65536.0,
                        contour.start.y as f32 / 65536.0,
                    );
                }
                continue;
            }
        };
        contours
            .last_mut()
            .ok_or_else(|| TextError::Glyph("invalid outline path".into()))?
            .curves
            .push(curve);
    }
    Ok(contours)
}

pub(super) fn paint(
    text: &mut Text,
    request: &FontRequest,
    paint: Paint<'_>,
    mut pixels: Pixels<'_>,
) -> Result<(), TextError> {
    let (run, metrics, format, direct_width) = {
        let font = text.font(request)?;
        let run = font.run(paint.input)?;
        let metrics = font.metrics();
        let format = if font.request.quality == Quality::Monochrome {
            GlyphFormat::Monochrome
        } else {
            GlyphFormat::Gray8
        };
        let direct_width = font.request.baseline_angle == 0 && !font.request.face.starts_with('@');
        (run, metrics, format, direct_width)
    };
    let mut size = if direct_width {
        TextExtent {
            width: 0,
            height: if run.is_empty() { 0 } else { metrics.height },
        }
    } else {
        text.font(request)?.extent_run(&run)?
    };
    // Prepare every glyph before touching pixel storage so unsupported fonts or
    // characters cannot turn a failed call into a partially drawn run.
    let mut glyphs = Vec::with_capacity(run.len());
    let mut unique: HashMap<u32, Arc<Glyph>> = HashMap::new();
    let mut prepared_bytes = 0usize;
    let mut total_width = 0i64;
    for code in run {
        let glyph = if let Some(glyph) = unique.get(&code) {
            Arc::clone(glyph)
        } else {
            let glyph = text.glyph(
                request,
                GlyphRequest {
                    character: Character::Unicode(code),
                    format,
                    hinted: true,
                    transform: Transform::IDENTITY,
                },
            )?;
            prepared_bytes = prepared_bytes
                .checked_add(glyph.data.cache_bytes())
                .filter(|&n| n <= 32 * 1024 * 1024)
                .ok_or_else(|| {
                    TextError::Glyph("text run glyph storage exceeds allocation limit".into())
                })?;
            unique.insert(code, Arc::clone(&glyph));
            glyph
        };
        if direct_width {
            total_width += i64::from(glyph.metrics.advance_x);
        }
        glyphs.push(glyph);
    }
    if direct_width {
        size.width = i32::try_from(total_width)
            .map_err(|_| TextError::Font("text extent overflow".into()))?;
    }
    let x = i64::from(paint.origin.x)
        - match paint.horizontal {
            Horizontal::Left => 0,
            Horizontal::Center => i64::from(size.width) / 2,
            Horizontal::Right => i64::from(size.width),
        };
    let top = i64::from(paint.origin.y)
        - match paint.vertical {
            Vertical::Top => 0,
            Vertical::Baseline => i64::from(metrics.ascent),
            Vertical::Bottom => i64::from(metrics.height),
        };
    let baseline = top + i64::from(metrics.ascent);
    let rect = |left: i64, top: i64, right: i64, bottom: i64| (left, top, right, bottom);
    let fill = |pixels: &mut Pixels<'_>, r: (i64, i64, i64, i64), color: [u8; 3]| {
        let r = clipped(pixels, paint.clip, r);
        for py in r.1..r.3 {
            for px in r.0..r.2 {
                blend(pixels, px, py, color, 255);
            }
        }
    };
    if let Some(r) = paint.fill {
        fill(
            &mut pixels,
            rect(
                i64::from(r.left),
                i64::from(r.top),
                i64::from(r.right),
                i64::from(r.bottom),
            ),
            paint.background,
        );
    }
    if paint.opaque_background {
        fill(
            &mut pixels,
            rect(
                x,
                top,
                x + i64::from(size.width),
                top + i64::from(metrics.height),
            ),
            paint.background,
        );
    }
    let mut cursor = x;
    for glyph in glyphs {
        let GlyphData::Bitmap(bytes) = &glyph.data else {
            return Err(TextError::Glyph("paint glyph is not a bitmap".into()));
        };
        let width = glyph.metrics.width as usize;
        let row = if format == GlyphFormat::Monochrome {
            width.div_ceil(8)
        } else {
            width
        };
        let pitch = (row + 3) & !3;
        let left = cursor + i64::from(glyph.metrics.origin_x);
        let top = baseline - i64::from(glyph.metrics.origin_y);
        let r = clipped(
            &pixels,
            paint.clip,
            rect(
                left,
                top,
                left + i64::from(glyph.metrics.width),
                top + i64::from(glyph.metrics.height),
            ),
        );
        for py in r.1..r.3 {
            for px in r.0..r.2 {
                let gx = (px - left) as usize;
                let gy = (py - top) as usize;
                let coverage = if format == GlyphFormat::Monochrome {
                    if bytes[gy * pitch + gx / 8] & (0x80 >> (gx % 8)) != 0 {
                        255
                    } else {
                        0
                    }
                } else {
                    (u32::from(bytes[gy * pitch + gx]) * 255 + 32) / 64
                };
                if coverage != 0 {
                    blend(&mut pixels, px, py, paint.foreground, coverage);
                }
            }
        }
        cursor += i64::from(glyph.metrics.advance_x);
    }
    let thickness = (metrics.height / 16).max(1) as i64;
    if request.underline {
        fill(
            &mut pixels,
            rect(x, baseline + thickness, cursor, baseline + thickness * 2),
            paint.foreground,
        );
    }
    if request.strikeout {
        fill(
            &mut pixels,
            rect(
                x,
                baseline - i64::from(metrics.ascent) / 3,
                cursor,
                baseline - i64::from(metrics.ascent) / 3 + thickness,
            ),
            paint.foreground,
        );
    }
    Ok(())
}
fn clipped(
    pixels: &Pixels<'_>,
    clip: Option<TextBox>,
    rect: (i64, i64, i64, i64),
) -> (i64, i64, i64, i64) {
    let bounds = pixels.bounds;
    let mut r = (
        rect.0.max(i64::from(bounds.x)),
        rect.1.max(i64::from(bounds.y)),
        rect.2.min(i64::from(bounds.x + bounds.w)),
        rect.3.min(i64::from(bounds.y + bounds.h)),
    );
    if let Some(c) = clip {
        r = (
            r.0.max(i64::from(c.left)),
            r.1.max(i64::from(c.top)),
            r.2.min(i64::from(c.right)),
            r.3.min(i64::from(c.bottom)),
        );
    }
    r
}
pub(super) fn blend(pixels: &mut Pixels<'_>, x: i64, y: i64, color: [u8; 3], coverage: u32) {
    let row = (y - i64::from(pixels.bounds.y)) as usize * pixels.pitch as usize;
    let column = (x - i64::from(pixels.bounds.x)) as u32;
    if pixels.format.indexed() {
        // Indexed paints resolve both colours up front and only supply full coverage.
        pixels
            .format
            .put_index(&mut pixels.bytes[row..], column, color[0]);
        return;
    }
    let bytes = pixels.format.bytes() as usize;
    let at = row + column as usize * bytes;
    let target = &mut pixels.bytes[at..at + bytes];
    let mut pixel = pixels.format.decode(target);
    for (slot, source) in pixel[..3].iter_mut().zip(color.into_iter().rev()) {
        *slot = ((u32::from(*slot) * (255 - coverage) + u32::from(source) * coverage + 127) / 255)
            as u8;
    }
    let encoded = pixels.format.encode(pixel);
    target.copy_from_slice(&encoded[..bytes]);
}

#[cfg(test)]
mod tests {
    use super::*;
    // spec: DEV-FONT-1 DEV-FONT-4 DEV-FONT-5
    #[test]
    fn enumeration_snapshots_and_matching_follow_resource_changes() {
        let single = include_bytes!("../../tests/fixtures/font-resource.ttf");
        let collection = include_bytes!("../../tests/fixtures/font-resource.ttc");
        let mut text = Text::with_font_directories(&[]);
        text.add_file_resource(single, true).unwrap();
        let name = "adv collection two";
        let request = font(name);
        let mode = FontEnumeration::FamiliesEx(Encoding::Automatic);
        let snapshot = |text: &Text| text.enumeration_snapshot(Some(name), mode).unwrap();
        let full = |text: &Text| text.enumeration_snapshot(None, mode).unwrap();
        let contains_family = |rows: &[EnumeratedFont]| {
            rows.iter()
                .any(|row| row.font.face.eq_ignore_ascii_case(name))
        };

        let all = full(&text);
        assert!(Arc::ptr_eq(&all, &full(&text)));
        assert!(!contains_family(&all));
        let missing = snapshot(&text);
        assert!(missing[0].substitute);
        assert!(Arc::ptr_eq(&missing, &snapshot(&text)));
        assert_eq!(
            text.resolved_character(&request, 66).unwrap().family,
            "ADV Resource Fixture"
        );

        let (id, _) = text.add_file_resource(collection, true).unwrap();
        let visible = snapshot(&text);
        assert!(!visible.is_empty());
        assert!(visible.iter().all(|row| !row.substitute));
        assert!(Arc::ptr_eq(&visible, &snapshot(&text)));
        assert!(contains_family(&full(&text)));
        assert_eq!(
            text.resolved_character(&request, 66).unwrap().family,
            "ADV Collection Two"
        );
        assert!(text.remove_resource(id).unwrap());
        assert!(!contains_family(&full(&text)));
        let removed = snapshot(&text);
        assert!(removed[0].substitute);
        assert!(!Arc::ptr_eq(&missing, &removed));
        assert!(!visible[0].substitute);
        assert_eq!(
            text.resolved_character(&request, 66).unwrap().family,
            "ADV Resource Fixture"
        );

        let (id, _) = text.add_file_resource(collection, false).unwrap();
        assert!(snapshot(&text).is_empty());
        assert!(!contains_family(&full(&text)));
        assert_eq!(
            text.resolved_character(&request, 66).unwrap().family,
            "ADV Collection Two"
        );
        assert!(text.remove_resource(id).unwrap());
        assert!(snapshot(&text)[0].substitute);
    }

    // spec: DEV-FONT-2
    #[test]
    #[cfg_attr(target_os = "android", ignore = "reads host fixture files")]
    fn system_fonts_over_the_limit_are_not_listed() {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let mut db = Database::new();
        db.load_font_file(fixtures.join("font-resource.ttf"))
            .unwrap();
        db.load_font_file(fixtures.join("font-resource.ttc"))
            .unwrap();
        let single = std::fs::metadata(fixtures.join("font-resource.ttf"))
            .unwrap()
            .len();
        let collection = std::fs::metadata(fixtures.join("font-resource.ttc"))
            .unwrap()
            .len();
        assert_ne!(single, collection);
        let limit = single.min(collection);
        let kept = if single == limit {
            "font-resource.ttf"
        } else {
            "font-resource.ttc"
        };
        remove_oversized(&mut db, limit);
        assert!(db.faces().next().is_some());
        assert!(db.faces().all(|face| matches!(&face.source,
            Source::File(path) if path.ends_with(kept))));
    }
    #[test]
    // spec: DEV-FONT-5
    fn private_and_unnamed_families_are_not_listed() {
        assert!(listed("PingFang SC"));
        assert!(listed("宋体"));
        assert!(!listed(".SF NS"));
        assert!(!listed(""));
    }
    #[test]
    // spec: DEV-FONT-2
    fn facestore_eviction_keeps_hot_files_and_unaffected_faces() {
        let mut order = VecDeque::from([PathBuf::from("a.ttf"), PathBuf::from("b.ttf")]);
        touch_file(&mut order, std::path::Path::new("a.ttf"));
        assert_eq!(
            order,
            VecDeque::from([PathBuf::from("b.ttf"), PathBuf::from("a.ttf")])
        );
    }
    fn font(face: &str) -> FontRequest {
        FontRequest {
            default: None,
            face: face.into(),
            height: -40,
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
        }
    }

    #[test]
    fn regional_macos_families_follow_noto_and_preserve_requested_family_priority() {
        for (encoding, region, expected) in [
            (
                Encoding::SimplifiedChinese,
                "SC",
                &[
                    "PingFang SC",
                    "Hiragino Sans GB",
                    "Heiti SC",
                    "Songti SC",
                    "STHeiti",
                ][..],
            ),
            (
                Encoding::TraditionalChinese,
                "TC",
                &["PingFang TC", "Songti TC"][..],
            ),
            (
                Encoding::Korean,
                "KR",
                &["Apple SD Gothic Neo", "AppleMyungjo"][..],
            ),
            (
                Encoding::Johab,
                "KR",
                &["Apple SD Gothic Neo", "AppleMyungjo"][..],
            ),
        ] {
            for family in [Family::SansSerif, Family::Serif] {
                let mut request = font("Guest Family");
                request.encoding = encoding;
                request.family = family;
                let names = families(&request);
                assert_eq!(names[0], "Guest Family");
                let start = names.iter().position(|name| name == expected[0]).unwrap();
                assert_eq!(&names[start..start + expected.len()], expected);
                let noto = format!(
                    "Noto {} {region}",
                    if family == Family::Serif {
                        "Serif"
                    } else {
                        "Sans"
                    }
                );
                assert_eq!(names[start - 1], noto);
                assert!(
                    start
                        < names
                            .iter()
                            .position(|name| name == "Times New Roman" || name == "Arial")
                            .unwrap()
                );
            }
        }
    }

    // spec: DEV-FONT-2 DEV-FONT-6
    #[test]
    #[cfg_attr(target_os = "android", ignore = "reads host fixture files")]
    fn cmap_coverage_matches_full_font_and_avoids_disk_thrashing_on_missing_glyphs() {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        for name in ["font-resource.ttf", "font-resource.ttc"] {
            let path = fixtures.join(name);
            let full_bytes = std::fs::read(&path).unwrap();
            let cmaps = load_file_coverages(&path).unwrap();
            assert!(!cmaps.is_empty());
            for (index, cov) in cmaps.iter().enumerate() {
                let full_font = FontRef::from_index(&full_bytes, index as u32).unwrap();
                let expected = FaceCoverage::from_font(&full_font);
                assert_eq!(cov.is_symbol, expected.is_symbol, "{name}[{index}]");
                assert_eq!(cov.ranges, expected.ranges, "{name}[{index}]");
            }
        }

        // Resolving a codepoint absent from every candidate must NOT load other
        // fixture files into FaceStore::files and must record the negative miss.
        let mut text = Text::with_font_directories(std::slice::from_ref(&fixtures));
        let req = font("ADV Resource Fixture");
        let _ = text.metrics(&req).unwrap();
        let files_before = text.backend.store.lock().unwrap().files.len();
        let missing = text.resolved_character(&req, 0x10_fffd).unwrap();
        assert!(missing.default_glyph);
        let store = text.backend.store.lock().unwrap();
        assert_eq!(
            store.files.len(),
            files_before,
            "missing-glyph fallback must not read unrelated font files into FaceStore::files"
        );
        assert!(
            store.missing_codes.contains_key(&0x10_fffd),
            "missing codepoint must be cached for the database generation"
        );
        drop(store);

        // Repeat lookup with another font size hits negative cache with same result.
        let mut req2 = req.clone();
        req2.height = -24;
        let missing2 = text.resolved_character(&req2, 0x10_fffd).unwrap();
        assert!(missing2.default_glyph);
        assert_eq!(missing2.family, missing.family);
    }

    // spec: DEV-FONT-10
    #[test]
    fn cached_vertical_substitution_matches_rustybuzz_exactly() {
        let mut text = Text::with_font_directories(&[]);
        text.add_file_resource(
            include_bytes!("../../tests/fixtures/font-resource-japanese.ttf"),
            true,
        )
        .unwrap();
        text.add_file_resource(
            include_bytes!("../../tests/fixtures/font-resource-japanese-cff.otf"),
            true,
        )
        .unwrap();

        let check_face = |face: &Face, codes: &[u32]| {
            let font = face.font().unwrap();
            let rb_face = rustybuzz::Face::from_slice(face.data.as_ref().as_ref(), face.index)
                .expect("rustybuzz face");
            for &code in codes {
                let Some(c) = char::from_u32(code) else {
                    continue;
                };
                let Some(base) = font.charmap().map(code).filter(|g| g.to_u32() != 0) else {
                    continue;
                };
                let actual = face.vertical_glyph_id(&font, code, c, base).unwrap();
                let mut buffer = rustybuzz::UnicodeBuffer::new();
                buffer.add(c, 0);
                buffer.set_direction(rustybuzz::Direction::TopToBottom);
                buffer.guess_segment_properties();
                let shaped = rustybuzz::shape(&rb_face, &[], buffer);
                let expected = shaped
                    .glyph_infos()
                    .first()
                    .map_or(base, |g| GlyphId::new(g.glyph_id));
                assert_eq!(
                    actual, expected,
                    "vertical substitution mismatch for {} U+{code:04X}",
                    face.source
                );
            }
        };

        let sample_codes: Vec<u32> = [
            0x3001, 0x3002, 0x3008, 0x3009, 0x300a, 0x300b, 0x300c, 0x300d, 0x300e, 0x300f, 0x3010,
            0x3011, 0x3014, 0x3015, 0x301c, 0x3041, 0x3042, 0x3044, 0x3063, 0x30fc, 0x30a2, 0x4e00,
            0x4e2d, 0x56fd, 0x6c38, 0x2014, 0x2026, 0xff08, 0xff09, 0xff0c, 0xff0e, 0xff1a, 0xff1b,
            0xff3b, 0xff3d, 0xff5b, 0xff5d, 0xff5e,
        ]
        .to_vec();

        for family in ["ADV Japanese Fixture", "ADV Japanese CFF Fixture"] {
            let mut req = font(family);
            req.encoding = Encoding::Japanese;
            let realized = text.font(&req).unwrap();
            check_face(&realized.primary, &sample_codes);
        }

        // Verify a font with NO GSUB/morx/mort tables still applies HarfBuzz's
        // Unicode vertical punctuation fallback (e.g. U+3002 -> U+FE12).
        let stripped_ttf = {
            let mut bytes =
                include_bytes!("../../tests/fixtures/font-resource-japanese.ttf").to_vec();
            let num_tables = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
            for i in 0..num_tables {
                let off = 12 + i * 16;
                if matches!(&bytes[off..off + 4], b"GSUB" | b"morx" | b"mort") {
                    bytes[off..off + 4].copy_from_slice(b"XXXX");
                }
            }
            bytes
        };
        let mut stripped_text = Text::with_font_directories(&[]);
        stripped_text
            .add_file_resource(&stripped_ttf, true)
            .unwrap();
        let mut req = font("ADV Japanese Fixture");
        req.encoding = Encoding::Japanese;
        let stripped = stripped_text.font(&req).unwrap();
        assert!(stripped.primary.font().unwrap().gsub().is_err());
        check_face(&stripped.primary, &sample_codes);

        // Also test against an installed macOS GSUB `vert` CJK font when present.
        #[cfg(target_os = "macos")]
        {
            let mut sys = Text::default();
            for family in ["Hiragino Sans GB", "Hiragino Mincho ProN", "PingFang SC"] {
                let mut req = font(family);
                req.encoding = Encoding::Japanese;
                if let Ok(realized) = sys.font(&req) {
                    let primary = Arc::clone(&realized.primary);
                    check_face(&primary, &sample_codes);
                }
            }
        }
    }

    // spec: DEV-FONT-2
    #[test]
    fn resolved_cache_evicts_lru_instead_of_clearing() {
        let mut text = Text::with_font_directories(&[]);
        text.add_file_resource(
            include_bytes!("../../tests/fixtures/font-resource.ttf"),
            true,
        )
        .unwrap();
        let req = font("ADV Resource Fixture");
        let realized = text.font(&req).unwrap();
        let _ = realized.resolve(b'A' as u32).unwrap();
        for code in 0x100u32..(0x100 + RESOLVED_CACHE_CAPACITY as u32 + 16) {
            let _ = realized.resolve(code).unwrap();
            if code.is_multiple_of(512) {
                let _ = realized.resolve(b'A' as u32).unwrap();
            }
        }
        let resolved = realized.resolved.lock().unwrap();
        assert_eq!(resolved.len(), RESOLVED_CACHE_CAPACITY);
        assert!(resolved.contains_key(&(b'A' as u32)));
        assert!(!resolved.contains_key(&0x100u32));
    }
}
