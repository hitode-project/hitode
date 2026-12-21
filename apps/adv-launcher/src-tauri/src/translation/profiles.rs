//! Named translation services. Only the selected profile's editable fields
//! and credential-free labels for the other profiles cross the webview boundary.
pub(crate) mod recovery;

use super::{Error, Instructions, Protocol, Translations, api};
use crate::credentials::{CredentialStore, Protection};
use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager, State, async_runtime};

const STORE: CredentialStore = CredentialStore("translation");
const MAX_TURNS: usize = 16;

fn default_context_turns() -> usize {
    4
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Effort {
    Low,
    Medium,
    High,
}

fn default_effort() -> Option<Effort> {
    Some(Effort::Low)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Config {
    #[serde(default)]
    pub(super) profile_id: String,
    #[serde(default)]
    pub(super) profile_name: String,
    #[serde(default)]
    pub(super) protocol: Protocol,
    pub(super) base_url: String,
    pub(super) model: String,
    pub(super) target: String,
    #[serde(default = "default_context_turns")]
    pub(super) context_turns: usize,
    #[serde(default)]
    pub(super) system_prompt: String,
    #[serde(default = "default_effort")]
    pub(super) effort: Option<Effort>,
    pub(super) max_tokens: Option<u32>,
    pub(super) api_key: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            profile_id: String::new(),
            profile_name: String::new(),
            protocol: Protocol::OpenAI,
            base_url: String::new(),
            model: String::new(),
            target: "auto".into(),
            context_turns: default_context_turns(),
            system_prompt: String::new(),
            effort: default_effort(),
            max_tokens: None,
            api_key: None,
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Settings {
    profile_id: String,
    profile_name: String,
    profiles: Vec<Summary>,
    protocol: Protocol,
    base_url: String,
    model: String,
    target: String,
    context_turns: usize,
    system_prompt: String,
    effort: Option<Effort>,
    max_tokens: Option<u32>,
    has_key: bool,
    plaintext_credentials: bool,
    revision: u64,
}

impl Config {
    pub(super) fn context_limit(&self) -> usize {
        self.context_turns.min(MAX_TURNS)
    }

    fn prepare(&mut self, previous: &Self) -> Result<(), Error> {
        self.prepare_service(previous)?;
        if self
            .max_tokens
            .is_some_and(|n| n == 0 || n > i32::MAX as u32)
        {
            return Err("tokens");
        }
        api::endpoint(self)?;
        Ok(())
    }

    fn prepare_service(&mut self, previous: &Self) -> Result<(), Error> {
        if !self.profile_id.is_empty() && self.profile_id != previous.profile_id {
            return Err("profile");
        }
        self.profile_name = self.profile_name.trim().into();
        self.base_url = self.base_url.trim().trim_end_matches('/').into();
        self.model = self.model.trim().into();
        self.context_turns = self.context_limit();
        self.system_prompt = self.system_prompt.trim().into();
        self.api_key = match self.api_key.take() {
            None if !self.profile_id.is_empty()
                && self.protocol == previous.protocol
                && self.base_url == previous.base_url =>
            {
                previous.api_key.clone()
            }
            Some(key) if !key.trim().is_empty() => {
                let key = key.trim();
                if !key.bytes().all(|b| b.is_ascii_graphic()) {
                    return Err("key");
                }
                Some(key.to_owned())
            }
            _ => None,
        };
        Ok(())
    }
}

#[derive(Clone, Serialize)]
struct Summary {
    id: String,
    name: String,
    protocol: Protocol,
    model: String,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Profiles {
    // Keeping the active config at the root reads legacy single-profile files
    // without importing or duplicating credentials.
    #[serde(flatten)]
    pub(super) active: Config,
    #[serde(default)]
    pub(super) others: Vec<Config>,
    #[serde(skip)]
    pub(super) protection: Option<Protection>,
}

impl Profiles {
    fn load(path: &std::path::Path) -> Result<Self, Error> {
        let (mut profiles, protection) = STORE.read::<Self>(path).map_err(|_| "storage")?;
        profiles.protection = Some(protection);
        if profiles.active.profile_id.is_empty() && !profiles.active.model.is_empty() {
            profiles.active.profile_id = "default".into();
        }
        Ok(profiles)
    }

    fn settings(&self, revision: u64) -> Settings {
        let active = &self.active;
        let mut profiles: Vec<_> = std::iter::once(active)
            .chain(&self.others)
            .filter(|c| !c.profile_id.is_empty())
            .map(|c| Summary {
                id: c.profile_id.clone(),
                name: if c.profile_name.is_empty() {
                    &c.model
                } else {
                    &c.profile_name
                }
                .clone(),
                protocol: c.protocol,
                model: c.model.clone(),
            })
            .collect();
        profiles.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        Settings {
            profile_id: active.profile_id.clone(),
            profile_name: active.profile_name.clone(),
            profiles,
            protocol: active.protocol,
            base_url: active.base_url.clone(),
            model: active.model.clone(),
            target: active.target.clone(),
            context_turns: active.context_limit(),
            system_prompt: active.system_prompt.clone(),
            effort: active.effort,
            max_tokens: active.max_tokens,
            has_key: active.api_key.is_some(),
            plaintext_credentials: self.protection == Some(Protection::Plaintext)
                && (active.api_key.is_some() || self.others.iter().any(|c| c.api_key.is_some())),
            revision,
        }
    }

    fn save(&mut self, mut config: Config) -> Result<(), Error> {
        config.prepare(&self.active)?;
        if config.profile_id.is_empty() {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).map_err(|_| "storage")?;
            config.profile_id = format!("{:032x}", u128::from_le_bytes(bytes));
            if !self.active.profile_id.is_empty() {
                self.others.push(std::mem::take(&mut self.active));
            }
        }
        self.active = config;
        Ok(())
    }

    fn select(&mut self, id: &str) -> Result<(), Error> {
        let other = self
            .others
            .iter_mut()
            .find(|c| c.profile_id == id)
            .ok_or("profile")?;
        std::mem::swap(&mut self.active, other);
        Ok(())
    }

    fn delete(&mut self, id: &str) -> Result<(), Error> {
        if id.is_empty() || id != self.active.profile_id {
            return Err("profile");
        }
        self.active = self.others.pop().unwrap_or_default();
        Ok(())
    }
}

#[tauri::command]
pub(crate) async fn translation_config(app: tauri::AppHandle) -> Result<Settings, Error> {
    async_runtime::spawn_blocking(move || {
        let state = app.state::<Translations>();
        let session = state.loaded_session()?;
        Ok(session.profiles.settings(session.revision))
    })
    .await
    .map_err(|_| "storage")?
}

impl Translations {
    // Only the first settings/overlay request pays for the device store. A
    // failed unlock leaves the file intact and the next open can try again.
    fn loaded_session(&self) -> Result<std::sync::MutexGuard<'_, super::Session>, Error> {
        let mut session = self.session.lock().unwrap();
        if session.profiles.protection.is_none() {
            session.profiles = Profiles::load(&self.path)?.into();
        }
        Ok(session)
    }

    fn update(
        &self,
        edit: impl FnOnce(&mut Profiles) -> Result<(), Error>,
    ) -> Result<Settings, Error> {
        let mut session = self.loaded_session()?;
        let mut profiles = (*session.profiles).clone();
        edit(&mut profiles)?;
        profiles.protection = Some(STORE.write(&self.path, &profiles).map_err(|_| "storage")?);
        session.reset();
        session.profiles = profiles.into();
        Ok(session.profiles.settings(session.revision))
    }
}

async fn change(
    app: tauri::AppHandle,
    edit: impl FnOnce(&mut Profiles) -> Result<(), Error> + Send + 'static,
) -> Result<Settings, Error> {
    async_runtime::spawn_blocking(move || {
        let settings = app.state::<Translations>().update(edit)?;
        let _ = app.emit("translation-config-changed", &settings);
        Ok(settings)
    })
    .await
    .map_err(|_| "storage")?
}

#[tauri::command]
pub(crate) async fn save_translation_config(
    app: tauri::AppHandle,
    config: Config,
) -> Result<Settings, Error> {
    change(app, move |profiles| profiles.save(config)).await
}

#[tauri::command]
pub(crate) async fn switch_translation_profile(
    app: tauri::AppHandle,
    id: String,
) -> Result<Settings, Error> {
    change(app, move |profiles| profiles.select(&id)).await
}

#[tauri::command]
pub(crate) async fn delete_translation_profile(
    app: tauri::AppHandle,
    id: String,
) -> Result<Settings, Error> {
    change(app, move |profiles| profiles.delete(&id)).await
}

#[tauri::command]
pub(crate) async fn list_translation_models(
    state: State<'_, Translations>,
    mut config: Config,
) -> Result<Vec<String>, Error> {
    config.prepare_service(&state.session.lock().unwrap().profiles.active)?;
    api::models(&config).await
}

#[tauri::command]
pub(crate) async fn test_translation_config(
    state: State<'_, Translations>,
    mut config: Config,
) -> Result<(), Error> {
    config.prepare(&state.session.lock().unwrap().profiles.active)?;
    test_connection(config).await
}

async fn test_connection(mut config: Config) -> Result<(), Error> {
    // Use the actual streaming API, but never send a custom prompt, game
    // reading, previous dialogue or glossary to a service being tested.
    config.system_prompt.clear();
    let instructions = Instructions {
        target: "en".into(),
        ..Default::default()
    };
    api::translate(&config, &instructions, &[], "こんにちは。", |_| {})
        .await
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-OVL-11
    #[test]
    fn credentials_are_private_and_scoped_to_the_configured_endpoint() {
        let previous = Config {
            profile_id: "one".into(),
            base_url: "https://example.org/v1".into(),
            api_key: Some("private".into()),
            ..Default::default()
        };
        let mut next = Config {
            profile_id: "one".into(),
            base_url: previous.base_url.clone(),
            model: "local".into(),
            ..Default::default()
        };
        next.prepare(&previous).unwrap();
        let settings = serde_json::to_value(
            Profiles {
                active: next.clone(),
                ..Default::default()
            }
            .settings(0),
        )
        .unwrap();
        assert_eq!(settings["hasKey"], true);
        assert_eq!(settings["target"], "auto");
        assert_eq!(settings["protocol"], "openai");
        assert!(settings.get("apiKey").is_none());
        next.api_key = None;
        next.protocol = Protocol::Claude;
        next.prepare(&previous).unwrap();
        assert!(next.api_key.is_none());
        next.protocol = Protocol::OpenAI;
        next.base_url = "http://127.0.0.1:8080/v1/chat/completions".into();
        next.prepare(&previous).unwrap();
        assert!(next.api_key.is_none());
        assert_eq!(api::endpoint(&next).unwrap().path(), "/v1/chat/completions");
        next.base_url = "http://example.org/v1".into();
        assert!(api::endpoint(&next).is_err());
        next.base_url = "https://example.org/v1?key=private".into();
        assert!(api::endpoint(&next).is_err());
    }

    // spec: HOST-OVL-11
    #[test]
    fn profiles_keep_their_own_keys_even_at_the_same_endpoint() {
        let dir = std::env::temp_dir().join(format!("hitode-profile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, br#"{"baseUrl":"https://api.openai.com/v1","model":"sample","target":"zh-CN","apiKey":"legacy-key"}"#).unwrap();
        let mut profiles = Profiles::load(&path).unwrap();
        assert!(
            !std::fs::read(&path)
                .unwrap()
                .windows(10)
                .any(|s| s == b"legacy-key")
        );
        let legacy = profiles.settings(0);
        assert!(legacy.protocol == Protocol::OpenAI);
        assert_eq!(legacy.target, "zh-CN");
        assert_eq!(legacy.context_turns, 4);
        assert_eq!(legacy.effort, Some(Effort::Low));
        assert_eq!(legacy.max_tokens, None);
        assert!(legacy.system_prompt.is_empty());
        assert_eq!(legacy.profiles[0].name, "sample");

        profiles
            .save(Config {
                base_url: legacy.base_url.clone(),
                model: "other".into(),
                ..Default::default()
            })
            .unwrap();
        let mut second = profiles.active.clone();
        assert!(second.api_key.is_none());
        second.api_key = Some("second-key".into());
        second.profile_name = "  B  ".into();
        second.effort = None;
        second.max_tokens = Some(777);
        profiles.save(second.clone()).unwrap();
        profiles.select(&legacy.profile_id).unwrap();
        assert_eq!(profiles.save(second.clone()), Err("profile"));

        STORE.write(&path, &profiles).unwrap();
        let mut restored = Profiles::load(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
        assert_eq!(restored.active.api_key.as_deref(), Some("legacy-key"));
        let settings = restored.settings(1);
        assert_eq!(settings.profiles.len(), 2);
        let public = serde_json::to_string(&settings).unwrap();
        assert!(!public.contains("legacy-key") && !public.contains("second-key"));
        restored.select(&second.profile_id).unwrap();
        assert_eq!(restored.active.api_key.as_deref(), Some("second-key"));
        assert_eq!(restored.active.profile_name, "B");
        assert_eq!(restored.active.effort, None);
        assert_eq!(restored.active.max_tokens, Some(777));
        restored.delete(&second.profile_id).unwrap();
        assert_eq!(restored.active.profile_id, legacy.profile_id);
        restored.delete(&legacy.profile_id).unwrap();
        assert!(restored.settings(2).profiles.is_empty());
        assert!(restored.active.api_key.is_none());
    }
}
