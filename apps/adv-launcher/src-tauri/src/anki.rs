//! Anki cards for looked-up words (HOST-OVL-13): through the AnkiConnect
//! add-on on Windows and macOS and AnkiDroid's content provider on Android. Both get the
//! same note type, which the first card creates.
use crate::dictionary;
#[cfg(not(windows))]
use crate::game;
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(not(windows))]
use std::fs;
use std::path::Path;
use tauri::{Manager, WebviewWindow};

/// The note type.
const NAME: &str = "Hitode";
/// Anki finds duplicates by the first field.
const FIELDS: [&str; 8] = [
    "Word",
    "Reading",
    "Pitch",
    "Definition",
    "Sentence",
    "Translation",
    "Source",
    "Picture",
];
const FRONT: &str = r#"<div class="word">{{Word}}</div>
<div class="sentence">{{Sentence}}</div>"#;
const BACK: &str = r#"{{FrontSide}}
<hr id="answer">
<div class="reading">{{#Pitch}}{{Pitch}}{{/Pitch}}{{^Pitch}}{{Reading}}{{/Pitch}}</div>
<div class="definition">{{Definition}}</div>
<div class="translation">{{Translation}}</div>
<div class="picture">{{Picture}}</div>
<div class="source">{{Source}}</div>"#;
const CSS: &str = r#".card { font-family: sans-serif; font-size: 18px; line-height: 1.6; text-align: center; }
.word { font-size: 34px; }
.sentence b { color: #2f6bdc; }
.nightMode .sentence b { color: #8fb0f5; }
.reading { font-size: 22px; }
.pitch { margin: 0 0.4em; }
.high { border-top: 2px solid currentColor; }
.falls { border-right: 2px solid currentColor; }
.definition { display: inline-block; max-width: 36em; text-align: left; }
.definition ul, .definition ol { margin: 0; padding-left: 1.4em; }
.definition small { margin-right: 0.4em; opacity: 0.7; }
.translation { margin: 0.6em 0; }
.picture img { max-width: 100%; }
.source { font-size: 14px; opacity: 0.6; }"#;

#[derive(Deserialize)]
struct Mora {
    text: String,
    high: bool,
    falls: bool,
}

#[derive(Deserialize)]
struct Definition {
    tags: String,
    content: Vec<Value>,
}

#[derive(Deserialize)]
pub(crate) struct Card {
    word: String,
    reading: String,
    pitches: Vec<Vec<Mora>>,
    definitions: Vec<Definition>,
    /// The line before the word, the word as written there, and the rest.
    sentence: [String; 3],
    translation: String,
    /// The game's name.
    source: String,
    /// The line is still on screen, so a screenshot shows its scene.
    #[cfg(not(windows))]
    current: bool,
}

fn escape(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' => out.push_str("<br>"),
            c => out.push(c),
        }
    }
}

fn escaped(text: &str) -> String {
    let mut out = String::new();
    escape(text, &mut out);
    out
}

/// Draw what [`dictionary::simplify`] left of a definition.
fn draw(nodes: &[Value], out: &mut String) {
    for node in nodes {
        if let Value::String(text) = node {
            escape(text, out);
            continue;
        }
        let tag = node["tag"].as_str().unwrap();
        out.push_str(&format!("<{tag}>"));
        if let Value::Array(content) = &node["content"] {
            draw(content, out);
            out.push_str(&format!("</{tag}>"));
        }
    }
}

impl Card {
    /// Every field but the picture, as HTML.
    fn fields(&self) -> [String; 7] {
        let mut pitch = String::new();
        for morae in &self.pitches {
            pitch.push_str(r#"<span class="pitch">"#);
            for mora in morae {
                let class = match (mora.high, mora.falls) {
                    (true, true) => "high falls",
                    (true, false) => "high",
                    _ => "low",
                };
                pitch.push_str(&format!(r#"<span class="{class}">"#));
                escape(&mora.text, &mut pitch);
                pitch.push_str("</span>");
            }
            pitch.push_str("</span>");
        }
        let mut definition = String::new();
        for Definition { tags, content } in &self.definitions {
            definition.push_str("<div>");
            if !tags.is_empty() {
                definition.push_str(&format!("<small>{}</small>", escaped(tags)));
            }
            for content in content {
                let mut nodes = Vec::new();
                dictionary::simplify(content, &mut nodes);
                definition.push_str("<div>");
                draw(&nodes, &mut definition);
                definition.push_str("</div>");
            }
            definition.push_str("</div>");
        }
        let [before, word, after] = self.sentence.each_ref().map(|part| escaped(part));
        [
            escaped(&self.word),
            escaped(&self.reading),
            pitch,
            definition,
            format!("{before}<b>{word}</b>{after}"),
            escaped(&self.translation),
            escaped(&self.source),
        ]
    }
}

/// The game's current frame as a JPEG.
#[cfg(not(windows))]
async fn picture(window: &WebviewWindow, dir: &Path) -> Result<Vec<u8>, String> {
    let path = dir.join("frame.png");
    game::capture(window, path.clone()).await?;
    crate::game_storage::worker(move || {
        let png = fs::read(&path)?;
        fs::remove_file(&path)?;
        crate::screenshot::png_thumbnail_jpeg(&png, 1280).map_err(std::io::Error::other)
    })
    .await
}

/// Check that Anki can take cards. On Android this asks for AnkiDroid's
/// permission.
#[tauri::command]
pub(crate) async fn anki_connect() -> Result<(), String> {
    backend::connect().await
}

/// Add a card to `deck`. Returns false if Anki already has the word.
#[tauri::command]
pub(crate) async fn anki_add(
    window: WebviewWindow,
    card: Card,
    deck: String,
) -> Result<bool, String> {
    let dir = window.path().app_cache_dir().map_err(|_| "failed")?;
    let dir = dir.join("anki");
    // The Windows reader uses selected glossary text or a pasted sentence.
    // It has no embedded frame to capture.
    #[cfg(windows)]
    let picture = None;
    #[cfg(not(windows))]
    let picture = if card.current {
        picture(&window, &dir)
            .await
            .inspect_err(|error| log::warn!("Anki picture: {error}"))
            .ok()
    } else {
        None
    };
    let name = format!("hitode-{}.jpg", crate::library::now());
    backend::add(
        &deck,
        &card.fields(),
        picture.map(|data| (name, data)),
        &dir,
    )
    .await
}

#[cfg(any(windows, target_os = "macos"))]
mod backend {
    use super::*;
    use base64::Engine;
    use std::time::Duration;

    const URL: &str = "http://127.0.0.1:8765";

    /// Run an action of AnkiConnect's version 6 interface.
    async fn ask(url: &str, action: &str, params: Value) -> Result<Value, String> {
        // not-android: AnkiConnect is used only on Windows and macOS.
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| "failed")?;
        let reply: Value = client
            .post(url)
            .json(&json!({ "action": action, "version": 6, "params": params }))
            .send()
            .await
            .map_err(|_| "unreachable")?
            .error_for_status()
            .map_err(|_| "unreachable")?
            .json()
            .await
            .map_err(|_| "unreachable")?;
        match reply.get("error") {
            Some(Value::Null) => reply.get("result").cloned().ok_or_else(|| "failed".into()),
            Some(Value::String(error)) if error.contains("duplicate") => Err("duplicate".into()),
            // AnkiConnect can echo the contents of a note in an error.
            _ => Err("failed".into()),
        }
    }

    pub async fn connect() -> Result<(), String> {
        match ask(URL, "version", json!({})).await?.as_u64() {
            Some(6..) => Ok(()),
            _ => Err("failed".into()),
        }
    }

    pub async fn add(
        deck: &str,
        fields: &[String; 7],
        picture: Option<(String, Vec<u8>)>,
        _: &Path,
    ) -> Result<bool, String> {
        add_to(URL, deck, fields, picture).await
    }

    pub(super) async fn add_to(
        url: &str,
        deck: &str,
        fields: &[String; 7],
        picture: Option<(String, Vec<u8>)>,
    ) -> Result<bool, String> {
        let known = ask(url, "modelNames", json!({})).await?;
        if !known.as_array().ok_or("failed")?.contains(&json!(NAME)) {
            let model = json!({
                "modelName": NAME, "inOrderFields": FIELDS, "css": CSS,
                "cardTemplates": [{ "Name": "Card 1", "Front": FRONT, "Back": BACK }],
            });
            ask(url, "createModel", model).await?;
        }
        ask(url, "createDeck", json!({ "deck": deck })).await?;
        let fields: serde_json::Map<_, _> = FIELDS
            .iter()
            .zip(fields)
            .map(|(name, value)| ((*name).to_owned(), json!(value)))
            .collect();
        let mut note = json!({
            "deckName": deck, "modelName": NAME, "fields": fields, "tags": ["hitode"],
        });
        if let Some((name, data)) = picture {
            let data = base64::engine::general_purpose::STANDARD.encode(data);
            note["picture"] = json!([{ "data": data, "filename": name, "fields": ["Picture"] }]);
        }
        match ask(url, "addNote", json!({ "note": note })).await {
            Ok(id) if id.is_u64() => Ok(true),
            Ok(_) => Err("failed".into()),
            Err(error) if error == "duplicate" => Ok(false),
            Err(error) => Err(error),
        }
    }
}

#[cfg(target_os = "android")]
mod backend {
    use super::*;

    /// Ask AnkiDroid from a worker, because it can take a while to start.
    async fn ask(note: Option<String>) -> Result<String, String> {
        tauri::async_runtime::spawn_blocking(move || crate::android::anki(note.as_deref()))
            .await
            .ok()
            .flatten()
            .ok_or_else(|| "failed".into())
    }

    pub async fn connect() -> Result<(), String> {
        match ask(None).await?.as_str() {
            "ready" => Ok(()),
            error => Err(error.into()),
        }
    }

    pub async fn add(
        deck: &str,
        fields: &[String; 7],
        picture: Option<(String, Vec<u8>)>,
        dir: &Path,
    ) -> Result<bool, String> {
        // AnkiDroid copies the file through the app's FileProvider.
        let path = picture.and_then(|(name, data)| {
            let path = dir.join(name);
            fs::write(&path, data).ok().map(|()| path)
        });
        let note = json!({
            "type": NAME, "names": FIELDS, "front": FRONT, "back": BACK, "css": CSS,
            "deck": deck, "fields": fields, "picture": path,
        });
        let status = ask(Some(note.to_string())).await;
        if let Some(path) = path {
            let _ = fs::remove_file(path);
        }
        match status?.as_str() {
            "added" => Ok(true),
            "duplicate" => Ok(false),
            error => Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests;
