//! Unified catalog metadata interface across VNDB, NextMoe and Bangumi.
//!
//! A VNDB identifier is the main key of a work (`LibraryGame::vndb`), while
//! other catalogs (`LibraryGame::works`) add names, introductions, widescreen
//! banners and character rosters, and stand in for games VNDB does not list.
//! Entries are joined by the identifiers the sources publish: NextMoe names the
//! VNDB and Bangumi entries of a work, and a Bangumi entry may link to VNDB.
//! Without one, only an exact name with the same year or developer counts;
//! anything less is left to the user.
pub(crate) mod accounts;
mod medium;
pub(crate) mod vndb;

use crate::library::{Library, LibraryGame, present_game};
use accounts::Catalog;
use reqwest::{Method, Url, header::USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path, sync::Mutex};
use tauri::Manager;
#[cfg(target_os = "android")]
pub(crate) use vndb::system_certificates;
pub use vndb::{CoverQuality, Developer, Image, Novel};
pub(crate) use vndb::{Pace, client, read_json, shared_client};

/// Both services ask clients to name their developer and home page.
const CLIENT: &str = concat!(
    "hitode-project/Hitode/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/hitode-project/hitode)"
);
const PAGE: u32 = 10;
/// NextMoe resolves this many identifiers in one request.
const BATCH: usize = 100;
const MAX_INTRO: usize = 16_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Vndb,
    Bangumi,
    Nextmoe,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::Vndb => "VNDB",
            Self::Bangumi => "Bangumi",
            Self::Nextmoe => "NextMoe",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Vndb => "vndb",
            Self::Bangumi => "bangumi",
            Self::Nextmoe => "nextmoe",
        }
    }

    fn image_host(self) -> &'static str {
        match self {
            Self::Vndb => vndb::IMAGE_HOST,
            Self::Bangumi => "lain.bgm.tv",
            Self::Nextmoe => "image.kungal.iloveren.link",
        }
    }

    fn search(self, catalog: Catalog<'_>, query: &str, page: u32) -> Result<Works, String> {
        if self == Self::Vndb {
            let found = vndb::lookup(query, page, vndb::Lookup::Preview)?;
            return Ok(Works {
                results: found.results.into_iter().map(Work::from_novel).collect(),
                more: found.more,
            });
        }
        let query = query.trim();
        if query.is_empty() || query.chars().count() > 200 || page == 0 {
            return Err("Enter a name, ID or link (up to 200 characters)".into());
        }
        if let Some(reference) = reference(query, self)? {
            let work = match (self, reference) {
                (Self::Bangumi, Reference::Bangumi(id)) => bangumi::entry(catalog, &id)?,
                (Self::Nextmoe, Reference::Nextmoe(id)) => nextmoe::entry(&id)?,
                (Self::Nextmoe, Reference::Bangumi(id)) => nextmoe::find("bangumi", &id)?,
                (Self::Nextmoe, Reference::Vndb(id)) => nextmoe::find("vndb", &id)?,
                (Self::Bangumi, _) => return Err("Use a Bangumi link or a name".into()),
                (Self::Vndb, _) => unreachable!(),
            };
            return Ok(Works {
                results: work.into_iter().collect(),
                more: false,
            });
        }
        match self {
            Self::Bangumi => bangumi::search(catalog, query, page),
            Self::Nextmoe => nextmoe::search(query, page),
            Self::Vndb => unreachable!(),
        }
    }

    fn entry(self, catalog: Catalog<'_>, id: &str) -> Result<Work, String> {
        if self == Self::Vndb {
            return Err("Use vndb_apply for VNDB entries".into());
        }
        if !digits(id) {
            return Err("Select an entry".into());
        }
        match self {
            Self::Bangumi => bangumi::entry(catalog, id),
            Self::Nextmoe => nextmoe::entry(id),
            Self::Vndb => unreachable!(),
        }?
        .ok_or_else(|| format!("{} entry not found", self.name()))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Intro {
    pub lang: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub machine: bool,
}

/// A work as one source describes it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Work {
    pub source: Source,
    pub id: String,
    /// The original title.
    pub title: String,
    /// The Chinese title, when it differs.
    #[serde(default)]
    pub translated: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.
    #[serde(default)]
    pub released: Option<String>,
    #[serde(default)]
    pub developers: Vec<Developer>,
    #[serde(default)]
    pub intros: Vec<Intro>,
    #[serde(default)]
    pub image: Option<Image>,
    #[serde(default)]
    pub cover: Option<String>,
    /// Widescreen banner art from sources that supply one (such as NextMoe).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner_image: Option<Image>,
    /// Cached local filename of `banner_image` in `covers/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner: Option<String>,
    /// The entries this source names for the same work elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vndb: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bangumi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam: Option<String>,
}

impl Work {
    fn same_entry(&self, other: &Self) -> bool {
        self.source == other.source && self.id == other.id
    }

    /// Whether this source gives the other entry's identifier for its work.
    fn names(&self, other: &Self) -> bool {
        other.source == Source::Bangumi && self.bangumi.as_ref() == Some(&other.id)
    }

    /// Whether identifiers, not titles, say that both describe one work.
    pub(crate) fn joined(&self, other: &Self) -> bool {
        match (&self.vndb, &other.vndb) {
            (Some(own), Some(others)) => own == others,
            _ => self.same_entry(other) || self.names(other) || other.names(self),
        }
    }

    pub(crate) fn titles(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.title.as_str())
            .chain(self.translated.as_deref())
            .chain(self.aliases.iter().map(String::as_str))
    }

    fn from_novel(novel: Novel) -> Self {
        let title = novel
            .alttitle
            .clone()
            .unwrap_or_else(|| novel.title.clone());
        let translated = (novel.title != title).then(|| novel.title.clone());
        let intros = novel
            .description
            .into_iter()
            .map(|text| Intro {
                lang: "en".into(),
                text,
                machine: false,
            })
            .collect();
        Self {
            source: Source::Vndb,
            id: novel.id.clone(),
            title,
            translated,
            aliases: novel.aliases,
            released: novel.released,
            developers: novel.developers,
            intros,
            image: novel.image,
            cover: novel.cover,
            banner_image: None,
            banner: None,
            vndb: Some(novel.id),
            bangumi: None,
            steam: None,
        }
    }
}

/// Reads saved works and skips any this version does not understand, so a
/// source added later never makes the library unreadable.
pub(crate) fn known_works<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Work>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(list(&value)
        .filter_map(|work| Work::deserialize(work).ok())
        .filter(|work| work.source != Source::Vndb)
        .collect())
}

/// What identifies the work a game is linked to: its VNDB entry, or the entry
/// of the source it was linked to when VNDB has none.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Key(String);

impl Key {
    pub(crate) fn of(game: &LibraryGame) -> Option<Self> {
        let vndb = game.vndb.as_ref().map(|novel| novel.id.clone());
        if let Some(id) = vndb.or_else(|| named_vndb(game, &[])) {
            return Some(Self(format!("vndb:{id}")));
        }
        let work = game.works.first()?;
        Some(Self(format!("{}:{}", work.source.key(), work.id)))
    }

