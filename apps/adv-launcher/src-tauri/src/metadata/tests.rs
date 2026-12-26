use super::*;

fn subject() -> Value {
    json!({
        "id": 41, "type": 4, "name": "星の港", "name_cn": "星之港", "nsfw": false,
        "date": "2011-03-25", "summary": "在一座没有船的港口，\r\n少年遇见了「ほし」。",
        "images": {"common": "https://lain.bgm.tv/r/400/a.jpg", "large": "https://lain.bgm.tv/a.jpg"},
        "infobox": [
            {"key": "别名", "value": [{"v": "Hoshi no Minato"}]},
            {"key": "开发", "value": "Example Soft / 例の会社"},
            {"key": "链接", "value": [
                {"k": "Getchu", "v": "https://example.org/1"},
                {"k": "VNDB", "v": "https://vndb.org/v900001"}]}
        ]
    })
}

fn item() -> Value {
    json!({
        "object": "work", "id": "77", "display_name": "ホシノミナト", "olang": "ja",
        "localized": {"ja": {"value": "星の港"}, "zh-Hans": {"value": "星之港"}},
        "release_date": "2011-03-00", "release_date_precision": "month",
        "content_limit": "nsfw",
        "cover": {"url": "https://image.kungal.iloveren.link/a.webp", "sexual": null},
        "banner": {"url": "https://image.kungal.iloveren.link/b.webp", "width": 1920, "height": 1080, "sexual": "safe"},
        "refs": [
            {"source": "vndb", "external_id": "r5"},
            {"source": "vndb", "external_id": "v900001"},
            {"source": "bangumi", "external_id": "41"},
            {"source": "steam", "external_id": "2052410"}],
        "companies": [
            {"display_name": "A Publisher", "attribution_role": "publisher"},
            {"display_name": "Example Soft", "attribution_role": "developer"}],
        "intros": [
            {"lang": "ja", "value": "船のない港。", "is_machine": false},
            {"lang": "zh-Hans", "value": "没有船的港口。", "is_machine": true},
            {"lang": "en", "value": "  ", "is_machine": false}]
    })
}

fn novel(id: &str) -> Novel {
    Novel {
        id: id.into(),
        title: "Hoshi no Minato".into(),
        alttitle: Some("星の港".into()),
        released: Some("2011-03-25".into()),
        developers: vec![Developer {
            name: "Example Soft".into(),
        }],
        ..Default::default()
    }
}

fn game(vndb: Option<Novel>, works: Vec<Work>) -> LibraryGame {
    LibraryGame {
        id: "g".into(),
        vndb,
        works,
        ..Default::default()
    }
}

// spec: HOST-VNDB-1
#[test]
fn a_bangumi_entry_names_its_language_developers_and_vndb_entry() {
    let work = bangumi::work(&subject()).unwrap();
    assert_eq!((work.id.as_str(), work.title.as_str()), ("41", "星の港"));
    assert_eq!(work.translated.as_deref(), Some("星之港"));
    assert_eq!(work.vndb.as_deref(), Some("v900001"));
    assert_eq!(work.developers[1].name, "例の会社");
    assert_eq!(work.intros[0].lang, "zh");
    assert_eq!(language("船のない港で、少年は星を見つけた。"), "ja");
    assert_eq!(language("A harbor without ships."), "en");
    let mut anime = subject();
    anime["type"] = json!(2);
    assert!(bangumi::work(&anime).is_none());
}

// spec: HOST-VNDB-1
#[test]
fn a_nextmoe_work_keeps_every_language_and_only_certain_identifiers() {
    let work = nextmoe::work(&item()).unwrap();
    assert_eq!(work.title, "星の港");
    assert_eq!(work.released.as_deref(), Some("2011-03"));
    assert_eq!(work.vndb.as_deref(), Some("v900001"));
    assert_eq!(work.bangumi.as_deref(), Some("41"));
    assert_eq!(work.steam.as_deref(), Some("2052410"));
    assert_eq!(work.developers.len(), 1);
    assert_eq!(work.image.unwrap().sexual, 2.0);
    let banner = work.banner_image.unwrap();
    assert_eq!(
        banner.thumbnail,
        "https://image.kungal.iloveren.link/b.webp"
    );
    assert_eq!(banner.sexual, 0.0);
    let mut shot_banner = item();
    shot_banner["banner"]["origin"] = json!("screenshot");
    assert!(nextmoe::work(&shot_banner).unwrap().banner_image.is_none());
    let mut tiny_banner = item();
    tiny_banner["banner"]["origin"] = json!("cover");
    tiny_banner["banner"]["width"] = json!(499);
    tiny_banner["banner"]["height"] = json!(353);
    assert!(nextmoe::work(&tiny_banner).unwrap().banner_image.is_none());
    let langs: Vec<_> = work
        .intros
        .iter()
        .map(|i| (i.lang.as_str(), i.machine))
        .collect();
    assert_eq!(langs, [("ja", false), ("zh-Hans", true)]);
    // A record that covers two works identifies neither.
    let mut merged = item();
    merged["refs"]
        .as_array_mut()
        .unwrap()
        .push(json!({"source": "vndb", "external_id": "v2"}));
    assert!(nextmoe::work(&merged).unwrap().vndb.is_none());
    let twice = [item(), item()];
    assert!(nextmoe::by_vndb(twice.iter().filter_map(nextmoe::work)).is_empty());
}

