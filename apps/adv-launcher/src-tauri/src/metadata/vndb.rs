//! VNDB identifiers and character names.
use super::{Character, string};
use serde_json::{Value, json};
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
pub(super) fn characters(id: &str) -> Result<Vec<Character>, String> {
    let data: Value = super::kana(
        "character",
        &json!({
            "filters": ["vn", "=", ["id", "=", id]],
            "fields": "original,name,gender",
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
            Character::pair(original, name, entry["gender"][0].as_str())
        })
        .collect())
}