    #[cfg(not(windows))]
    pub(crate) fn into_string(self) -> String {
        self.0
    }
}

/// Every identifier that certainly names the linked work, VNDB first and then
/// the source most games are listed at. Save sync meets other devices by them,
/// so an entry matched by title is left out.
#[cfg(any(not(windows), test))]
pub(crate) fn work_keys(game: &LibraryGame) -> Vec<String> {
    let vndb = game.vndb.as_ref().map(|novel| novel.id.clone());
    let vndb = vndb.or_else(|| named_vndb(game, &[]));
    let sure: Vec<_> = match &game.vndb {
        Some(_) => game.works.iter().filter(|w| w.vndb == vndb).collect(),
        None => game
            .works
            .iter()
            .filter(|work| work.joined(&game.works[0]))
            .collect(),
    };
    let own = |source: Source| {
        let entries = sure.iter().filter(move |work| work.source == source);
        entries.map(|work| &work.id)
    };
    let mut keys = Vec::new();
    let mut add = |key: String| {
        if !keys.contains(&key) {
            keys.push(key);
        }
    };
    vndb.iter().for_each(|id| add(format!("vndb:{id}")));
    own(Source::Bangumi)
        .chain(sure.iter().filter_map(|work| work.bangumi.as_ref()))
        .for_each(|id| add(format!("bangumi:{id}")));
    own(Source::Nextmoe).for_each(|id| add(format!("nextmoe:{id}")));
    keys
}

/// The latest answer about an entry's source.
fn newest<'a>(work: &'a Work, found: &'a [Work]) -> &'a Work {
    let same = |other: &&Work| other.source == work.source;
    found.iter().find(same).unwrap_or(work)
}

/// The VNDB entry that the sources name for a game without one. The first
/// work is the one the user linked. Only it and the entries joined to it by
/// identifier count, never one matched by name, and they must agree.
fn named_vndb(game: &LibraryGame, found: &[Work]) -> Option<String> {
    let linked = newest(game.works.first()?, found);
    let mut named: Vec<_> = game
        .works
        .iter()
        .map(|work| newest(work, found))
        .chain(found)
        .filter(|work| work.same_entry(linked) || work.names(linked) || linked.names(work))
        .filter_map(|work| work.vndb.as_ref())
        .collect();
    named.sort();
    named.dedup();
    only(named.into_iter()).cloned()
}

#[derive(Serialize)]
pub struct Works {
    results: Vec<Work>,
    more: bool,
}

#[derive(Debug, PartialEq)]
enum Reference {
    Vndb(String),
    Bangumi(String),
    Nextmoe(String),
}

fn digits(id: &str) -> bool {
    !id.is_empty()
        && id.len() < 20
        && !id.starts_with('0')
        && id.bytes().all(|b| b.is_ascii_digit())
}

/// An entry named by a link or a VNDB identifier instead of a title.
fn reference(query: &str, source: Source) -> Result<Option<Reference>, String> {
    let link = query.contains("://");
    let input = if link {
        query.to_owned()
    } else {
        format!("https://{query}")
    };
    if let Ok(url) = Url::parse(&input)
        && matches!(url.scheme(), "https" | "http")
        && let Some(host) = url.host_str()
    {
        let host = host.strip_prefix("www.").unwrap_or(host);
        let mut path = url.path().trim_matches('/').split('/');
        let (first, second) = (path.next(), path.next());
        let id = second.filter(|id| digits(id) && path.next().is_none());
        match (host, first, id) {
            ("bgm.tv" | "bangumi.tv" | "chii.in", Some("subject"), Some(id)) => {
                return Ok(Some(Reference::Bangumi(id.into())));
            }
            ("kungal.com", Some("galgame"), Some(id)) => {
                return Ok(Some(Reference::Nextmoe(id.into())));
            }
            ("bgm.tv" | "bangumi.tv" | "chii.in" | "kungal.com", ..) => {
                return Err("This link does not name a work".into());
            }
            _ => {}
        }
    }
    if link || source == Source::Nextmoe {
        return Ok(vndb::identifier(query)?.map(Reference::Vndb));
    }
    Ok(None)
}

fn get_nextmoe(url: Url) -> Result<Option<Value>, String> {
    static NEXTMOE: Pace = Pace::new(2000);
    NEXTMOE.wait();
    let request = shared_client()?.get(url).header(USER_AGENT, CLIENT);
    read_json(request, Source::Nextmoe.name())
}

