//! Offline word lookup in dictionaries the player imports in Yomitan's
//! format, version 3 (HOST-OVL-12).
//!
//! An import turns the archive into one file per dictionary: the entries in
//! compressed blocks, then the sorted keys, then a footer that locates both.
//! A lookup reads the few pages of keys and the blocks it needs, so a large
//! dictionary costs no memory while a game runs. Definitions keep only the
//! elements in [`simplify`], and never any markup.
mod deinflect;

use crate::{game_storage::worker, save_archive};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};
use tauri::{AppHandle, State};

#[cfg(unix)]
use std::os::unix::fs::FileExt;

#[cfg(windows)]
mod positioned;
#[cfg(windows)]
use positioned::ReadAt;

const MAGIC: &[u8; 8] = b"HTDICT01";
const EXTENSION: &str = "dict";
/// The longest text a lookup tries, in characters.
const LONGEST: usize = 24;
/// Longer than any dictionary form the longest text can come from.
const LONGEST_KEY: usize = LONGEST + 2;
const BLOCK: usize = 32 * 1024;
const PAGE_ROWS: usize = 64;
/// How many words one lookup shows.
const WORDS: usize = 12;

const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;
const MAX_BANK: u64 = 64 * 1024 * 1024;
const MAX_TOTAL: u64 = 2 * 1024 * 1024 * 1024;

// Only these error codes cross IPC.
type Error = &'static str;

#[derive(Serialize, Deserialize)]
struct Footer {
    title: String,
    revision: String,
    attribution: String,
    added: u64,
    terms: u64,
    details: u64,
    /// Where each block starts, and where the last one ends.
    blocks: Vec<u64>,
    /// Where each page of keys starts, with its first key.
    pages: Vec<(u64, String)>,
    end: u64,
}

#[derive(Serialize, Deserialize)]
enum Record {
    Term {
        text: String,
        reading: String,
        tags: String,
        class: u8,
        score: f64,
        definitions: Vec<Value>,
    },
    Pitch {
        reading: String,
        /// The mora after which the pitch falls. Zero means it never does.
        falls: Vec<u32>,
    },
    Frequency {
        reading: Option<String>,
        text: String,
    },
}

const TERM: u8 = 0;
const DETAIL: u8 = 1;

/// Where a record is: its block, and its offset there.
type Place = (u32, u32);

struct Row {
    key: std::ops::Range<usize>,
    kind: u8,
    place: Place,
}

struct Writer {
    file: BufWriter<File>,
    written: u64,
    block: Vec<u8>,
    blocks: Vec<u64>,
    keys: String,
    rows: Vec<Row>,
}

impl Writer {
    fn new(file: File) -> Self {
        Self {
            file: BufWriter::new(file),
            written: 0,
            block: Vec::new(),
            blocks: vec![0],
            keys: String::new(),
            rows: Vec::new(),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.written += bytes.len() as u64;
        self.file.write_all(bytes)
    }

    fn add(&mut self, record: &Record, keys: &[&str], kind: u8) -> io::Result<()> {
        let place = (self.blocks.len() as u32 - 1, self.block.len() as u32);
        let mut used = false;
        for (i, key) in keys.iter().enumerate() {
            if key.is_empty() || keys[..i].contains(key) || key.chars().count() > LONGEST_KEY {
                continue;
            }
            let start = self.keys.len();
            self.keys.push_str(key);
            let key = start..self.keys.len();
            self.rows.push(Row { key, kind, place });
            used = true;
        }
        if !used {
            return Ok(());
        }
        let bytes = serde_json::to_vec(record)?;
        self.block
            .extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        self.block.extend_from_slice(&bytes);
        if self.block.len() >= BLOCK {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        let packed = miniz_oxide::deflate::compress_to_vec(&self.block, 6);
        self.block.clear();
        self.write(&packed)?;
        self.blocks.push(self.written);
        Ok(())
    }

    fn finish(mut self, mut footer: Footer) -> io::Result<()> {
        self.flush()?;
        let keys = std::mem::take(&mut self.keys);
        let mut rows = std::mem::take(&mut self.rows);
        // Rows with the same key keep the order of the dictionary.
        rows.sort_by(|a, b| keys[a.key.clone()].cmp(&keys[b.key.clone()]));
        for page in rows.chunks(PAGE_ROWS) {
            footer
                .pages
                .push((self.written, keys[page[0].key.clone()].into()));
            let mut bytes = Vec::new();
            for row in page {
                let key = keys[row.key.clone()].as_bytes();
                bytes.extend_from_slice(&[key.len() as u8, row.kind]);
                bytes.extend_from_slice(key);
                bytes.extend_from_slice(&row.place.0.to_le_bytes());
                bytes.extend_from_slice(&row.place.1.to_le_bytes());
            }
            self.write(&bytes)?;
        }
        footer.blocks = std::mem::take(&mut self.blocks);
        footer.end = self.written;
        let bytes = serde_json::to_vec(&footer)?;
        self.write(&bytes)?;
        self.write(&footer.end.to_le_bytes())?;
        self.write(MAGIC)?;
        self.file.into_inner()?.sync_all()
    }
}

struct Dictionary {
    id: String,
    file: File,
    bytes: u64,
    footer: Footer,
}

fn corrupt() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidData)
}

