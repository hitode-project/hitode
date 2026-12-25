//! Bangumi subjects and character details. Only game subjects can be linked.
use super::{
    Character, Developer, Results, Work, client, cover, decimal, find, request, string, vndb,
};
use serde_json::{Value, json};

const API: &str = "https://api.bgm.tv/v0";

fn identifier(query: &str) -> Result<Option<&str>, String> {
    let link = query
        .strip_prefix("https://")
        .or_else(|| query.strip_prefix("http://"))
        .unwrap_or(query);
    for host in ["bgm.tv/subject/", "bangumi.tv/subject/", "chii.in/subject/"] {
        if let Some(path) = link.strip_prefix(host) {
            let id = path.split(['?', '#']).next().unwrap().trim_end_matches('/');
            return decimal(id)
                .then_some(Some(id))
                .ok_or_else(|| "Invalid Bangumi subject".into());
        }
    }
    let id = query.strip_prefix("bangumi:").unwrap_or(query);
    if decimal(id) {
        return Ok(Some(id));
    }
    if query.contains("://") || query.starts_with("bangumi:") {
        return Err("Enter a title, Bangumi ID or game link".into());
    }
    Ok(None)
}

// Bangumi infobox values can be plain strings or arrays of labelled values.
fn fields<'a>(record: &'a Value, key: &'a str) -> impl Iterator<Item = &'a str> {
    record["infobox"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |row| row["key"] == key)
        .flat_map(|row| {
            let value = &row["value"];
            string(value).into_iter().chain(
                value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| string(&v["v"])),
            )
        })
}

fn work(item: &Value) -> Option<Work> {
    if item["type"] != 4 {
        return None;
    }
    let id = item["id"].as_u64()?;
    let original = string(&item["name"])?;
    let title = string(&item["name_cn"]).unwrap_or(original);
    let mut refs = fields(item, "链接").filter_map(|s| vndb::identifier(s).ok().flatten());
    let vndb_id = refs.next().filter(|first| refs.all(|id| &id == first));
    Some(Work {
        id: format!("bangumi:{id}"),
        vndb_id,
        title: title.into(),
        alttitle: (title != original).then(|| original.into()),
        aliases: fields(item, "别名").map(str::to_owned).collect(),
        released: string(&item["date"]).map(str::to_owned),
        description: string(&item["summary"]).map(str::to_owned),
        developers: fields(item, "开发")
            .map(|s| Developer { name: s.into() })
            .collect(),
        image: string(&item["images"]["common"]).and_then(|url| cover(url, item["nsfw"] == true)),
        cover: None,
    })
}

pub(super) fn lookup(query: &str, page: u32) -> Result<Results, String> {
    let client = client()?;
    if let Some(id) = identifier(query)? {
        // Without a login Bangumi also hides its adult subjects this way.
        let Some(data) = find(client.get(format!("{API}/subjects/{id}")), "Bangumi")? else {
            return Ok(Results::default());
        };
        return work(&data)
            .map(Results::single)
            .ok_or_else(|| "Select a Bangumi game subject".into());
    }
    let offset = u64::from(page - 1) * 10;
    let data: Value = request(
        client
            .post(format!("{API}/search/subjects?limit=10&offset={offset}"))
            .json(&json!({"keyword":query,"filter":{"type":[4]}})),
        "Bangumi",
    )?;
    let items = data["data"].as_array().ok_or("Invalid Bangumi result")?;
    let more = data["total"].as_u64().is_some_and(|n| n > offset + 10);
    Ok(Results {
        results: items.iter().filter_map(work).collect(),
        more,
    })
}

pub(super) fn characters(id: &str) -> Result<Vec<Character>, String> {
    let client = client()?;
    let cast: Vec<Value> = request(
        client.get(format!("{API}/subjects/{id}/characters")),
        "Bangumi",
    )?;
    let mut pairs = Vec::new();
    // The roster has no localized names. Fetch details only on explicit
    // import and bound the number of individual lookups.
    for key in ["主角", "配角"]
        .into_iter()
        .flat_map(|role| cast.iter().filter(move |c| c["relation"] == role))
        .filter_map(|c| c["id"].as_u64())
        .take(16)
    {
        let detail: Value = request(client.get(format!("{API}/characters/{key}")), "Bangumi")?;
        if let Some(original) = string(&detail["name"])
            && let Some(translated) = fields(&detail, "简体中文名")
                .next()
                .or_else(|| fields(&detail, "中文名").next())
            && let Some(pair) = Character::pair(original, translated, detail["gender"].as_str())
        {
            pairs.push(pair);
        }
    }
    Ok(pairs)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-VNDB-1
    #[test]
    fn only_game_subjects_and_explicit_work_links_supply_identity() {
        assert_eq!(identifier("https://bgm.tv/subject/42").unwrap(), Some("42"));
        assert!(identifier("https://bgm.tv/character/42").is_err());
        let mut item = json!({"id":42, "type":2, "name":"試験", "name_cn":"测试"});
        assert!(work(&item).is_none());
        item["type"] = json!(4);
        assert_eq!(work(&item).unwrap().vndb_key(), None);
        item["infobox"] = json!([{"key":"链接","value":[{"v":"https://vndb.org/v17"}]}]);
        let entry = work(&item).unwrap();
        assert_eq!(entry.id, "bangumi:42");
        assert_eq!(entry.vndb_key().as_deref(), Some("vndb:v17"));
    }
}