fn text(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn intro(lang: &str, value: &Value, machine: bool) -> Option<Intro> {
    Some(Intro {
        lang: lang.into(),
        text: text(value)?.chars().take(MAX_INTRO).collect(),
        machine,
    })
}

mod bangumi {
    use super::*;

    /// Without a token Bangumi hides restricted entries: they are missing from
    /// searches and unknown by identifier.
    pub(super) fn search(catalog: Catalog<'_>, query: &str, page: u32) -> Result<Works, String> {
        let offset = (page - 1) * PAGE;
        let path = format!("search/subjects?limit={PAGE}&offset={offset}");
        let request = catalog
            .bangumi(Method::POST, &path)?
            .json(&json!({"keyword": query, "filter": {"type": [4]}}));
        let found: Value = read_json(request, "Bangumi")?.unwrap_or_default();
        Ok(Works {
            results: list(&found["data"]).filter_map(work).collect(),
            more: found["total"].as_u64().unwrap_or(0) > u64::from(offset + PAGE),
        })
    }

    pub(super) fn entry(catalog: Catalog<'_>, id: &str) -> Result<Option<Work>, String> {
        let request = catalog.bangumi(Method::GET, &format!("subjects/{id}"))?;
        let found: Option<Value> = read_json(request, "Bangumi")?;
        Ok(found.as_ref().and_then(work))
    }

    pub(super) fn work(subject: &Value) -> Option<Work> {
        if subject["type"].as_u64() != Some(4) {
            return None;
        }
        let title = text(&subject["name"])?;
        let fields = |names: &[&str]| -> Vec<String> {
            list(&subject["infobox"])
                .filter(|field| {
                    field["key"]
                        .as_str()
                        .is_some_and(|key| names.contains(&key))
                })
                .flat_map(|field| match &field["value"] {
                    Value::Array(items) => {
                        items.iter().filter_map(|item| text(&item["v"])).collect()
                    }
                    value => text(value).into_iter().collect::<Vec<_>>(),
                })
                .collect()
        };
        let mut linked = list(&subject["infobox"])
            .flat_map(|field| list(&field["value"]))
            .chain(list(&subject["infobox"]).map(|field| &field["value"]))
            .filter_map(|item| item["v"].as_str().or(item.as_str()))
            .filter(|value| value.contains("vndb.org/v"))
            .filter_map(|value| vndb::identifier(value).ok().flatten())
            .collect::<Vec<_>>();
        linked.dedup();
        let images = &subject["images"];
        Some(Work {
            source: Source::Bangumi,
            id: subject["id"].as_u64()?.to_string(),
            translated: text(&subject["name_cn"]).filter(|name| *name != title),
            title,
            aliases: fields(&["别名"]),
            released: text(&subject["date"]),
            developers: fields(&["开发", "游戏开发商", "开发商"])
                .iter()
                .flat_map(|names| names.split(['、', '/', '／', ',', '，']))
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(|name| Developer { name: name.into() })
                .collect(),
            intros: subject["summary"]
                .as_str()
                .and_then(|summary| intro(language(summary), &subject["summary"], false))
                .into_iter()
                .collect(),
            image: text(&images["common"]).map(|thumbnail| Image {
                url: text(&images["large"]),
                thumbnail,
                sexual: if subject["nsfw"].as_bool() == Some(true) {
                    2.0
                } else {
                    0.0
                },
            }),
            cover: None,
            banner_image: None,
            banner: None,
            vndb: (linked.len() == 1).then(|| linked.remove(0)),
            bangumi: None,
            steam: None,
        })
    }

    pub(super) fn characters(catalog: Catalog<'_>, id: &str) -> Result<Roster, String> {
        let request = catalog.bangumi(Method::GET, &format!("subjects/{id}/characters"))?;
        let cast: Value = read_json(request, "Bangumi")?.unwrap_or_default();
        // The roster has no localized names. Fetch details only on explicit
        // import and bound the number of individual lookups.
        let ids: Vec<u64> = ["主角", "配角"]
            .into_iter()
            .flat_map(|role| list(&cast).filter(move |c| c["relation"] == role))
            .filter_map(|c| c["id"].as_u64())
            .take(16)
            .collect();
        details(&ids, |cid| {
            let request = catalog.bangumi(Method::GET, &format!("characters/{cid}"))?;
            read_json(request, "Bangumi")
        })
    }

    /// Looks characters up four at a time and keeps the names that arrive. Four
    /// failures at once mean the service refuses or is gone, so the rest wait for
    /// the next import.
    pub(super) fn details(
        ids: &[u64],
        fetch: impl Fn(u64) -> Result<Option<Value>, String> + Sync,
    ) -> Result<Roster, String> {
        let fetch = &fetch;
        let mut names = Vec::new();
        let mut answered = 0;
        let mut error = None;
        for batch in ids.chunks(4) {
            let before = answered;
            let replies: Vec<_> = std::thread::scope(|scope| {
                let jobs: Vec<_> = batch
                    .iter()
                    .map(|&id| scope.spawn(move || fetch(id)))
                    .collect();
                jobs.into_iter().map(|job| job.join().unwrap()).collect()
            });
            for reply in replies {
                match reply {
                    Ok(detail) => {
                        answered += 1;
                        names.extend(detail.as_ref().and_then(character));
                    }
                    Err(e) => error = Some(e),
                }
            }
            if answered == before {
                break;
            }
        }
        match error {
            Some(e) if answered == 0 => Err(e),
            _ => Ok(Roster {
                names,
                missed: ids.len() - answered,
            }),
        }
    }

    fn character(detail: &Value) -> Option<Character> {
        let field = |key: &str| {
            list(&detail["infobox"])
                .filter(|row| row["key"] == key)
                .flat_map(|row| {
                    let value = &row["value"];
                    text(value)
                        .into_iter()
                        .chain(list(value).filter_map(|v| text(&v["v"])))
                })
                .next()
        };
        let translated = field("简体中文名").or_else(|| field("中文名"))?;
        let original = text(&detail["name"])?;
        Character::pair(&original, &translated, detail["gender"].as_str())
    }
}

/// Bangumi does not say which language a summary is in. Japanese prose is full
/// of hiragana; Chinese prose has it only in quoted names.
fn language(summary: &str) -> &'static str {
    let count = |low, high| summary.chars().filter(|c| (low..=high).contains(c)).count();
    let (kana, han) = (count('\u{3041}', '\u{309f}'), count('\u{4e00}', '\u{9fff}'));
    if kana * 6 > kana + han {
        "ja"
    } else if han > 0 {
        "zh"
    } else {
        "en"
    }
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

mod nextmoe {
    use super::*;

    const INCLUDE: &str = "titles,refs,companies,intros,covers";

    /// NextMoe hides adult works unless asked. The launcher blurs their covers
    /// itself, and a hidden work would look like a missing one.
    fn works(parameters: &[(&str, &str)]) -> Result<Value, String> {
        let mut url = Url::parse("https://api.nextmoe.dev/v2/catalog/works").unwrap();
        url.query_pairs_mut()
            .extend_pairs(parameters)
            .extend_pairs([("include", INCLUDE), ("nsfw", "true")]);
        Ok(get_nextmoe(url)?.unwrap_or_default())
    }

    fn subresource_items(id: &str, kind: &str) -> Result<Vec<Value>, String> {
        if !digits(id) {
            return Err("Invalid NextMoe identifier".into());
        }
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..2 {
            let mut url = Url::parse(&format!(
                "https://api.nextmoe.dev/v2/catalog/works/{id}/{kind}"
            ))
            .unwrap();
            {
                let mut pairs = url.query_pairs_mut();
                pairs.append_pair("nsfw", "true");
                pairs.append_pair("limit", "100");
                if let Some(c) = cursor.as_deref() {
                    pairs.append_pair("cursor", c);
                }
            }
            let page = get_nextmoe(url)?.unwrap_or_default();
            let items: Vec<Value> = list(&page["items"]).cloned().collect();
            if items.is_empty() {
                break;
            }
            all.extend(items);
            cursor = text(&page["next_cursor"]);
            if cursor.is_none() {
                break;
            }
        }
        Ok(all)
    }

    pub(super) fn sexual_score(value: &Value, nsfw_work: bool) -> f64 {
        if let Some(score) = value.as_f64() {
            return score;
        }
        match value.as_str() {
            Some("explicit") => 2.0,
            Some("suggestive") => 1.0,
            Some("safe") => 0.0,
            _ if nsfw_work => 2.0,
            _ => 0.0,
        }
    }

    fn dims(value: &Value) -> Option<[u32; 2]> {
        let w = u32::try_from(value["width"].as_u64()?).ok()?;
        let h = u32::try_from(value["height"].as_u64()?).ok()?;
        (w > 0 && h > 0).then_some([w, h])
    }

    const MIN_AUTO_BANNER_WIDTH: u32 = 800;
    const MIN_AUTO_BANNER_HEIGHT: u32 = 450;
    const MIN_COVER_LONG: u32 = 600;
    const MIN_COVER_SHORT: u32 = 400;

    fn usable_auto_banner(banner: &Value) -> bool {
        if !matches!(banner["origin"].as_str(), Some("cover") | None) {
            return false;
        }
        match dims(banner) {
            Some([w, h]) => {
                w >= MIN_AUTO_BANNER_WIDTH
                    && h >= MIN_AUTO_BANNER_HEIGHT
                    && (w as f64) > (h as f64) * 1.2
            }
            None => true,
        }
    }

    fn hd_banner(banner: &Value) -> bool {
        usable_auto_banner(banner)
            && dims(banner)
                .is_some_and(|[w, h]| w >= 1280 && h >= 720 && (w as f64) <= (h as f64) * 2.2)
    }

    fn first_steam_ref(item: &Value) -> Option<String> {
        list(&item["refs"])
            .filter(|entry| entry["source"] == "steam")
            .filter_map(|entry| entry["external_id"].as_str())
            .find(|id| digits(id))
            .map(str::to_owned)
    }

    pub(super) fn artworks(id: &str) -> Result<Vec<ArtworkOption>, String> {
        let mut seen_urls = std::collections::HashSet::new();
        let mut seen_hashes = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut accept = |url: &str, hash: Option<&str>, thumbhash: Option<&str>| -> bool {
            if !seen_urls.insert(url.to_owned()) {
                return false;
            }
            if let Some(h) = hash.filter(|s| !s.is_empty())
                && !seen_hashes.insert(format!("h:{h}"))
            {
                return false;
            }
            if let Some(th) = thumbhash.filter(|s| !s.is_empty())
                && !seen_hashes.insert(format!("t:{th}"))
            {
                return false;
            }
            true
        };
        if let Ok(found) = works(&[("ids", id)])
            && let Some(item) =
                list(&found["items"]).find(|it| text(&it["id"]).as_deref() == Some(id))
        {
            if let Some(app_id) = first_steam_ref(item) {
                for art in steam::artworks(&app_id) {
                    if accept(&art.image.thumbnail, None, None) {
                        out.push(art);
                    }
                }
            }
            if usable_auto_banner(&item["banner"])
                && let Some(url) = text(&item["banner"]["url"])
                && accept(
                    &url,
                    text(&item["banner"]["hash"]).as_deref(),
                    text(&item["banner"]["thumbhash"]).as_deref(),
                )
            {
                let nsfw_work = item["content_limit"] == "nsfw";
                let hash = text(&item["banner"]["hash"]);
                let thumbhash = text(&item["banner"]["thumbhash"]);
                out.push(ArtworkOption {
                    id: format!("nextmoe-banner-{id}"),
                    kind: "banner".into(),
                    title: "NextMoe Banner".into(),
                    origin: text(&item["banner"]["source"]),
                    hash: hash.or_else(|| thumbhash.clone()),
                    thumbhash,
                    dims: dims(&item["banner"]),
                    image: Image {
                        url: None,
                        thumbnail: url,
                        sexual: sexual_score(&item["banner"]["sexual"], nsfw_work),
                    },
                });
            }
        }
        if let Ok(shots) = subresource_items(id, "screenshots") {
            let mut cg_items = Vec::new();
            for (index, item) in shots.iter().enumerate() {
                let size = dims(item);
                if size
                    .is_some_and(|[w, h]| w < MIN_AUTO_BANNER_WIDTH || h < MIN_AUTO_BANNER_HEIGHT)
                {
                    continue;
                }
                let Some(url) = text(&item["url"]) else {
                    continue;
                };
                let hash = text(&item["hash"]);
                let thumbhash = text(&item["thumbhash"]);
                if !accept(&url, hash.as_deref(), thumbhash.as_deref()) {
                    continue;
                }
                let item_id = hash
                    .clone()
                    .or_else(|| text(&item["identity"]))
                    .unwrap_or_else(|| format!("shot-{index}"));
                let origin = text(&item["source"]);
                cg_items.push(ArtworkOption {
                    id: item_id,
                    kind: "cg".into(),
                    title: text(&item["caption"])
                        .or_else(|| origin.clone())
                        .unwrap_or_else(|| "Screenshot".into()),
                    origin,
                    hash: hash.or_else(|| thumbhash.clone()),
                    thumbhash,
                    dims: size,
                    image: Image {
                        url: None,
                        thumbnail: url,
                        sexual: sexual_score(&item["sexual"], false),
                    },
                });
            }
            // Show safe screenshots ahead of suggestive/explicit ones.
            cg_items.sort_by(|a, b| {
                a.image
                    .sexual
                    .partial_cmp(&b.image.sexual)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            out.extend(cg_items);
        }
        if let Ok(covers) = subresource_items(id, "covers") {
            for (index, item) in covers.iter().enumerate() {
                let kind = match item["cover_kind"].as_str() {
                    Some("pkgfront") => "pkgfront",
                    Some("dig") => "dig",
                    Some("main") | None => "main",
                    // Skip box backs, spines, discs, and packaging inserts.
                    Some(_) => continue,
                };
                let size = dims(item);
                if size
                    .is_some_and(|[w, h]| w.max(h) < MIN_COVER_LONG || w.min(h) < MIN_COVER_SHORT)
                {
                    continue;
                }
                let Some(url) = text(&item["url"]) else {
                    continue;
                };
                let hash = text(&item["hash"]);
                let thumbhash = text(&item["thumbhash"]);
                if !accept(&url, hash.as_deref(), thumbhash.as_deref()) {
                    continue;
                }
                let item_id = text(&item["id"])
                    .or_else(|| hash.clone())
                    .unwrap_or_else(|| format!("cover-{index}"));
                let origin = text(&item["source"]);
                let label = origin.clone().unwrap_or_else(|| "NextMoe".into());
                out.push(ArtworkOption {
                    id: item_id,
                    kind: kind.into(),
                    title: label,
                    origin,
                    hash: hash.or_else(|| thumbhash.clone()),
                    thumbhash,
                    dims: size,
                    image: Image {
                        url: None,
                        thumbnail: url,
                        sexual: sexual_score(&item["sexual"], false),
                    },
                });
            }
        }
        Ok(out)
    }

    pub(super) fn search(query: &str, page: u32) -> Result<Works, String> {
        let (limit, number) = (PAGE.to_string(), page.to_string());
        let found = works(&[("q", query), ("limit", &limit), ("page", &number)])?;
        Ok(Works {
            results: list(&found["items"]).filter_map(work).collect(),
            more: found["total"].as_u64().unwrap_or(0) > u64::from(page * PAGE),
        })
    }

    pub(super) fn entry(id: &str) -> Result<Option<Work>, String> {
        let found = works(&[("ids", id)])?;
        Ok(list(&found["items"])
            .filter_map(work)
            .find(|work| work.id == id))
    }

    /// The one work that carries this identifier of another source.
    pub(super) fn find(kind: &str, id: &str) -> Result<Option<Work>, String> {
        let found = works(&[("refs", &format!("{kind}:{id}"))])?;
        Ok(only(list(&found["items"]).filter_map(work).filter(
            |work| {
                let named = if kind == "vndb" {
                    &work.vndb
                } else {
                    &work.bangumi
                };
                named.as_deref() == Some(id)
            },
        )))
    }

    pub(super) fn find_all(ids: &[String]) -> Result<HashMap<String, Work>, String> {
        let refs: Vec<_> = ids.iter().map(|id| format!("vndb:{id}")).collect();
        let found = works(&[("refs", &refs.join(","))])?;
        Ok(by_vndb(list(&found["items"]).filter_map(work)))
    }

    /// Two works that claim one entry say nothing certain about it.
    pub(super) fn by_vndb(works: impl Iterator<Item = Work>) -> HashMap<String, Work> {
        let mut seen: HashMap<String, Option<Work>> = HashMap::new();
        for work in works {
            if let Some(id) = work.vndb.clone() {
                seen.entry(id)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(work));
            }
        }
        seen.into_iter()
            .filter_map(|(id, work)| Some((id, work?)))
            .collect()
    }

    pub(super) fn work(item: &Value) -> Option<Work> {
        let named = |lang: &str| text(&item["localized"][lang]["value"]);
        let title = item["olang"]
            .as_str()
            .and_then(named)
            .or_else(|| text(&item["display_name"]))?;
        let refs = |kind: &str, valid: fn(&str) -> bool| {
            only(
                list(&item["refs"])
                    .filter(|entry| entry["source"] == kind)
                    .filter_map(|entry| entry["external_id"].as_str())
                    .filter(|id| valid(id))
                    .map(str::to_owned),
            )
        };
        let date = text(&item["release_date"]);
        let nsfw_work = item["content_limit"] == "nsfw";
        let image = text(&item["cover"]["url"]).map(|thumbnail| Image {
            url: None,
            thumbnail,
            sexual: sexual_score(&item["cover"]["sexual"], nsfw_work),
        });
        // NextMoe falls back `banner` to a random in-game screenshot (complete with
        // dialogue boxes and UI) when no widescreen cover exists, and some works
        // only have tiny web thumbnails that even 2x upscaling cannot salvage.
        let steam_id = first_steam_ref(item);
        let banner_image = if hd_banner(&item["banner"]) {
            text(&item["banner"]["url"]).map(|thumbnail| Image {
                url: None,
                thumbnail,
                sexual: sexual_score(&item["banner"]["sexual"], nsfw_work),
            })
        } else {
            usable_auto_banner(&item["banner"])
                .then(|| text(&item["banner"]["url"]))
                .flatten()
                .map(|thumbnail| Image {
                    url: None,
                    thumbnail,
                    sexual: sexual_score(&item["banner"]["sexual"], nsfw_work),
                })
        };
        Some(Work {
            source: Source::Nextmoe,
            id: text(&item["id"]).filter(|id| digits(id))?,
            translated: named("zh-Hans")
                .or_else(|| named("zh-Hant"))
                .filter(|name| *name != title),
            aliases: text(&item["display_name"])
                .into_iter()
                .chain(named("en"))
                .filter(|name| *name != title)
                .collect(),
            title,
            released: match item["release_date_precision"].as_str() {
                Some("year") => date.map(|date| date.chars().take(4).collect()),
                Some("month") => date.map(|date| date.chars().take(7).collect()),
                _ => date,
            },
            developers: list(&item["companies"])
                .filter(|company| company["attribution_role"] == "developer")
                .filter_map(|company| text(&company["display_name"]))
                .map(|name| Developer { name })
                .collect(),
            intros: list(&item["intros"])
                .filter_map(|entry| {
                    intro(
                        entry["lang"].as_str()?,
                        &entry["value"],
                        entry["is_machine"] == true,
                    )
                })
                .collect(),
            image,
            cover: None,
            banner_image,
            banner: None,
            vndb: refs("vndb", |id| id.strip_prefix('v').is_some_and(digits)),
            bangumi: refs("bangumi", digits),
            steam: steam_id,
        })
    }

    pub(super) fn characters_by_vndb(id: &str) -> Result<Vec<Character>, String> {
        let mut url = Url::parse("https://api.nextmoe.dev/v2/catalog/works").unwrap();
        url.query_pairs_mut().extend_pairs([
            ("refs", format!("vndb:{id}").as_str()),
            ("fields", "id"),
            ("nsfw", "true"),
        ]);
        let data = get_nextmoe(url)?.unwrap_or_default();
        let Some([item]) = data["items"].as_array().map(Vec::as_slice) else {
            return Ok(Vec::new());
        };
        let key = text(&item["id"])
            .filter(|s| digits(s))
            .ok_or("Invalid NextMoe reference")?;
        characters(&key)
    }

    pub(super) fn characters(id: &str) -> Result<Vec<Character>, String> {
        if !digits(id) {
            return Err("Invalid NextMoe identifier".into());
        }
        let mut url =
            Url::parse(&format!("https://api.nextmoe.dev/v2/catalog/works/{id}")).unwrap();
        url.query_pairs_mut().extend_pairs([
            ("include", "characters"),
            ("fields", "id,characters"),
            ("nsfw", "true"),
        ]);
        let data = get_nextmoe(url)?.unwrap_or_default();
        let cast = data["characters"]
            .as_array()
            .ok_or("Invalid NextMoe roster")?;
        Ok(cast
            .iter()
            .filter_map(|c| {
                let original = text(&c["display_name"])?;
                let translated = ["zh-Hans", "zh", "zh-Hant"]
                    .into_iter()
                    .find_map(|lang| text(&c["localized"][lang]["value"]))?;
                Character::pair(&original, &translated, c["gender"].as_str())
            })
            .collect())
    }
}

mod steam {
    use super::*;

    pub(super) const IMAGE_HOST: &str = "shared.fastly.steamstatic.com";

    pub(super) fn asset_url(app_id: &str, file: &str) -> String {
        format!("https://{IMAGE_HOST}/store_item_assets/steam/apps/{app_id}/{file}")
    }

    pub(super) fn is_steam_url(url: &str) -> bool {
        url.starts_with(&format!(
            "https://{IMAGE_HOST}/store_item_assets/steam/apps/"
        ))
    }

    fn exists(url: &str) -> bool {
        let Ok(client) = vndb::shared_client() else {
            return false;
        };
        client
            .head(url)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .is_ok_and(|res| res.status().is_success())
    }

    /// Official 16:9 (`1438×810`) textless Steam store background key art.
    pub(super) fn banner_image(app_id: &str) -> Option<Image> {
        if !digits(app_id) {
            return None;
        }
        let url = asset_url(app_id, "page_bg_raw.jpg");
        exists(&url).then_some(Image {
            url: None,
            thumbnail: url,
            sexual: 0.0,
        })
    }

    /// High-resolution official Steam CDN art options for the cover editor.
    pub(super) fn artworks(app_id: &str) -> Vec<ArtworkOption> {
        if !digits(app_id) {
            return Vec::new();
        }
        let mut out = Vec::new();
        let bg = asset_url(app_id, "page_bg_raw.jpg");
        if exists(&bg) {
            out.push(ArtworkOption {
                id: format!("steam-{app_id}-bg"),
                kind: "banner".into(),
                title: "Steam Banner".into(),
                origin: Some("steam".into()),
                hash: None,
                thumbhash: None,
                dims: Some([1438, 810]),
                image: Image {
                    url: None,
                    thumbnail: bg,
                    sexual: 0.0,
                },
            });
        }
        let hero2x = asset_url(app_id, "library_hero_2x.jpg");
        if exists(&hero2x) {
            out.push(ArtworkOption {
                id: format!("steam-{app_id}-hero2x"),
                kind: "banner".into(),
                title: "Steam Hero 4K".into(),
                origin: Some("steam".into()),
                hash: None,
                thumbhash: None,
                dims: Some([3840, 1240]),
                image: Image {
                    url: None,
                    thumbnail: hero2x,
                    sexual: 0.0,
                },
            });
        } else {
            let hero = asset_url(app_id, "library_hero.jpg");
            if exists(&hero) {
                out.push(ArtworkOption {
                    id: format!("steam-{app_id}-hero"),
                    kind: "banner".into(),
                    title: "Steam Hero".into(),
                    origin: Some("steam".into()),
                    hash: None,
                    thumbhash: None,
                    dims: Some([1920, 620]),
                    image: Image {
                        url: None,
                        thumbnail: hero,
                        sexual: 0.0,
                    },
                });
            }
        }
        let portrait = asset_url(app_id, "library_600x900_2x.jpg");
        if exists(&portrait) {
            out.push(ArtworkOption {
                id: format!("steam-{app_id}-portrait"),
                kind: "dig".into(),
                title: "Steam".into(),
                origin: Some("steam".into()),
                hash: None,
                thumbhash: None,
                dims: Some([600, 900]),
                image: Image {
                    url: None,
                    thumbnail: portrait,
                    sexual: 0.0,
                },
            });
        }
        out
    }
}

fn only<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

/// Names without case, width, spaces and punctuation.
fn plain(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap(),
            c => c,
        })
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// What is known about the linked work, to recognize it elsewhere.
struct Known {
    vndb: Option<String>,
    names: Vec<String>,
    released: Option<String>,
    developers: Vec<String>,
}

impl Known {
    fn of(game: &LibraryGame) -> Option<Self> {
        let developers = |list: &[Developer]| list.iter().map(|d| plain(&d.name)).collect();
        if let Some(novel) = &game.vndb {
            return Some(Self {
                vndb: Some(novel.id.clone()),
                names: [novel.alttitle.clone(), Some(novel.title.clone())]
                    .into_iter()
                    .flatten()
                    .collect(),
                released: novel.released.clone(),
                developers: developers(&novel.developers),
            });
        }
        let work = game.works.first()?;
        Some(Self {
            vndb: named_vndb(game, &[]),
            names: vec![work.title.clone()],
            released: work.released.clone(),
            developers: developers(&work.developers),
        })
    }

    /// The entry that is certainly this work: it links to the same VNDB entry,
    /// or it alone has the exact name with the same year or developer.
    fn recognize(&self, mut works: Vec<Work>) -> Option<Work> {
        if self.vndb.is_some()
            && let Some(index) = works.iter().position(|work| work.vndb == self.vndb)
        {
            return Some(works.swap_remove(index));
        }
        let names: Vec<_> = self
            .names
            .iter()
            .map(|name| plain(name))
            .filter(|name| !name.is_empty())
            .collect();
        let year = |date: &Option<String>| {
            date.as_deref()
                .and_then(|date| date.get(..4))
                .map(str::to_owned)
        };
        only(works.into_iter().filter(|work| {
            let other = work.vndb.is_some() && self.vndb.is_some();
            let named = names.contains(&plain(&work.title));
            let dated = year(&self.released).is_some_and(|own| year(&work.released) == Some(own));
            let made = work
                .developers
                .iter()
                .any(|developer| self.developers.contains(&plain(&developer.name)));
            !other && named && (dated || made)
        }))
    }
}

/// Asks the allowed sources about the linked work. A source that fails or does
/// not know the work leaves the others alone.
fn gather(
    catalog: Catalog<'_>,
    game: &LibraryGame,
    sources: &[Source],
) -> Result<Vec<Work>, String> {
    let known = Known::of(game).ok_or("Link a work first")?;
    let held = |source| game.works.iter().find(|work| work.source == source);
    let mut found = Vec::new();
    let mut failure = None;
    let mut keep = |result: Result<Option<Work>, String>| match result {
        Ok(work) => work,
        Err(error) => {
            failure.get_or_insert(error);
            None
        }
    };
    let mut bangumi = held(Source::Bangumi).map(|work| work.id.clone());
    if sources.contains(&Source::Nextmoe) {
        let work = keep(if let Some(work) = held(Source::Nextmoe) {
            nextmoe::entry(&work.id)
        } else if let Some(id) = &known.vndb {
            nextmoe::find("vndb", id)
        } else if let Some(id) = &bangumi {
            nextmoe::find("bangumi", id)
        } else {
            Ok(None)
        });
        if let Some(work) = work {
            bangumi = bangumi.or_else(|| work.bangumi.clone());
            found.push(work);
        }
    }
    bangumi = bangumi.or_else(|| held(Source::Nextmoe)?.bangumi.clone());
    if sources.contains(&Source::Bangumi) {
        let work = keep(if let Some(id) = &bangumi {
            bangumi::entry(catalog, id)
        } else {
            bangumi::search(catalog, &known.names[0], 1).map(|works| known.recognize(works.results))
        });
        found.extend(work);
    }
    // A source may be wrong about identifiers. An entry that belongs to another
    // VNDB work is left out unless the user linked it.
    found.retain(|work| {
        held(work.source).is_some_and(|old| old.id == work.id)
            || known.vndb.is_none()
            || work.vndb.is_none()
            || work.vndb == known.vndb
    });
    match failure {
        Some(error) if found.is_empty() => Err(error),
        _ => Ok(found),
    }
}

async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(job)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn metadata_search(
    app: tauri::AppHandle,
    source: Source,
    query: String,
    page: u32,
) -> Result<Works, String> {
    blocking(move || source.search(Catalog(Some(&app)), &query, page)).await
}

#[derive(Serialize)]
pub struct ArtworkOption {
    pub id: String,
    pub kind: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbhash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dims: Option<[u32; 2]>,
    pub image: Image,
}

#[derive(Serialize)]
pub struct ArtworkList {
    pub work_id: String,
    pub items: Vec<ArtworkOption>,
}

#[tauri::command]
pub async fn metadata_artworks(
    app: tauri::AppHandle,
    source: Source,
    work: Option<String>,
    vndb: Option<String>,
) -> Result<ArtworkList, String> {
    blocking(move || match source {
        Source::Nextmoe => {
            let resolved_id = match work.filter(|id| !id.is_empty()) {
                Some(id) => id,
                None => {
                    let Some(vn) = vndb.filter(|id| !id.is_empty()) else {
                        return Ok(ArtworkList {
                            work_id: String::new(),
                            items: Vec::new(),
                        });
                    };
                    let Some(found) = nextmoe::find("vndb", &vn)? else {
                        return Ok(ArtworkList {
                            work_id: String::new(),
                            items: Vec::new(),
                        });
                    };
                    found.id
                }
            };
            let items = nextmoe::artworks(&resolved_id)?;
            Ok(ArtworkList {
                work_id: resolved_id,
                items,
            })
        }
        Source::Bangumi => {
            let Some(id) = work.filter(|id| !id.is_empty()) else {
                return Ok(ArtworkList {
                    work_id: String::new(),
                    items: Vec::new(),
                });
            };
            let items = source
                .entry(Catalog(Some(&app)), &id)?
                .image
                .map(|image| ArtworkOption {
                    id: format!("bangumi-{id}"),
                    kind: "main".into(),
                    title: source.name().into(),
                    origin: Some("bangumi".into()),
                    hash: None,
                    thumbhash: None,
                    dims: None,
                    image,
                })
                .into_iter()
                .collect();
            Ok(ArtworkList { work_id: id, items })
        }
        Source::Vndb => Err("Use vndb_covers or vndb_screenshots for VNDB entries".into()),
    })
    .await
}

/// Keeps the picture of an entry; none when it has none or it cannot be fetched.
fn store_cover<T>(
    work: &mut Work,
    dir: &Path,
    quality: CoverQuality,
    lock: impl Fn() -> T,
) -> Option<T> {
    let host = work.source.image_host();
    let prefix = format!("{}{}", work.source.key(), work.id);
    let image = work.image.as_ref()?;
    let (guard, name) = vndb::store_cover(image, host, &prefix, dir, quality, lock).ok()?;
    work.cover = Some(name);
    Some(guard)
}

fn host_for_image(source: Source, thumbnail: &str) -> &'static str {
    if steam::is_steam_url(thumbnail) {
        steam::IMAGE_HOST
    } else {
        source.image_host()
    }
}