impl Dictionary {
    fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let bytes = file.metadata()?.len();
        let tail = bytes.checked_sub(16).ok_or_else(corrupt)?;
        let read = |from: u64, to: u64| {
            let mut data = vec![0; to.checked_sub(from).ok_or_else(corrupt)? as usize];
            file.read_exact_at(&mut data, from)?;
            Ok::<_, io::Error>(data)
        };
        let end = read(tail, bytes)?;
        if end[8..] != *MAGIC {
            return Err(corrupt());
        }
        let start = u64::from_le_bytes(*end.first_chunk().unwrap());
        let footer = serde_json::from_slice(&read(start, tail)?)?;
        let id = path.file_stem().and_then(|s| s.to_str());
        Ok(Self {
            id: id.ok_or_else(corrupt)?.into(),
            file,
            bytes,
            footer,
        })
    }

    fn read(&self, from: u64, to: u64) -> io::Result<Vec<u8>> {
        let mut data = vec![0; to.checked_sub(from).ok_or_else(corrupt)? as usize];
        self.file.read_exact_at(&mut data, from)?;
        Ok(data)
    }

    /// Where the records of `key` are.
    fn find(&self, key: &str, kind: u8) -> io::Result<Vec<Place>> {
        let pages = &self.footer.pages;
        // Its rows can start at the end of the page before the first one
        // that begins with it.
        let first = pages.partition_point(|(_, first)| first.as_str() < key);
        let mut found = Vec::new();
        for at in first.saturating_sub(1)..pages.len() {
            if pages[at].1.as_str() > key {
                break;
            }
            let end = pages.get(at + 1).map_or(self.footer.end, |page| page.0);
            let page = self.read(pages[at].0, end)?;
            let mut rest = page.as_slice();
            while let [len, row_kind, tail @ ..] = rest {
                let (name, tail) = tail
                    .split_at_checked(usize::from(*len))
                    .ok_or_else(corrupt)?;
                let (block, tail) = tail.split_first_chunk().ok_or_else(corrupt)?;
                let (offset, tail) = tail.split_first_chunk().ok_or_else(corrupt)?;
                if name == key.as_bytes() && *row_kind == kind {
                    found.push((u32::from_le_bytes(*block), u32::from_le_bytes(*offset)));
                }
                rest = tail;
            }
        }
        Ok(found)
    }

    fn record(&self, place: Place, blocks: &mut HashMap<u32, Vec<u8>>) -> io::Result<Record> {
        let (block, offset) = place;
        let data = match blocks.entry(block) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let at = block as usize;
                let [from, to] = *self.footer.blocks.get(at..at + 2).ok_or_else(corrupt)? else {
                    return Err(corrupt());
                };
                let packed = self.read(from, to)?;
                new.insert(miniz_oxide::inflate::decompress_to_vec(&packed).map_err(|_| corrupt())?)
            }
        };
        let data = data.get(offset as usize..).ok_or_else(corrupt)?;
        let (len, data) = data.split_first_chunk().ok_or_else(corrupt)?;
        let data = data.get(..u32::from_le_bytes(*len) as usize);
        Ok(serde_json::from_slice(data.ok_or_else(corrupt)?)?)
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

