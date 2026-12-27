use super::*;

fn card() -> Card {
    serde_json::from_value(json!({
        "word": "空<",
        "reading": "そら",
        "pitches": [[
            { "text": "そ", "high": true, "falls": true },
            { "text": "ら", "high": false, "falls": false }
        ]],
        "definitions": [{ "dictionary": "D", "tags": "n", "content": [[
            { "tag": "ul", "content": [{ "tag": "li", "content": ["sky & <b>"] }] },
            { "tag": "script", "content": ["alert(1)"] },
            { "tag": "br" }
        ]] }],
        "sentence": ["黄昏の\n", "空", "を<見上げた>。"],
        "translation": "I looked up & <smiled>.",
        "source": "Game",
        "current": true
    }))
    .unwrap()
}

// spec: HOST-OVL-13
#[test]
fn a_card_marks_the_word_and_escapes_every_text() {
    assert_eq!(
        card().fields(),
        [
            "空&lt;",
            "そら",
            r#"<span class="pitch"><span class="high falls">そ</span><span class="low">ら</span></span>"#,
            "<div><small>n</small><div><ul><li>sky &amp; &lt;b&gt;</li></ul>alert(1)<br></div></div>",
            "黄昏の<br><b>空</b>を&lt;見上げた&gt;。",
            "I looked up &amp; &lt;smiled&gt;.",
            "Game",
        ]
    );
    assert_eq!(FIELDS.len(), card().fields().len() + 1);
}

#[cfg(any(windows, target_os = "macos"))]
mod anki_connect {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// An AnkiConnect that has `types` and gives `note` as the reply to a new note.
    fn serve(types: Value, note: Value) -> (String, Arc<Mutex<Vec<Value>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let mut size = 0;
                loop {
                    let mut line = String::new();
                    stream.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        size = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; size];
                stream.read_exact(&mut body).unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                let reply = match body["action"].as_str().unwrap() {
                    "modelNames" => json!({ "result": types, "error": null }),
                    "addNote" => note.clone(),
                    _ => json!({ "result": 1, "error": null }),
                };
                log.lock().unwrap().push(body);
                let reply = reply.to_string();
                write!(
                    stream.get_mut(),
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
            }
        });
        (url, asked)
    }

    fn add(url: &str, picture: Option<(String, Vec<u8>)>) -> Result<bool, String> {
        tauri::async_runtime::block_on(backend::add_to(url, "Games", &card().fields(), picture))
    }

    // spec: HOST-OVL-13
    #[test]
    fn the_first_card_creates_its_note_type() {
        let (url, asked) = serve(json!(["Basic"]), json!({ "result": 7, "error": null }));
        assert_eq!(add(&url, Some(("a.jpg".into(), b"hi".to_vec()))), Ok(true));
        let asked = asked.lock().unwrap();
        let actions: Vec<_> = asked
            .iter()
            .map(|a| a["action"].as_str().unwrap())
            .collect();
        assert_eq!(
            actions,
            ["modelNames", "createModel", "createDeck", "addNote"]
        );
        assert_eq!(asked[1]["params"]["inOrderFields"], json!(FIELDS));
        let note = &asked[3]["params"]["note"];
        assert_eq!(note["deckName"], "Games");
        assert_eq!(note["fields"]["Reading"], "そら");
        assert_eq!(
            note["picture"],
            json!([{ "data": "aGk=", "filename": "a.jpg", "fields": ["Picture"] }])
        );
    }

    // spec: HOST-OVL-13
    #[test]
    fn a_text_only_card_requires_a_note_id_and_preserves_the_existing_model() {
        let (url, asked) = serve(json!([NAME]), json!({ "result": 42, "error": null }));
        assert_eq!(add(&url, None), Ok(true));
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 3);
        let note = &asked[2]["params"]["note"];
        assert_eq!(note["modelName"], NAME);
        assert_eq!(note["fields"]["Word"], card().fields()[0]);
        assert!(note.get("picture").is_none());
        for reply in [json!({}), json!({ "error": null, "result": null })] {
            let (url, _) = serve(json!([NAME]), reply);
            assert_eq!(add(&url, None), Err("failed".into()));
        }
    }

    // spec: HOST-OVL-13
    #[test]
    fn a_known_word_and_a_missing_anki_are_told_apart() {
        let duplicate = "cannot create note because it is a duplicate";
        let (url, asked) = serve(json!([NAME]), json!({ "result": null, "error": duplicate }));
        assert_eq!(add(&url, None), Ok(false));
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 3);
        assert!(asked[2]["params"]["note"]["picture"].is_null());
        let (url, _) = serve(json!([NAME]), json!({ "result": null, "error": "other" }));
        assert_eq!(add(&url, None), Err("failed".into()));
        let closed = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert_eq!(
            add(&format!("http://{closed}"), None),
            Err("unreachable".into())
        );
    }
}