/// Caches a source's widescreen banner into `covers/` when present and sharp
/// enough to look good at full stage size (at least 800×450 and wider than 1.2:1).
/// Prefers Steam's official 16:9 `page_bg_raw.jpg` when NextMoe lacks a high-res
/// 16:9 cover banner.
fn store_banner(work: &mut Work, dir: &Path, quality: CoverQuality) {
    let prefix = format!("{}{}b", work.source.key(), work.id);
    // Try Steam's official 1438×810 textless 16:9 key art when the work has no
    // NextMoe cover banner (e.g. screenshot-only or low-res fallback).
    if work.banner_image.is_none()
        && let Some(app_id) = work.steam.as_deref()
        && let Some(steam_img) = steam::banner_image(app_id)
    {
        work.banner_image = Some(steam_img);
    }
    let Some(image) = work.banner_image.as_ref() else {
        return;
    };
    let host = host_for_image(work.source, &image.thumbnail);
    if let Ok(((), name)) = vndb::store_cover(image, host, &prefix, dir, quality, || ()) {
        let dims = crate::covers::dimensions(dir, &name);
        let ok = dims.is_some_and(|[w, h]| w >= 800 && h >= 450 && (w as f64) > (h as f64) * 1.2);
        let needs_steam_upgrade = !steam::is_steam_url(&image.thumbnail)
            && dims.is_some_and(|[w, h]| w < 1280 || h < 720 || (w as f64) > (h as f64) * 2.2);
        if needs_steam_upgrade
            && let Some(app_id) = work.steam.as_deref()
            && let Some(steam_img) = steam::banner_image(app_id)
            && let Ok(((), steam_name)) =
                vndb::store_cover(&steam_img, steam::IMAGE_HOST, &prefix, dir, quality, || ())
        {
            crate::covers::remove_if_unused(dir, &name, &std::collections::HashSet::new());
            work.banner_image = Some(steam_img);
            work.banner = Some(steam_name);
            return;
        }
        if ok {
            work.banner = Some(name);
        } else {
            crate::covers::remove_if_unused(dir, &name, &std::collections::HashSet::new());
        }
    }
}