/// Reduce a definition to text, arrays and a few plain elements, which the
/// overlay draws itself. Links, images, styles and attributes are dropped.
pub(crate) fn simplify(value: &Value, out: &mut Vec<Value>) {
    let object = match value {
        Value::String(more) => {
            if let Some(Value::String(last)) = out.last_mut() {
                last.push_str(more);
            } else if !more.is_empty() {
                out.push(more.as_str().into());
            }
            return;
        }
        Value::Array(items) => return items.iter().for_each(|item| simplify(item, out)),
        Value::Object(object) => object,
        _ => return,
    };
    let style = |name| !value["style"][name].is_null();
    let tag = match text(&value["tag"]) {
        "br" => return out.push(json!({ "tag": "br" })),
        "rp" => return,
        "img" => {
            let label = ["alt", "title", "description"]
                .iter()
                .find_map(|name| object.get(*name)?.as_str());
            return simplify(&label.unwrap_or("").into(), out);
        }
        tag @ ("small" | "ruby" | "rt" | "ul" | "ol" | "li" | "div" | "table" | "tr" | "td"
        | "th") => tag,
        "details" | "summary" => "div",
        // Labels such as a part of speech, which would run into the text.
        "span" if style("backgroundColor") || value["data"]["class"] == "tag" => "small",
        "" if value["type"] == "text" => return simplify(&value["text"], out),
        "" if value["type"] == "image" => return simplify(&value["description"], out),
        _ => return simplify(&value["content"], out),
    };
    let mut content = Vec::new();
    simplify(&value["content"], &mut content);
    // An empty cell keeps the rest of its row in place.
    if !content.is_empty() || matches!(tag, "td" | "th") {
        out.push(json!({ "tag": tag, "content": content }));
    }
}

fn definitions(glossary: &Value) -> Vec<Value> {
    let mut found = Vec::new();
    let mut redirects = Vec::new();
    for item in glossary.as_array().into_iter().flatten() {
        // A form that only names the word it stands for.
        if let [Value::String(word), Value::Array(_)] = item.as_array().map_or(&[][..], |a| a) {
            redirects.push(json!([format!("→ {word}")]));
            continue;
        }
        let mut content = Vec::new();
        simplify(item, &mut content);
        if !content.is_empty() {
            found.push(content.into());
        }
    }
    if found.is_empty() { redirects } else { found }
}

fn term(row: &Value) -> Option<Record> {
    let row = row.as_array().filter(|row| row.len() >= 6)?;
    Some(Record::Term {
        text: row[0].as_str()?.into(),
        reading: text(&row[1]).into(),
        tags: text(&row[2]).into(),
        class: deinflect::classes(text(&row[3])),
        score: row[4].as_f64().unwrap_or(0.0),
        definitions: definitions(&row[5]),
    })
}

fn detail(row: &Value) -> Option<Record> {
    let data = &row[2];
    let reading = data["reading"].as_str().map(str::to_owned);
    match text(&row[1]) {
        "pitch" => Some(Record::Pitch {
            reading: reading?,
            falls: data["pitches"]
                .as_array()?
                .iter()
                .filter_map(|pitch| match &pitch["position"] {
                    // One letter per mora, such as LHHL.
                    Value::String(levels) => Some(levels.find("HL").map_or(0, |at| at as u32 + 1)),
                    position => position.as_u64()?.try_into().ok(),
                })
                .collect(),
        }),
        "freq" => {
            let value = data.get("frequency").unwrap_or(data);
            let shown = value.get("displayValue").or(value.get("value"));
            let text = match shown.unwrap_or(value) {
                Value::String(text) => text.clone(),
                Value::Number(number) => number.to_string(),
                _ => return None,
            };
            Some(Record::Frequency { reading, text })
        }
        _ => None,
    }
}

fn hiragana(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'ァ'..='ヶ' => char::from_u32(c as u32 - 0x60).unwrap(),
            _ => c,
        })
        .collect()
}

