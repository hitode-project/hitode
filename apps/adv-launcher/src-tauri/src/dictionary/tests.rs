use super::*;
use crate::save_archive::{ZipWriteEntry, write_zip};

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("hitode-dict-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Self(dir)
    }

    fn import(&self, title: &str, now: u64, banks: &[(&str, Value)]) -> Result<(), Error> {
        let index = json!({ "title": title, "format": 3, "revision": "1", "attribution": "Test" });
        import(&archive(index, banks), &self.0, now)
    }

    fn lookup(&self, text: &str) -> Lookup {
        lookup(&open_all(&self.0).unwrap(), text).unwrap()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn archive(index: Value, banks: &[(&str, Value)]) -> Vec<u8> {
    let mut files = vec![ZipWriteEntry {
        path: "index.json".into(),
        data: index.to_string().into_bytes(),
    }];
    files.extend(banks.iter().map(|(path, rows)| ZipWriteEntry {
        path: (*path).into(),
        data: rows.to_string().into_bytes(),
    }));
    write_zip(&files).unwrap()
}

fn entry(text: &str, reading: &str, rules: &str, score: i32, meaning: &str) -> Value {
    json!([text, reading, "", rules, score, [meaning], 0, ""])
}

/// The words with how much of the text each covers.
fn found(lookup: &Lookup) -> Vec<(&str, usize)> {
    lookup
        .words
        .iter()
        .map(|w| (w.text.as_str(), w.length))
        .collect()
}

// spec: HOST-OVL-12
#[test]
fn the_longest_word_comes_first_with_its_details() {
    let dir = Folder::new("words");
    let words = json!([
        entry("空", "そら", "", 1, "sky"),
        entry("見る", "みる", "v1", 1, "to see"),
        entry("見上げる", "みあげる", "v1", 1, "to look up"),
        entry("見上げた", "みあげた", "adj-pn", 1, "admirable"),
        entry("掛ける", "かける", "v1", 9, "to hang"),
        entry("駆ける", "かける", "v1", 1, "to run"),
        entry("駈ける", "かける", "v1", 1, "to run"),
        entry("かけ", "", "n", 0, "bet"),
        entry("コップ", "", "n", 0, "glass"),
    ]);
    dir.import("Words", 2, &[("term_bank_1.json", words)])
        .unwrap();
    let details = json!([
        ["掛ける", "pitch", { "reading": "カケル", "pitches": [{ "position": 2 }, { "position": "LHL" }] }],
        ["掛ける", "pitch", { "reading": "かかる", "pitches": [{ "position": 0 }] }],
        ["掛ける", "freq", { "reading": "かける", "frequency": { "value": 7, "displayValue": "7位" } }],
        ["空", "freq", 42],
        ["空", "ipa", { "reading": "そら", "transcriptions": [] }]
    ]);
    dir.import("Details", 1, &[("term_meta_bank_1.json", details)])
        .unwrap();

    let result = dir.lookup("見上げたら、空が");
    assert_eq!(
        found(&result),
        [
            ("見上げる", 5),
            ("見上げた", 4),
            // The stem of a verb is a word too.
            ("見る", 1)
        ]
    );
    // A word wrapped over two lines, and its length in the text on screen.
    let result = dir.lookup("見上\nげない");
    assert_eq!(found(&result)[0], ("見上げる", 6));

    let result = dir.lookup("かけた。");
    // Both kanji spellings, the more common one first, then the shorter word.
    assert_eq!(found(&result), [("掛ける", 3), ("駆ける", 3), ("かけ", 2)]);
    assert_eq!(result.words[1].spellings, ["駈ける"]);
    assert_eq!(result.words[0].pitches, [2]);
    assert_eq!(result.words[0].frequencies[0].text, "7位");
    assert_eq!(result.words[0].definitions[0].content, [json!(["to hang"])]);
    assert_eq!(dir.lookup("空").words[0].frequencies[0].text, "42");
    assert_eq!(found(&dir.lookup("カケル"))[0].0, "掛ける");
    assert_eq!(found(&dir.lookup("コップ")), [("コップ", 3)]);
    for text in ["", "。空", "abc", "𠮷"] {
        assert!(dir.lookup(text).words.is_empty());
    }
}

// spec: HOST-OVL-12
#[test]
fn a_new_revision_replaces_its_dictionary_and_keeps_its_place() {
    let dir = Folder::new("update");
    let bank = |meaning: &str| json!([entry("海", "うみ", "", 0, meaning)]);
    dir.import("A", 1, &[("term_bank_1.json", bank("old"))])
        .unwrap();
    dir.import("B", 2, &[("term_bank_1.json", bank("other"))])
        .unwrap();
    dir.import("A", 3, &[("term_bank_1.json", bank("new"))])
        .unwrap();
    let result = dir.lookup("海");
    let shown: Vec<_> = result.words[0]
        .definitions
        .iter()
        .map(|d| (d.dictionary.as_str(), d.content[0][0].as_str().unwrap()))
        .collect();
    assert_eq!(shown, [("A", "new"), ("B", "other")]);
    let all = open_all(&dir.0).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(
        (all[0].footer.terms, all[0].footer.attribution.as_str()),
        (1, "Test")
    );
}

// spec: HOST-OVL-12
#[test]
fn entries_are_found_across_blocks_and_pages_of_keys() {
    let dir = Folder::new("pages");
    let filler = "x".repeat(500);
    let mut rows: Vec<_> = (0..400)
        .map(|i| {
            let word = char::from_u32(0x4e00 + i).unwrap().to_string();
            entry(&word, "", "", 0, &format!("{i} {filler}"))
        })
        .collect();
    // More rows with one key than a page holds.
    rows.extend((0..150).map(|i| entry("同じ", "", "", -i, &i.to_string())));
    dir.import("Pages", 1, &[("term_bank_1.json", rows.into())])
        .unwrap();
    let all = open_all(&dir.0).unwrap();
    assert!(all[0].footer.blocks.len() > 3 && all[0].footer.pages.len() > 6);
    for i in 0..400 {
        let word = char::from_u32(0x4e00 + i).unwrap().to_string();
        let result = lookup(&all, &word).unwrap();
        let shown = result.words[0].definitions[0].content[0][0]
            .as_str()
            .unwrap();
        assert!(shown.starts_with(&format!("{i} ")));
    }
    let result = lookup(&all, "同じ").unwrap();
    let shown: Vec<_> = result.words[0]
        .definitions
        .iter()
        .map(|d| &d.content[0][0])
        .collect();
    assert_eq!(shown.len(), 150);
    assert_eq!((shown[0], shown[149]), (&json!("0"), &json!("149")));
}

// spec: HOST-OVL-12
#[test]
fn definitions_keep_plain_elements_only() {
    let glossary = json!([
        "one",
        { "type": "text", "text": "two" },
        { "type": "image", "path": "a.png" },
        { "type": "structured-content", "content": [
            { "tag": "span", "data": { "class": "tag" }, "content": "noun" },
            { "tag": "a", "href": "javascript:alert(1)", "content": "link" },
            { "tag": "script", "content": " text" },
            { "tag": "ruby", "content": ["海", { "tag": "rp", "content": "(" }, { "tag": "rt", "content": "うみ" }] },
            { "tag": "img", "path": "b.svg", "alt": "[b]" },
            { "tag": "br" },
            { "tag": "div", "style": { "color": "red" }, "content": { "tag": "span", "content": "<b>" } },
            { "tag": "li", "content": [] },
            { "tag": "tr", "content": [{ "tag": "th" }, { "tag": "td", "content": "a" }] }
        ] },
        ["基", ["past"]]
    ]);
    assert_eq!(
        Value::from(definitions(&glossary)),
        json!([
            ["one"],
            ["two"],
            [
                { "tag": "small", "content": ["noun"] },
                "link text",
                { "tag": "ruby", "content": ["海", { "tag": "rt", "content": ["うみ"] }] },
                "[b]",
                { "tag": "br" },
                { "tag": "div", "content": ["<b>"] },
                { "tag": "tr", "content": [
                    { "tag": "th", "content": [] },
                    { "tag": "td", "content": ["a"] }
                ] }
            ]
        ])
    );
    assert_eq!(definitions(&json!([["基", ["past"]]])), [json!(["→ 基"])]);
}

// spec: HOST-OVL-12
#[test]
fn a_rejected_archive_leaves_nothing_behind() {
    let dir = Folder::new("reject");
    let words = json!([entry("海", "うみ", "", 0, "sea")]);
    dir.import("A", 1, &[("term_bank_1.json", words.clone())])
        .unwrap();
    assert_eq!(import(b"not an archive", &dir.0, 2), Err("format"));
    let banks = [("term_bank_1.json", words)];
    assert_eq!(
        import(
            &archive(json!({ "title": "A", "format": 1 }), &banks),
            &dir.0,
            2
        ),
        Err("version")
    );
    assert_eq!(
        import(&archive(json!({ "format": 3 }), &banks), &dir.0, 2),
        Err("format")
    );
    assert_eq!(dir.import("A", 2, &[]), Err("empty"));
    assert_eq!(
        dir.import("A", 2, &[("term_bank_1.json", json!({}))]),
        Err("format")
    );
    let names: Vec<_> = fs::read_dir(&dir.0)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(names.len(), 1);
    assert_eq!(found(&dir.lookup("海")), [("海", 1)]);
    // A damaged file is skipped, and the others still work.
    fs::write(dir.0.join("bad.dict"), b"HTDICT01").unwrap();
    assert_eq!(open_all(&dir.0).unwrap().len(), 1);
}

// spec: HOST-OVL-12
#[test]
fn imports_at_the_same_time_do_not_mix() {
    let dir = Folder::new("parallel");
    std::thread::scope(|scope| {
        for title in ["A", "B", "C", "D"] {
            let dir = &dir;
            scope.spawn(move || {
                let rows: Vec<_> = (0..5000)
                    .map(|i| entry(&format!("{title}{i}"), "", "", 1, &format!("{title} {i}")))
                    .collect();
                dir.import(title, 1, &[("term_bank_1.json", json!(rows))])
                    .unwrap();
            });
        }
    });
    assert_eq!(open_all(&dir.0).unwrap().len(), 4);
    for title in ["A", "B", "C", "D"] {
        let text = format!("{title}4999");
        assert_eq!(found(&dir.lookup(&text))[0], (text.as_str(), 5));
    }
}