/// The picture of an entry for the cover editor. The entry is read again: the
/// webview never names a download, and saved entries keep only the thumbnail.
#[tauri::command]
pub async fn metadata_cover_source(
    app: tauri::AppHandle,
    source: Source,
    work: String,
    thumbnail: String,
    kind: Option<String>,
    quality: Option<CoverQuality>,
) -> Result<String, String> {
    vndb::cover_job(quality, move |quality| {
        let image = match (source, kind.as_deref()) {
            (Source::Nextmoe, Some("banner")) => source
                .entry(Catalog(Some(&app)), &work)?
                .banner_image
                .filter(|image| image.thumbnail == thumbnail)
                .or_else(|| {
                    nextmoe::artworks(&work)
                        .ok()?
                        .into_iter()
                        .find(|item| item.image.thumbnail == thumbnail)
                        .map(|item| item.image)
                }),
            (Source::Nextmoe, Some("cg" | "pkgfront" | "dig")) => nextmoe::artworks(&work)?
                .into_iter()
                .find(|item| item.image.thumbnail == thumbnail)
                .map(|item| item.image),
            _ => source
                .entry(Catalog(Some(&app)), &work)?
                .image
                .filter(|image| image.thumbnail == thumbnail)
                .or_else(|| {
                    if source == Source::Nextmoe {
                        nextmoe::artworks(&work)
                            .ok()?
                            .into_iter()
                            .find(|item| item.image.thumbnail == thumbnail)
                            .map(|item| item.image)
                    } else {
                        None
                    }
                }),
        }
        .ok_or("Cover changed. Reload the selection.")?;
        let host = host_for_image(source, &image.thumbnail);
        vndb::cover_data(&image, host, quality)
    })
    .await
}