/// Convert `archive` into a dictionary in `dir`. One with the same title is
/// an update: it takes the place of the old one.
fn import(archive: &[u8], dir: &Path, now: u64) -> Result<(), Error> {
    // The player can leave the page and start another import meanwhile.
    static IMPORTING: Mutex<()> = Mutex::new(());
    let _one = IMPORTING.lock().unwrap_or_else(PoisonError::into_inner);
    let files =
        save_archive::list_zip(archive, 932, usize::from(u16::MAX)).map_err(|_| "format")?;
    let index = files.iter().find(|f| f.path == "index.json");
    let index = index.ok_or("format")?;
    if index.size > MAX_BANK {
        return Err("format");
    }
    let read = |file: &save_archive::ZipFile| -> Result<Value, Error> {
        let bytes = file
            .read(archive, MAX_BANK as usize)
            .map_err(|_| "format")?;
        // Some tools begin the file with a byte order mark.
        let json = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        serde_json::from_slice(json).map_err(|_| "format")
    };
    let index = read(index)?;
    let title = text(&index["title"]).trim();
    if title.is_empty() {
        return Err("format");
    }
    let format = index.get("format").or(index.get("version"));
    if format.and_then(Value::as_u64) != Some(3) {
        return Err("version");
    }
    let banks: Vec<_> = files
        .iter()
        .filter(|f| f.path.starts_with("term_") && f.path.ends_with(".json"))
        .collect();
    let total = banks.iter().try_fold(0u64, |sum, f| {
        (f.size <= MAX_BANK).then(|| sum.saturating_add(f.size))
    });
    if total.is_none_or(|total| total > MAX_TOTAL) {
        return Err("size");
    }

    fs::create_dir_all(dir).map_err(|_| "storage")?;
    let digest = Sha256::digest(title.as_bytes());
    let id: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let path = dir.join(format!("{id}.{EXTENSION}"));
    let added = Dictionary::open(&path).map_or(now, |old| old.footer.added);
    // The next import overwrites one that was cut short.
    let draft = dir.join("import.tmp");
    let write = || -> Result<(), Error> {
        let mut writer = Writer::new(File::create(&draft).map_err(|_| "storage")?);
        let (mut terms, mut details) = (0, 0);
        for bank in banks {
            let meta = bank.path.starts_with("term_meta_bank_");
            if !meta && !bank.path.starts_with("term_bank_") {
                continue;
            }
            for row in read(bank)?.as_array().ok_or("format")? {
                let record = if meta { detail(row) } else { term(row) };
                // An entry of a kind this version doesn't know.
                let Some(record) = record else { continue };
                let (keys, kind) = match &record {
                    Record::Term { text, reading, .. } => ([text.as_str(), reading], TERM),
                    _ => ([text(&row[0]), ""], DETAIL),
                };
                writer.add(&record, &keys, kind).map_err(|_| "storage")?;
                if meta { details += 1 } else { terms += 1 }
            }
        }
        if terms + details == 0 {
            return Err("empty");
        }
        let footer = Footer {
            title: title.into(),
            revision: text(&index["revision"]).into(),
            attribution: text(&index["attribution"]).trim().into(),
            added,
            terms,
            details,
            blocks: Vec::new(),
            pages: Vec::new(),
            end: 0,
        };
        writer.finish(footer).map_err(|_| "storage")?;
        fs::rename(&draft, &path).map_err(|_| "storage")
    };
    let result = write();
    if result.is_err() {
        let _ = fs::remove_file(&draft);
    }
    result
}

/// The dictionaries in `dir`, in the order they were first imported.
fn open_all(dir: &Path) -> io::Result<Vec<Dictionary>> {
    let entries = match fs::read_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut found = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != EXTENSION) {
            continue;
        }
        match Dictionary::open(&path) {
            Ok(dictionary) => found.push(dictionary),
            Err(error) => log::warn!("dictionary {}: {error}", path.display()),
        }
    }
    found.sort_by(|a, b| (a.footer.added, &a.id).cmp(&(b.footer.added, &b.id)));
    Ok(found)
}

#[derive(PartialEq, Serialize)]
struct Definition {
    dictionary: String,
    tags: String,
    content: Vec<Value>,
}

#[derive(Serialize)]
struct Frequency {
    dictionary: String,
    text: String,
}

#[derive(Serialize)]
struct Word {
    text: String,
    reading: String,
    /// Other spellings the dictionaries define in the same way.
    spellings: Vec<String>,
    /// UTF-16 units of the text it covers, line breaks included.
    length: usize,
    pitches: Vec<u32>,
    frequencies: Vec<Frequency>,
    definitions: Vec<Definition>,
}

#[derive(Default, Serialize)]
pub(crate) struct Lookup {
    words: Vec<Word>,
}

