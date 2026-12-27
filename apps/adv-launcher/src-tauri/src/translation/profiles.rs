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
    #[serde(default)]
    pub(super) allow_lan_http: bool,
    #[serde(default)]
    pub(super) skip_usage: bool,
    #[serde(default)]
    pub(super) activation_id: String,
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
            allow_lan_http: false,
            skip_usage: false,
            activation_id: String::new(),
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
    allow_lan_http: bool,
    activation_id: String,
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
        self.skip_usage = previous.skip_usage
            && !self.profile_id.is_empty()
            && self.protocol == previous.protocol
            && self.model == previous.model
            && self.base_url == previous.base_url;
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
            allow_lan_http: active.allow_lan_http,
            activation_id: if active.activation_id.is_empty() {
                active.profile_id.clone()
            } else {
                active.activation_id.clone()
            },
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
        // The player agreed to send dialogue over this connection. Settings
        // such as the name, prompt or limits keep that consent.
        let previous = &self.active;
        config.activation_id = if !config.profile_id.is_empty()
            && config.protocol == previous.protocol
            && config.base_url == previous.base_url
            && config.model == previous.model
            && config.api_key == previous.api_key
        {
            previous.activation_id.clone()
        } else {
            let mut nonce = [0; 16];
            getrandom::fill(&mut nonce).map_err(|_| "storage")?;
            format!("{:032x}", u128::from_le_bytes(nonce))
        };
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

    // Learning a provider capability must not cancel the successful stream.
    pub(super) fn remember_options(&self, revision: u64, effort: bool, usage: bool) {
        let mut session = self.session.lock().unwrap();
        if session.revision != revision {
            return;
        }
        let profiles = std::sync::Arc::make_mut(&mut session.profiles);
        if effort {
            profiles.active.effort = None;
        }
        profiles.active.skip_usage |= usage;
        if let Ok(protection) = STORE.write(&self.path, profiles) {
            profiles.protection = Some(protection);
        }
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
) -> Result<bool, Error> {
    let revision = {
        let session = state.session.lock().unwrap();
        let active = &session.profiles.active;
        config.prepare(active)?;
        (!config.profile_id.is_empty()
            && config.model == active.model
            && config.base_url == active.base_url
            && config.protocol == active.protocol
            && config.effort == active.effort
            && config.api_key == active.api_key)
            .then_some(session.revision)
    };
    let (effort, usage) = test_connection(config).await?;
    if (effort || usage)
        && let Some(revision) = revision
    {
        state.remember_options(revision, effort, usage);
    }
    Ok(effort)
}

async fn test_connection(mut config: Config) -> Result<(bool, bool), Error> {
    // Use the actual streaming API, but never send a custom prompt, game
    // reading, previous dialogue or glossary to a service being tested.
    config.system_prompt.clear();
    let instructions = Instructions {
        target: "en".into(),
        ..Default::default()
    };
    let mut call = api::Call::default();
    api::translate(
        &config,
        &instructions,
        &[],
        None,
        "こんにちは。",
        &mut call,
        |_| {},
    )
    .await?;
    Ok((call.omitted_effort, call.omitted_usage))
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
    fn learned_options_survive_restart_without_extending_consent_to_an_edited_profile() {
        let dir = std::env::temp_dir().join(format!("hitode-learned-{}", std::process::id()));
        let service = Translations::new(&dir);
        let saved = service
            .update(|profiles| {
                profiles.save(Config {
                    base_url: "https://example.org/v1".into(),
                    model: "mock".into(),
                    ..Default::default()
                })
            })
            .unwrap();
        service.remember_options(saved.revision, true, true);
        let restored = Profiles::load(&service.path).unwrap();
        assert!(restored.active.effort.is_none() && restored.active.skip_usage);
        assert_eq!(restored.active.activation_id, saved.activation_id);
        let mut next = restored.active;
        next.profile_name = "renamed".into();
        next.max_tokens = Some(2048);
        let renamed = service
            .update(|profiles| profiles.save(next.clone()))
            .unwrap();
        assert_eq!(renamed.activation_id, saved.activation_id);
        next.api_key = Some("replaced".into());
        let rekeyed = service
            .update(|profiles| profiles.save(next.clone()))
            .unwrap();
        assert_ne!(rekeyed.activation_id, saved.activation_id);
        next.model = "other".into();
        next.effort = Some(Effort::Low);
        let changed = service.update(|profiles| profiles.save(next)).unwrap();
        service.remember_options(saved.revision, true, false);
        assert_ne!(changed.activation_id, rekeyed.activation_id);
        assert_eq!(
            Profiles::load(&service.path).unwrap().active.effort,
            Some(Effort::Low)
        );
        std::fs::remove_dir_all(dir).unwrap();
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
