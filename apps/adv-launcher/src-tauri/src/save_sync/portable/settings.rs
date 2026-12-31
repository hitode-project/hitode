//! Only a closed list of display and reading preferences crosses devices.
use super::*;

type Fields = BTreeMap<String, Value>;

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct PortableSettingsInput {
    global: Fields,
    games: BTreeMap<String, Game>,
}
#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Game {
    codepage: Option<u32>,
    overrides: Fields,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Timed<T> {
    updated_at: u64,
    value: T,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PortableSettings {
    global: BTreeMap<String, Timed<Value>>,
    games: BTreeMap<String, Timed<Game>>,
}

fn safe_text(text: &str) -> bool {
    text.len() <= 256
        && !text.contains(['/', char::from(92)])
        && !text.chars().any(char::is_control)
        && !text.contains("..")
        && !text.starts_with('~')
        && !text.contains("://")
}

fn style(v: &Value) -> bool {
    v.as_object().is_some_and(|map| {
        map.iter().all(|(k, v)| match k.as_str() {
            "translationOnly" | "lookup" | "locked" | "selectLocked" => v.is_boolean(),
            "scale" | "width" | "transparency" => v.is_number(),
            "position" => {
                v.is_null()
                    || v.as_object().is_some_and(|m| {
                        m.iter()
                            .all(|(k, v)| matches!(k.as_str(), "x" | "y") && v.is_number())
                    })
            }
            "language" | "source" => v.as_object().is_some_and(|m| {
                m.iter().all(|(k, v)| {
                    safe_text(k)
                        && v.as_str()
                            .is_some_and(|s| s.starts_with('#') && safe_text(s))
                })
            }),
            "align" | "colorBy" | "background" | "original" => v.as_str().is_some_and(safe_text),
            _ => false,
        })
    })
}

fn allowed(key: &str, value: &Value, game: bool) -> bool {
    if game {
        match key {
            "customAspect" | "customZoom" => return value.is_number(),
            "scale" | "filter" | "dedither" | "displayProfile" | "smooth" | "ff" | "gothic"
            | "mincho" | "chinese" => (),
            _ => return false,
        }
    } else {
        match key {
            "subtitleStyle" => return style(value),
            "tidyCollage" | "blurAdult" | "dimOfflineCards" | "pauseInBackground" | "showFps" => {
                return value.is_boolean();
            }
            "stickerScale" => return value.is_number(),
            "skin"
            | "backdrop"
            | "immersiveBackground"
            | "theme"
            | "accent"
            | "cardText"
            | "language"
            | "librarySort"
            | "coverQuality"
            | "coverFilter"
            | "coverUpscaleThreshold"
            | "ankiDeck"
            | "scale"
            | "filter"
            | "dedither"
            | "displayProfile"
            | "fastForward" => (),
            _ => return false,
        }
    }
    value.as_str().is_some_and(safe_text) || (key == "dedither" && value.is_boolean())
}

fn merge<T: Serialize>(map: &mut BTreeMap<String, Timed<T>>, key: String, next: Timed<T>) {
    if map.get(&key).is_none_or(|old| {
        next.updated_at > old.updated_at
            || (next.updated_at == old.updated_at
                && serde_json::to_vec(&next.value).ok() > serde_json::to_vec(&old.value).ok())
    }) {
        map.insert(key, next);
    }
}

impl PortableSettings {
    pub(super) fn record_count(&self) -> usize {
        self.global.len() + self.games.len()
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.global.is_empty() && self.games.is_empty()
    }
    pub(super) fn ingest(&mut self, input: PortableSettingsInput, now: u64) -> Result<(), String> {
        let mut next = self.clone();
        for (key, value) in input.global {
            if allowed(&key, &value, false)
                && self.global.get(&key).is_none_or(|v| v.value != value)
            {
                let updated_at = self
                    .global
                    .get(&key)
                    .map_or(now, |old| now.max(old.updated_at.saturating_add(1)));
                next.global.insert(key, Timed { updated_at, value });
            }
        }
        for (key, mut value) in input.games {
            if !valid_work_key(&key) || !matches!(value.codepage, None | Some(932 | 936 | 950)) {
                continue;
            }
            value.overrides.retain(|k, v| allowed(k, v, true));
            if self.games.get(&key).is_none_or(|v| v.value != value) {
                let updated_at = self
                    .games
                    .get(&key)
                    .map_or(now, |old| now.max(old.updated_at.saturating_add(1)));
                next.games.insert(key, Timed { updated_at, value });
            }
        }
        if !fits(&next, SETTINGS_LIMIT) {
            return Err("Portable settings exceed 128 KiB".into());
        }
        *self = next;
        Ok(())
    }
    pub(super) fn merge(&mut self, other: &Self) -> bool {
        let mut next = self.clone();
        for (key, row) in &other.global {
            if allowed(key, &row.value, false) {
                merge(&mut next.global, key.clone(), row.clone())
            }
        }
        for (key, row) in &other.games {
            if valid_work_key(key) && matches!(row.value.codepage, None | Some(932 | 936 | 950)) {
                let mut row = row.clone();
                row.value.overrides.retain(|k, v| allowed(k, v, true));
                merge(&mut next.games, key.clone(), row)
            }
        }
        if !fits(&next, SETTINGS_LIMIT) {
            return false;
        }
        *self = next;
        true
    }
    pub(super) fn codepage(&self, key: &str) -> Option<u32> {
        self.games.get(key)?.value.codepage
    }
}

// spec: HOST-SAVE-8 HOST-SAVE-9 HOST-SAVE-10 HOST-SAVE-22
#[test]
fn per_field_merge_and_local_exclusions() {
    use serde_json::json;
    let mut local = PortableSettings::default();
    let input=serde_json::from_value(json!({"global":{"theme":"dark","skin":"paper","ankiCards":true,
        "fetchVndb":true,"fetchBangumi":true,"fetchNextmoe":true,"sourcesAsked":true,"vndbAsked":true,"autoJit":true,
        "copyImports":true,"hideControls":true,"touchMode":"direct","touchControls":true,"apiKey":"secret",
        "subtitleStyle":{"apiKey":"secret"}},"games":{"vndb:v101":{"codepage":932,
        "overrides":{"scale":"fit","gothic":"folder/font.ttf","fontFiles":["secret"],"discs":["secret"],"nativeLaunch":"secret"}}}})).unwrap();
    local.ingest(input, 20).unwrap();
    assert_eq!(local.global.len(), 2);
    assert_eq!(local.games["vndb:v101"].value.overrides.len(), 1);
    let mut other = PortableSettings::default();
    other
        .ingest(
            serde_json::from_value(json!({"global":{"theme":"old","language":"en"}})).unwrap(),
            10,
        )
        .unwrap();
    other
        .ingest(
            serde_json::from_value(json!({"global":{"skin":"new"}})).unwrap(),
            30,
        )
        .unwrap();
    local.merge(&other);
    assert_eq!(local.global["theme"].value, "dark");
    assert_eq!(local.global["skin"].value, "new");
    assert_eq!(local.global["language"].value, "en");
    assert!(!serde_json::to_string(&local).unwrap().contains("secret"));
}