/// The words `text` can begin with, longest first.
fn lookup(dictionaries: &[Dictionary], text: &str) -> io::Result<Lookup> {
    // A wrapped line can break inside a word.
    let mut chars = Vec::new();
    let mut length = 0;
    for c in text.chars() {
        length += c.len_utf16();
        if matches!(c, '\n' | '\r') {
            continue;
        }
        if !(c.is_alphanumeric() || c == '・') || chars.len() == LONGEST {
            break;
        }
        chars.push((c, length));
    }
    let mut result = Lookup::default();
    let mut blocks: Vec<HashMap<u32, Vec<u8>>> =
        dictionaries.iter().map(|_| HashMap::new()).collect();
    let mut seen = HashSet::new();
    for count in (1..=chars.len()).rev() {
        let surface: String = chars[..count].iter().map(|(c, _)| c).collect();
        let mut forms = deinflect::candidates(&surface);
        let plain = hiragana(&surface);
        if plain != surface {
            forms.extend(deinflect::candidates(&plain));
        }
        let mut hits = Vec::new();
        for form in &forms {
            for (at, dictionary) in dictionaries.iter().enumerate() {
                for place in dictionary.find(&form.text, TERM)? {
                    if seen.contains(&(at, place)) {
                        continue;
                    }
                    let record = dictionary.record(place, &mut blocks[at])?;
                    let Record::Term {
                        text, class, score, ..
                    } = &record
                    else {
                        return Err(corrupt());
                    };
                    if form.class != 0 && form.class & class == 0 {
                        continue;
                    }
                    seen.insert((at, place));
                    let order = (form.distance, *text != form.text, at, -score);
                    hits.push((order, record));
                }
            }
        }
        hits.sort_by(|(a, _), (b, _)| {
            (a.0, a.1, a.2)
                .cmp(&(b.0, b.1, b.2))
                .then(a.3.total_cmp(&b.3))
        });
        let mut words: Vec<Word> = Vec::new();
        let mut known = HashMap::new();
        for ((_, _, at, _), record) in hits {
            let Record::Term {
                text,
                reading,
                tags,
                definitions,
                ..
            } = record
            else {
                continue;
            };
            let word = *known
                .entry((text.clone(), reading.clone()))
                .or_insert_with(|| {
                    words.push(Word {
                        text,
                        reading,
                        spellings: Vec::new(),
                        length: chars[count - 1].1,
                        pitches: Vec::new(),
                        frequencies: Vec::new(),
                        definitions: Vec::new(),
                    });
                    words.len() - 1
                });
            words[word].definitions.push(Definition {
                dictionary: dictionaries[at].footer.title.clone(),
                tags,
                content: definitions,
            });
        }
        let first = result.words.len();
        for word in words {
            let full = result.words.len() == WORDS;
            let same = result.words[first..]
                .iter_mut()
                .find(|w| w.reading == word.reading && w.definitions == word.definitions);
            match same {
                Some(same) => same.spellings.push(word.text),
                None if full => {}
                None => result.words.push(word),
            }
        }
        if result.words.len() == WORDS {
            break;
        }
    }
    for word in &mut result.words {
        let own = hiragana(if word.reading.is_empty() {
            &word.text
        } else {
            &word.reading
        });
        for (at, dictionary) in dictionaries.iter().enumerate() {
            for place in dictionary.find(&word.text, DETAIL)? {
                match dictionary.record(place, &mut blocks[at])? {
                    Record::Pitch { reading, falls } if hiragana(&reading) == own => {
                        for fall in falls {
                            if !word.pitches.contains(&fall) {
                                word.pitches.push(fall);
                            }
                        }
                    }
                    Record::Frequency { reading, text }
                        if reading.as_ref().is_none_or(|r| hiragana(r) == own) =>
                    {
                        word.frequencies.push(Frequency {
                            dictionary: dictionary.footer.title.clone(),
                            text,
                        });
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(result)
}

pub(crate) struct Dictionaries {
    dir: PathBuf,
    // Opened by the first lookup, and again after a change.
    open: Shared,
}

type Shared = Arc<Mutex<Option<Arc<Vec<Dictionary>>>>>;

impl Dictionaries {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("dictionaries"),
            open: Arc::default(),
        }
    }
}

fn opened(dir: &Path, open: &Shared) -> io::Result<Arc<Vec<Dictionary>>> {
    let mut open = open.lock().unwrap();
    if let Some(all) = &*open {
        return Ok(all.clone());
    }
    let all = Arc::new(open_all(dir)?);
    *open = Some(all.clone());
    Ok(all)
}

#[derive(Serialize)]
pub(crate) struct Info {
    id: String,
    title: String,
    revision: String,
    attribution: String,
    terms: u64,
    details: u64,
    bytes: u64,
}

fn infos(all: &[Dictionary]) -> Vec<Info> {
    all.iter()
        .map(|dictionary| Info {
            id: dictionary.id.clone(),
            title: dictionary.footer.title.clone(),
            revision: dictionary.footer.revision.clone(),
            attribution: dictionary.footer.attribution.clone(),
            terms: dictionary.footer.terms,
            details: dictionary.footer.details,
            bytes: dictionary.bytes,
        })
        .collect()
}

#[tauri::command]
pub(crate) async fn dictionary_list(state: State<'_, Dictionaries>) -> Result<Vec<Info>, String> {
    let (dir, open) = (state.dir.clone(), state.open.clone());
    worker(move || Ok(infos(&opened(&dir, &open)?))).await
}

#[tauri::command]
pub(crate) async fn dictionary_lookup(
    state: State<'_, Dictionaries>,
    text: String,
) -> Result<Lookup, String> {
    let (dir, open) = (state.dir.clone(), state.open.clone());
    worker(move || lookup(&opened(&dir, &open)?, &text)).await
}

#[tauri::command]
pub(crate) async fn dictionary_delete(
    state: State<'_, Dictionaries>,
    id: String,
) -> Result<Vec<Info>, String> {
    let (dir, open) = (state.dir.clone(), state.open.clone());
    worker(move || {
        // Only a dictionary that is listed names a file.
        if let Some(found) = opened(&dir, &open)?.iter().find(|d| d.id == id) {
            fs::remove_file(dir.join(format!("{}.{EXTENSION}", found.id)))?;
        }
        *open.lock().unwrap() = None;
        Ok(infos(&opened(&dir, &open)?))
    })
    .await
}

fn import_file(path: &Path, dir: &Path) -> Result<(), Error> {
    let file = File::open(path).map_err(|_| "storage")?;
    let size = file.metadata().map_err(|_| "storage")?.len();
    if size > MAX_ARCHIVE {
        return Err("size");
    }
    let mut archive = Vec::with_capacity(size as usize);
    file.take(MAX_ARCHIVE)
        .read_to_end(&mut archive)
        .map_err(|_| "storage")?;
    import(&archive, dir, crate::library::now())
}

/// Ask for an archive and import it. Nothing is returned if the player picks
/// none.
#[tauri::command]
pub(crate) async fn dictionary_import(
    app: AppHandle,
    state: State<'_, Dictionaries>,
) -> Result<Option<Vec<Info>>, String> {
    let (dir, open) = (state.dir.clone(), state.open.clone());
    #[cfg(desktop)]
    let path = {
        use tauri_plugin_dialog::DialogExt;
        let picker = app.dialog().file().add_filter("Yomitan", &["zip"]);
        worker(move || {
            picker
                .blocking_pick_file()
                .map(|file| file.into_path().map_err(io::Error::other))
                .transpose()
        })
        .await?
    };
    #[cfg(mobile)]
    let inbox = {
        use tauri::Manager;
        let cache = app.path().app_cache_dir().map_err(|_| "storage")?;
        cache.join("dictionary")
    };
    #[cfg(mobile)]
    let path = {
        use tauri_plugin_storage::StorageExt;
        fs::create_dir_all(&inbox).map_err(|_| "storage")?;
        app.storage()
            .pick_file_filtered(&inbox, &["zip"], &["zip"])
            .await?
            .path
    };
    let Some(path) = path else { return Ok(None) };
    let result = worker(move || {
        let result = import_file(&path, &dir);
        #[cfg(mobile)]
        crate::settings::cleanup_rejected_pick(&inbox, &path, cfg!(target_os = "ios"));
        if let Err(error) = result {
            return Ok(Err(error));
        }
        // The player can import the archive again.
        #[cfg(target_os = "ios")]
        crate::game_storage::exclude_from_backup(&dir);
        *open.lock().unwrap() = None;
        Ok(Ok(infos(&opened(&dir, &open)?)))
    })
    .await?;
    Ok(Some(result?))
}

#[cfg(test)]
mod tests;
