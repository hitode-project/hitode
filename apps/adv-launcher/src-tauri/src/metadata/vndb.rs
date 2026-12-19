//! VNDB Kana title search, visual novel identifiers and character names.
use super::{Character, Results, string};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

const FIELDS: &str =
    "title,alttitle,aliases,released,description,developers.name,image.thumbnail,image.sexual";
static NEXT_REQUEST: Mutex<Option<Instant>> = Mutex::new(None);
pub(super) fn valid_id(id: &str) -> bool {
    id.strip_prefix('v').is_some_and(super::decimal)
}

pub(super) fn identifier(value: &str) -> Result<Option<String>, String> {
    let value = value.trim();
    if valid_id(value) {
        return Ok(Some(value.into()));
    }
    if value.contains("://") || value.starts_with("vndb.org/") || value.starts_with("www.vndb.org/")
    {
        let input = if value.contains("://") {
            value.to_owned()
        } else {
            format!("https://{value}")
        };
        let url = reqwest::Url::parse(&input).map_err(|_| "Invalid VNDB link")?;
        let id = url.path().trim_matches('/');
        if matches!(url.scheme(), "https" | "http")
            && matches!(url.host_str(), Some("vndb.org" | "www.vndb.org"))
            && valid_id(id)
        {
            return Ok(Some(id.into()));
        }
        return Err("Use a VNDB visual novel link such as https://vndb.org/v17".into());
    }
    Ok(None)
}
pub(super) fn lookup(query: &str, page: u32) -> Result<Results, String> {
    let id = identifier(query)?;
    let body = json!({"filters": if let Some(id) = &id { json!(["id", "=", id]) } else { json!(["search", "=", query]) },
        "fields": FIELDS, "sort": if id.is_some() { "id" } else { "searchrank" }, "results": 10, "page": page });
    post("vn", body)
}

pub(super) fn characters(id: &str) -> Result<Vec<Character>, String> {
    let data: Value = post(
        "character",
        json!({
            "filters": ["vn", "=", ["id", "=", id]],
            "fields": "original,name",
            "results": 100
        }),
    )?;
    let cast = data["results"].as_array().ok_or("Invalid VNDB roster")?;
    Ok(cast
        .iter()
        .filter_map(|entry| {
            let original = string(&entry["original"])?;
            let name = string(&entry["name"])?;
            if original == name {
                return None;
            }
            Character::pair(original, name)
        })
        .collect())
}

fn post<T: DeserializeOwned>(resource: &str, body: Value) -> Result<T, String> {
    {
        let mut next = NEXT_REQUEST.lock().unwrap();
        if let Some(delay) = next.and_then(|at| at.checked_duration_since(Instant::now())) {
            std::thread::sleep(delay);
        }
        *next = Some(Instant::now() + Duration::from_millis(1600));
    }
    super::request(
        super::client()?
            .post(format!("https://api.vndb.org/kana/{resource}"))
            .json(&body),
        "VNDB",
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    // spec: HOST-VNDB-1
    #[test]
    fn links_only_select_visual_novels_on_vndb() {
        for q in [
            "v17",
            "https://vndb.org/v17#main",
            "vndb.org/v17",
            "https://www.vndb.org/v17/",
        ] {
            assert_eq!(identifier(q).unwrap(), Some("v17".into()));
        }
        for q in [
            "https://example.org/v17",
            "https://vndb.org/r17",
            "https://vndb.org.evil/v17",
        ] {
            assert!(identifier(q).is_err());
        }
        assert_eq!(identifier("a title").unwrap(), None);
    }
}
