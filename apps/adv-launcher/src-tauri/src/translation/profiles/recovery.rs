//! Explicit recovery is separate from settings and game requests. The
//! authenticated operation is bound to the revision the user was looking at.
use super::{Config, Error, Profiles, Settings, Translations, change};
use crate::credentials::{access, transfer};
use serde::Deserialize;
use tauri::{AppHandle, Manager, async_runtime};
use zeroize::Zeroizing;

const PREFIX: &str = "hitode-translation://v1#";
const MAX_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum Action {
    Reveal,
    Copy,
    Export { password: String },
}

impl Action {
    fn reason(&self, language: &str) -> &'static str {
        match (self, language) {
            (Self::Export { .. }, "zh") => "加密导出全部翻译提供方及密钥",
            (Self::Export { .. }, "ja") => "すべての翻訳サービスとキーを暗号化して書き出す",
            (Self::Export { .. }, _) => "Export all translation providers and their API keys",
            (Self::Copy, "zh") => "复制已保存的翻译 API 密钥",
            (Self::Copy, "ja") => "保存した翻訳 API キーをコピー",
            (Self::Copy, _) => "Copy the saved translation API key",
            (Self::Reveal, "zh") => "查看已保存的翻译 API 密钥",
            (Self::Reveal, "ja") => "保存した翻訳 API キーを表示",
            (Self::Reveal, _) => "Show the saved translation API key",
        }
    }
}

#[tauri::command]
pub(crate) async fn access_translation_credentials(
    app: AppHandle,
    revision: u64,
    id: String,
    language: String,
    action: Action,
) -> Result<Option<String>, Error> {
    if !access::authorize(&app, action.reason(&language)).await {
        return Err("verification");
    }
    let profiles = {
        let state = app.state::<Translations>();
        let session = state.session.lock().unwrap();
        if id.is_empty() || session.revision != revision || session.profiles.active.profile_id != id
        {
            return Err("profile");
        }
        session.profiles.clone()
    };
    if let Action::Export { password } = action {
        let password = Zeroizing::new(password);
        return async_runtime::spawn_blocking(move || export(&profiles, &password).map(Some))
            .await
            .map_err(|_| "storage")?;
    }
    let key = profiles.active.api_key.as_deref().ok_or("profile")?;
    if matches!(action, Action::Copy) {
        return access::copy(&app, key)
            .await
            .then_some(None)
            .ok_or("clipboard");
    }
    Ok(Some(key.to_owned()))
}

fn export(profiles: &Profiles, password: &str) -> Result<String, Error> {
    let entries = std::iter::once(&profiles.active)
        .chain(&profiles.others)
        .collect::<Vec<_>>();
    let plain = Zeroizing::new(serde_json::to_vec(&entries).map_err(|_| "transfer")?);
    let data = transfer::seal(password, PREFIX.as_bytes(), &plain).map_err(|_| "transfer")?;
    if data.len() + PREFIX.len() > MAX_BYTES {
        return Err("transferSize");
    }
    Ok(format!("{PREFIX}{data}"))
}

fn decode(input: &str, password: &str) -> Result<Vec<Config>, Error> {
    let input = input.trim();
    if input.len() > MAX_BYTES {
        return Err("transferSize");
    }
    let data = input.strip_prefix(PREFIX).ok_or("transfer")?;
    let plain =
        Zeroizing::new(transfer::open(password, PREFIX.as_bytes(), data).map_err(|_| "transfer")?);
    let entries: Vec<Config> = serde_json::from_slice(&plain).map_err(|_| "transfer")?;
    if entries.is_empty() {
        return Err("transfer");
    }
    Ok(entries)
}

fn append(profiles: &mut Profiles, entries: Vec<Config>) -> Result<(), Error> {
    let current = profiles.active.profile_id.clone();
    for mut config in entries.into_iter().rev() {
        // Never let a portable identifier overwrite or inherit a local key.
        config.profile_id.clear();
        profiles.save(config)?;
        // Consent to send over cleartext is device-local.
        profiles.active.allow_lan_http = false;
    }
    if !current.is_empty() {
        profiles.select(&current)?;
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn import_translation_profiles(
    app: AppHandle,
    bundle: String,
    password: String,
) -> Result<Settings, Error> {
    let password = Zeroizing::new(password);
    let entries = async_runtime::spawn_blocking(move || decode(&bundle, &password))
        .await
        .map_err(|_| "storage")??;
    change(app, move |profiles| append(profiles, entries)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-OVL-11
    #[test]
    fn encrypted_import_keeps_the_local_profile_and_never_inherits_its_key() {
        let mut source = Profiles::default();
        let profile = |name: &str, key: Option<&str>| Config {
            profile_name: name.into(),
            base_url: "https://example.org/v1".into(),
            model: "sample".into(),
            api_key: key.map(String::from),
            ..Default::default()
        };
        source.save(profile("one", Some("remote-key"))).unwrap();
        source.save(profile("two", None)).unwrap();
        assert!(export(&source, "   ").is_err());
        let bundle = export(&source, "test passphrase").unwrap();
        assert!(!bundle.contains("remote-key"));
        assert!(decode(&bundle, "wrong").is_err());
        let entries = decode(&bundle, "test passphrase").unwrap();
        let mut empty = Profiles::default();
        append(&mut empty, entries.clone()).unwrap();
        assert_eq!(empty.active.profile_name, "two");
        assert_ne!(empty.active.profile_id, source.active.profile_id);
        let mut local = Profiles::default();
        local.save(profile("local", Some("local-key"))).unwrap();
        let id = local.active.profile_id.clone();
        append(&mut local, entries).unwrap();
        assert_eq!(local.active.profile_id, id);
        assert_eq!(local.active.api_key.as_deref(), Some("local-key"));
        assert_eq!(local.others.len(), 2);
        for config in local.others {
            match config.profile_name.as_str() {
                "one" => assert_eq!(config.api_key.as_deref(), Some("remote-key")),
                "two" => assert!(config.api_key.is_none()),
                _ => panic!("unexpected profile"),
            }
        }
    }
}
