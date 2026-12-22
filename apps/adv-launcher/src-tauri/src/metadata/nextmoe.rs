//! NextMoe public catalog v2. Keep release identifiers out of work links.
use super::{Character, Developer, Results, Work, client, cover, decimal, request, string, vndb};
use serde_json::Value;

const WORKS: &str = "https://api.nextmoe.dev/v2/catalog/works";

fn get(path: &str, params: &[(&str, &str)]) -> Result<Value, String> {
    let mut url = reqwest::Url::parse(&format!("{WORKS}{path}")).unwrap();
    url.query_pairs_mut()
        .extend_pairs(params)
        .append_pair("nsfw", "true");
    request(client()?.get(url), "NextMoe")
}

fn chinese(record: &Value) -> Option<&str> {
    ["zh-Hans", "zh", "zh-Hant"]
        .into_iter()
        .find_map(|lang| string(&record["localized"][lang]["value"]))
}

fn work(item: &Value) -> Option<Work> {
    let id = string(&item["id"]).filter(|id| decimal(id))?;
    let original = string(&item["display_name"])?;
    let title = chinese(item).unwrap_or(original);
    let alttitle = (original != title).then(|| original.to_owned());
    let mut aliases = Vec::new();
    for alias in item["titles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| string(&t["title"]))
        .chain(string(&item["latin"]))
    {
        if alias != original && alias != title && !aliases.iter().any(|s| s == alias) {
            aliases.push(alias.to_owned());
        }
    }
    let mut refs = item["refs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["source"] == "vndb")
        .filter_map(|r| string(&r["external_id"]).filter(|s| vndb::valid_id(s)));
    let vndb_id = refs
        .next()
        .filter(|first| refs.all(|r| r == *first))
        .map(str::to_owned);
    let description = item["intros"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| Some((string(&v["lang"])?, string(&v["value"])?)))
        .min_by_key(|(lang, _)| match *lang {
            "zh-Hans" | "zh" => 0,
            "zh-Hant" => 1,
            "ja" => 2,
            _ => 3,
        })
        .map(|(_, text)| text.to_owned());
    let developers = item["companies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["attribution_role"] == "developer")
        .filter_map(|c| string(&c["display_name"]).map(|s| Developer { name: s.into() }))
        .collect();
    let adult = item["content_limit"] == "nsfw" || item["content_rating"] == "r18";
    Some(Work {
        id: format!("nextmoe:{id}"),
        vndb_id,
        title: title.into(),
        alttitle,
        aliases,
        description,
        developers,
        released: string(&item["release_date"]).map(str::to_owned),
        image: string(&item["cover"]["url"]).and_then(|url| cover(url, adult)),
        cover: None,
    })
}

pub(super) fn lookup(query: &str, page: u32) -> Result<Results, String> {
    const INCLUDE: &str = "titles,refs,companies,intros";
    let id = query.strip_prefix("nextmoe:").unwrap_or(query);
    if decimal(id) {
        let record = get(&format!("/{id}"), &[("include", INCLUDE)])?;
        return work(&record)
            .map(Results::single)
            .ok_or_else(|| "Invalid NextMoe work".into());
    }
    if query.contains("://") || query.starts_with("nextmoe:") {
        return Err("Enter a title or NextMoe ID".into());
    }
    let data = get(
        "",
        &[
            ("q", query),
            ("page", &page.to_string()),
            ("limit", "10"),
            ("include", INCLUDE),
        ],
    )?;
    let items = data["items"].as_array().ok_or("Invalid NextMoe result")?;
    let more = data["total"]
        .as_u64()
        .is_some_and(|n| n > u64::from(page) * 10);
    Ok(Results {
        results: items.iter().filter_map(work).collect(),
        more,
    })
}

pub(super) fn characters_by_vndb(id: &str) -> Result<Vec<Character>, String> {
    let data = get("", &[("refs", &format!("vndb:{id}")), ("fields", "id")])?;
    let Some([item]) = data["items"].as_array().map(Vec::as_slice) else {
        return Ok(Vec::new());
    };
    let key = string(&item["id"])
        .filter(|s| decimal(s))
        .ok_or("Invalid NextMoe reference")?;
    characters(key)
}

pub(super) fn characters(id: &str) -> Result<Vec<Character>, String> {
    let data = get(
        &format!("/{id}"),
        &[("include", "characters"), ("fields", "id,characters")],
    )?;
    let cast = data["characters"]
        .as_array()
        .ok_or("Invalid NextMoe roster")?;
    Ok(cast
        .iter()
        .filter_map(|c| {
            Character::pair(
                string(&c["display_name"])?,
                chinese(c)?,
                c["gender"].as_str(),
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // spec: HOST-VNDB-1
    #[test]
    fn chinese_titles_preserve_the_original_and_only_unambiguous_work_refs() {
        let mut item = json!({
            "id":"42","display_name":"試験","localized":{"zh-Hans":{"value":"测试"}},
            "refs":[{"source":"vndb","external_id":"r22"},{"source":"vndb","external_id":"v17"}]
        });
        let entry = work(&item).unwrap();
        assert_eq!(entry.id, "nextmoe:42");
        assert_eq!(entry.title, "测试");
        assert_eq!(entry.alttitle.as_deref(), Some("試験"));
        assert_eq!(entry.vndb_key().as_deref(), Some("vndb:v17"));
        item["refs"][0]["external_id"] = json!("v22");
        assert_eq!(work(&item).unwrap().vndb_key(), None);
    }
}