// spec: HOST-VNDB-4
#[test]
fn only_a_certain_match_is_accepted_without_a_shared_identifier() {
    let known = Known::of(&game(Some(novel("v900001")), vec![])).unwrap();
    let plain_entry = |change: fn(&mut Value)| {
        let mut entry = subject();
        entry["infobox"][2]["value"] = json!([]);
        change(&mut entry);
        bangumi::work(&entry).unwrap()
    };
    let linked = bangumi::work(&subject()).unwrap();
    assert!(
        known
            .recognize(vec![plain_entry(|_| ()), linked])
            .unwrap()
            .vndb
            .is_some()
    );
    assert!(known.recognize(vec![plain_entry(|_| ())]).is_some());
    assert!(
        known
            .recognize(vec![plain_entry(|e| e["name"] = json!("星 の 港！"))])
            .is_some()
    );
    assert!(
        known
            .recognize(vec![plain_entry(|e| e["name"] = json!("星の港 完全版"))])
            .is_none()
    );
    assert!(
        known
            .recognize(vec![plain_entry(|_| ()), plain_entry(|_| ())])
            .is_none()
    );
    assert!(
        known
            .recognize(vec![plain_entry(|e| {
                e["date"] = json!("2019-01-01");
                e["infobox"][1]["value"] = json!("Someone else");
            })])
            .is_none()
    );
    // The same name that points at another VNDB entry is another work.
    let other = Known::of(&game(Some(novel("v2")), vec![])).unwrap();
    assert!(
        other
            .recognize(vec![bangumi::work(&subject()).unwrap()])
            .is_none()
    );
}

// spec: HOST-VNDB-3
#[test]
fn the_vndb_entry_is_the_key_and_another_source_stands_in() {
    let key = |game: &LibraryGame| Key::of(game).map(|key| key.0);
    let mut alone = bangumi::work(&subject()).unwrap();
    alone.vndb = None;
    assert_eq!(key(&game(None, vec![])), None);
    assert_eq!(key(&game(None, vec![alone.clone()])).unwrap(), "bangumi:41");
    let named = nextmoe::work(&item()).unwrap();
    assert_eq!(
        key(&game(None, vec![alone.clone(), named])).unwrap(),
        "vndb:v900001"
    );
    assert_eq!(
        key(&game(Some(novel("v3")), vec![alone])).unwrap(),
        "vndb:v3"
    );
}

// spec: HOST-VNDB-6
#[test]
fn only_joined_entries_that_agree_name_the_vndb_entry() {
    let entry = |change: fn(&mut Work)| {
        let mut work = nextmoe::work(&item()).unwrap();
        change(&mut work);
        work
    };
    let mut linked = bangumi::work(&subject()).unwrap();
    linked.vndb = None;
    let alone = game(None, vec![linked.clone()]);
    assert_eq!(named_vndb(&alone, &[]), None);
    assert_eq!(
        named_vndb(&alone, &[entry(|_| ())]).as_deref(),
        Some("v900001")
    );
    // Matched by its name only: it may describe the work but not identify it.
    assert_eq!(named_vndb(&alone, &[entry(|w| w.bangumi = None)]), None);
    // The linked entry names VNDB itself since the last answer.
    let mut newer = linked.clone();
    newer.vndb = Some("v2".into());
    assert_eq!(
        named_vndb(&alone, std::slice::from_ref(&newer)).as_deref(),
        Some("v2")
    );
    // Two sources that disagree identify nothing.
    assert_eq!(named_vndb(&alone, &[newer, entry(|_| ())]), None);
    let saved = game(None, vec![linked, entry(|w| w.bangumi = None)]);
    assert_eq!(Key::of(&saved).unwrap().0, "bangumi:41");
}