/// Links the entry the user picked. Its VNDB entry becomes the main link when
/// the source names one; otherwise the entry itself identifies the work.
#[tauri::command]
pub async fn metadata_apply(
    app: tauri::AppHandle,
    id: String,
    source: Source,
    work: String,
    title: String,
    quality: Option<CoverQuality>,
) -> Result<LibraryGame, String> {
    let title = title.trim().to_owned();
    if title.is_empty() {
        return Err("Display name cannot be empty".into());
    }
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    vndb::cover_job(quality, move |quality| {
        let mut work = source.entry(Catalog(Some(&app)), &work)?;
        let mut novel: Option<Novel> = match &work.vndb {
            Some(vn) => vndb::lookup(vn, 1, quality.lookup())?
                .results
                .into_iter()
                .next(),
            None => None,
        };
        let state = app.state::<Mutex<Library>>();
        let _artwork = crate::covers::PENDING_ARTWORK.read().unwrap();
        // The link is worth keeping when only its picture cannot be fetched.
        let guard = if let Some(novel) = &mut novel {
            vndb::cache_cover(novel, &dir, quality, || state.lock().unwrap()).ok()
        } else {
            store_cover(&mut work, &dir, quality, || state.lock().unwrap())
        };
        let wide_cover = novel
            .as_ref()
            .and_then(|n| n.cover.as_deref())
            .or(work.cover.as_deref())
            .is_some_and(|name| crate::covers::is_wide_file(&dir, name));
        if !wide_cover {
            drop(guard);
            store_banner(&mut work, &dir, quality);
            let mut library = state.lock().unwrap();
            return library
                .link_work(&id, novel, work, title)
                .map(present_game)
                .map_err(|e| e.to_string());
        }
        let mut library = guard.unwrap_or_else(|| state.lock().unwrap());
        library
            .link_work(&id, novel, work, title)
            .map(present_game)
            .map_err(|e| e.to_string())
    })
    .await
}

