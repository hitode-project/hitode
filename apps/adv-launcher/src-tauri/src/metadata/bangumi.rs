//! Bangumi subjects and character details. Only game subjects can be linked.
use super::{
    Character, Developer, Results, Roster, Work, client, cover, decimal, find, request, string,
    vndb,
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

pub(super) fn characters(id: &str) -> Result<Roster, String> {
    let client = client()?;
    let cast: Vec<Value> = request(
        client.get(format!("{API}/subjects/{id}/characters")),
        "Bangumi",
    )?;
    // The roster has no localized names. Fetch details only on explicit
    // import and bound the number of individual lookups.
    let ids: Vec<u64> = ["主角", "配角"]
        .into_iter()
        .flat_map(|role| cast.iter().filter(move |c| c["relation"] == role))
        .filter_map(|c| c["id"].as_u64())
        .take(16)
        .collect();
    details(&ids, |id| {
        find(client.get(format!("{API}/characters/{id}")), "Bangumi")
    })
}

/// Looks characters up four at a time and keeps the names that arrive. Four
/// failures at once mean the service refuses or is gone, so the rest wait for
/// the next import.
fn details(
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
    let translated = fields(detail, "简体中文名")
        .next()
        .or_else(|| fields(detail, "中文名").next())?;
    Character::pair(
        string(&detail["name"])?,
        translated,
        detail["gender"].as_str(),
    )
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

    #[test]
    fn a_failed_character_lookup_keeps_the_names_that_arrived() {
        let detail = |id: u64| json!({"name": format!("原{id}"), "infobox": [{"key": "简体中文名", "value": format!("译{id}")}]});
        let ids: Vec<u64> = (1..=10).collect();
        let roster = details(&ids, |id| match id {
            2 => Err("Bangumi unavailable: 500".into()),
            3 => Ok(None),
            _ => Ok(Some(detail(id))),
        })
        .unwrap();
        let names: Vec<_> = roster.names.iter().map(|c| c.original.as_str()).collect();
        assert_eq!(
            names,
            ["原1", "原4", "原5", "原6", "原7", "原8", "原9", "原10"]
        );
        assert_eq!(roster.missed, 1);

        // A batch with no answer ends the import and leaves the rest missed.
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let roster = details(&ids, |id| {
            asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if id > 4 {
                Err("Bangumi rate limit reached".into())
            } else {
                Ok(Some(detail(id)))
            }
        })
        .unwrap();
        assert_eq!(
            (roster.names.len(), roster.missed, asked.into_inner()),
            (4, 6, 8)
        );
        assert!(details(&ids, |_| Err("offline".into())).is_err());
        assert_eq!(details(&[], |_| unreachable!()).unwrap().missed, 0);
    }
}