// spec: HOST-SAVE-11
#[test]
fn save_sync_knows_a_work_by_every_certain_identifier() {
    let mut linked = bangumi::work(&subject()).unwrap();
    linked.vndb = None;
    let mut joined = nextmoe::work(&item()).unwrap();
    let all = ["vndb:v900001", "bangumi:41", "nextmoe:77"];
    assert!(work_keys(&game(None, vec![])).is_empty());
    assert_eq!(work_keys(&game(None, vec![linked.clone()])), ["bangumi:41"]);
    let both = vec![linked.clone(), joined.clone()];
    assert_eq!(work_keys(&game(None, both.clone())), all);
    assert_eq!(work_keys(&game(Some(novel("v900001")), both)), all);
    assert_eq!(work_keys(&game(None, vec![joined.clone()])), all);
    // Neither a title match nor an entry of another VNDB work counts.
    joined.bangumi = None;
    let loose = vec![linked, joined];
    assert_eq!(work_keys(&game(None, loose.clone())), ["bangumi:41"]);
    assert_eq!(work_keys(&game(Some(novel("v2")), loose)), ["vndb:v2"]);
}

// spec: HOST-VNDB-1
#[test]
fn links_name_entries_only_on_their_own_sites() {
    let bangumi = |q| reference(q, Source::Bangumi);
    for q in [
        "https://bgm.tv/subject/41",
        "bangumi.tv/subject/41",
        "http://chii.in/subject/41/",
    ] {
        assert_eq!(bangumi(q).unwrap(), Some(Reference::Bangumi("41".into())));
    }
    assert_eq!(
        reference("https://www.kungal.com/galgame/77", Source::Nextmoe).unwrap(),
        Some(Reference::Nextmoe("77".into()))
    );
    assert_eq!(
        reference("v17", Source::Nextmoe).unwrap(),
        Some(Reference::Vndb("v17".into()))
    );
    assert!(bangumi("https://bgm.tv/person/41").is_err());
    assert!(bangumi("https://bgm.tv.example.org/subject/41").is_err());
    for title in ["星の港", "a title", "41", "Ever17 -the out of infinity-"] {
        assert_eq!(bangumi(title).unwrap(), None);
        assert_eq!(reference(title, Source::Nextmoe).unwrap(), None);
    }
}

// spec: HOST-VNDB-4
#[test]
#[ignore = "requests public metadata from Bangumi and NextMoe"]
fn public_sources_agree_on_one_work() {
    let linked = game(
        Some(Novel {
            id: "v20424".into(),
            title: "Summer Pockets".into(),
            ..Default::default()
        }),
        vec![],
    );
    let found = gather(
        Catalog::default(),
        &linked,
        &[Source::Nextmoe, Source::Bangumi],
    )
    .unwrap();
    assert_eq!(found.len(), 2);
    assert!(found.iter().all(|work| !work.intros.is_empty()));
    assert_eq!(found[0].bangumi.as_deref(), Some(found[1].id.as_str()));
    assert_eq!(found[1].vndb.as_deref(), Some("v20424"));
    for work in &found {
        let image = work.image.as_ref().unwrap();
        let host = work.source.image_host();
        let data = vndb::cover_data(image, host, CoverQuality::High).unwrap();
        assert!(data.starts_with("data:image/"));
    }
    let by_name = Source::Nextmoe
        .search(Catalog::default(), "Summer Pockets", 1)
        .unwrap();
    assert!(by_name.results.iter().any(|work| work.id == found[0].id));
}

#[test]
fn a_failed_character_lookup_keeps_the_names_that_arrived() {
    let detail = |id: u64| {
        json!({
            "name": format!("原{id}"),
            "infobox": [{"key": "简体中文名", "value": format!("译{id}")}]
        })
    };
    let ids: Vec<u64> = (1..=10).collect();
    let roster = bangumi::details(&ids, |id| match id {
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
    let roster = bangumi::details(&ids, |id| {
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
    assert!(bangumi::details(&ids, |_| Err("offline".into())).is_err());
    assert_eq!(bangumi::details(&[], |_| unreachable!()).unwrap().missed, 0);
    assert_eq!(
        work_ref(Source::Nextmoe, "42").unwrap(),
        (Source::Nextmoe, "42")
    );
    assert_eq!(
        work_ref(Source::Nextmoe, "v17").unwrap(),
        (Source::Vndb, "v17")
    );
    assert_eq!(
        work_ref(Source::Bangumi, "bangumi:42").unwrap(),
        (Source::Bangumi, "42")
    );
}