/// Adds what the given sources know about the linked work: a cover when the
/// game has none, any widescreen banner when its default cover is not already
/// horizontal, and the VNDB entry when they name one it lacks.
#[tauri::command]
pub async fn metadata_enrich(
    app: tauri::AppHandle,
    id: String,
    sources: Vec<Source>,
    quality: Option<CoverQuality>,
) -> Result<LibraryGame, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    vndb::cover_job(quality, move |quality| {
        let state = app.state::<Mutex<Library>>();
        let game = {
            let library = state.lock().unwrap();
            library.games[library.game(&id).map_err(|e| e.to_string())?].clone()
        };
        let key = Key::of(&game).ok_or("Link a work first")?;
        let mut found = gather(Catalog(Some(&app)), &game, &sources)?;
        // VNDB may list the work by now. Without an answer the next refresh asks again.
        let mut novel = if game.vndb.is_none() {
            named_vndb(&game, &found).and_then(|vn| {
                let found = vndb::lookup(&vn, 1, quality.lookup()).ok()?;
                found.results.into_iter().find(|novel| novel.id == vn)
            })
        } else {
            None
        };
        let _artwork = crate::covers::PENDING_ARTWORK.read().unwrap();
        // A cover the game already shows stays.
        let guard = if game.has_cover() {
            None
        } else {
            let lock = || state.lock().unwrap();
            let main = novel.as_mut().filter(|novel| novel.image.is_some());
            main.and_then(|novel| vndb::cache_cover(novel, &dir, quality, lock).ok())
                .or_else(|| {
                    found
                        .iter_mut()
                        .find_map(|work| store_cover(work, &dir, quality, lock))
                })
        };
        let wide_cover = game.has_wide_cover(&dir)
            || novel
                .as_ref()
                .and_then(|n| n.cover.as_deref())
                .or_else(|| found.iter().find_map(|w| w.cover.as_deref()))
                .is_some_and(|name| crate::covers::is_wide_file(&dir, name));
        if !wide_cover {
            drop(guard);
            for work in &mut found {
                store_banner(work, &dir, quality);
            }
            let mut library = state.lock().unwrap();
            return library
                .add_works(&id, &key, novel, found)
                .map(present_game)
                .map_err(|e| e.to_string());
        }
        let mut library = guard.unwrap_or_else(|| state.lock().unwrap());
        library
            .add_works(&id, &key, novel, found)
            .map(present_game)
            .map_err(|e| e.to_string())
    })
    .await
}

/// Fetches NextMoe's entries (including introductions, and widescreen banners
/// for games without a horizontal default cover) for all games linked to VNDB
/// that lack one, and returns the games that changed. Only VNDB identifiers are
/// sent.
#[tauri::command]
pub async fn metadata_fill(
    app: tauri::AppHandle,
    quality: Option<CoverQuality>,
    operation: Option<String>,
) -> Result<Vec<LibraryGame>, String> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use tauri::Listener;

    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let quality = quality.unwrap_or_default();
    // A settings run can overlap a background fill started by the first-run guide.
    let cancelled = Arc::new(AtomicBool::new(false));
    let listener = operation.map(|id| {
        let flag = cancelled.clone();
        app.listen("metadata_fill_cancel", move |event| {
            if serde_json::from_str::<String>(event.payload()).is_ok_and(|value| value == id) {
                flag.store(true, Ordering::Relaxed);
            }
        })
    });
    let host = app.clone();
    let result = blocking(move || {
        let state = host.state::<Mutex<Library>>();
        let wanted: Vec<(String, String, bool)> = state
            .lock()
            .unwrap()
            .games
            .iter()
            .filter_map(|game| {
                let vn = game.vndb.as_ref()?.id.clone();
                let needs_banner = !game.has_wide_cover(&dir);
                let satisfied = game.works.iter().any(|w| {
                    w.source == Source::Nextmoe
                        && if needs_banner {
                            w.banner.is_some()
                        } else {
                            w.banner_image.is_some()
                        }
                });
                (!satisfied).then_some((game.id.clone(), vn, needs_banner))
            })
            .collect();
        let mut changed = Vec::new();
        for batch in wanted.chunks(BATCH) {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            let ids: Vec<_> = batch.iter().map(|(_, vn, _)| vn.clone()).collect();
            let mut found = nextmoe::find_all(&ids)?;
            for (id, vn, needs_banner) in batch {
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let Some(work) = found.get_mut(vn) else {
                    continue;
                };
                let _artwork = crate::covers::PENDING_ARTWORK.read().unwrap();
                if *needs_banner {
                    store_banner(work, &dir, quality);
                }
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let mut library = state.lock().unwrap();
                let key = Key(format!("vndb:{vn}"));
                // The game may be gone or linked elsewhere by now.
                if let Ok(game) = library.add_works(id, &key, None, vec![work.clone()]) {
                    changed.push(present_game(game));
                }
            }
        }
        Ok(changed)
    })
    .await;
    if let Some(listener) = listener {
        app.unlisten(listener);
    }
    result
}

#[derive(Serialize)]
pub struct Character {
    pub(crate) original: String,
    pub(crate) translated: String,
    pub(crate) gender: Option<&'static str>,
}

/// The names a catalog supplied, and how many characters it failed to return.
#[derive(Serialize)]
pub struct Roster {
    pub(crate) names: Vec<Character>,
    pub(crate) missed: usize,
}

impl Character {
    pub(crate) fn pair(original: &str, translated: &str, gender: Option<&str>) -> Option<Self> {
        // A catalog value can only contribute a single editable name pair.
        let name = |s: &str| {
            s.chars().count() <= 100 && !s.contains(['=', '＝']) && !s.chars().any(char::is_control)
        };
        (name(original) && name(translated)).then(|| Self {
            original: original.to_owned(),
            translated: translated.to_owned(),
            gender: match gender {
                Some("male" | "m" | "男") => Some("m"),
                Some("female" | "f" | "女") => Some("f"),
                _ => None,
            },
        })
    }
}

fn work_ref(source: Source, work: &str) -> Result<(Source, &str), String> {
    match work.split_once(':') {
        Some(("nextmoe", n)) if digits(n) => Ok((Source::Nextmoe, n)),
        Some(("bangumi", n)) if digits(n) => Ok((Source::Bangumi, n)),
        Some(("vndb", v)) if v.strip_prefix('v').is_some_and(digits) => Ok((Source::Vndb, v)),
        None if work.strip_prefix('v').is_some_and(digits) => Ok((Source::Vndb, work)),
        None if digits(work) && source != Source::Vndb => Ok((source, work)),
        _ => Err("Invalid work identifier".into()),
    }
}

impl Source {
    fn characters(self, catalog: Catalog<'_>, work: &str) -> Result<Roster, String> {
        let (linked, key) = work_ref(self, work)?;
        let names = match (self, linked) {
            (Self::Bangumi, Self::Bangumi) => return bangumi::characters(catalog, key),
            (Self::Vndb, Self::Vndb) => vndb::characters(key),
            (Self::Nextmoe, Self::Nextmoe) => nextmoe::characters(key),
            (Self::Nextmoe, Self::Vndb) => nextmoe::characters_by_vndb(key),
            _ => Err("Incompatible catalog identifier".into()),
        }?;
        Ok(Roster { names, missed: 0 })
    }
}

#[tauri::command]
pub async fn metadata_characters(
    app: tauri::AppHandle,
    source: Source,
    work: String,
) -> Result<Roster, String> {
    blocking(move || source.characters(Catalog(Some(&app)), &work)).await
}

#[tauri::command]
pub fn metadata_unlink(
    state: tauri::State<'_, Mutex<Library>>,
    id: String,
    source: Option<Source>,
) -> Result<LibraryGame, String> {
    state
        .lock()
        .unwrap()
        .unlink(&id, source)
        .map(present_game)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
