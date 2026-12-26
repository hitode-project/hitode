//! User-authorized services. Credentials and HTTP stay in the host. Each
//! provider serializes writes and refresh rotation independently.
mod oauth;
mod records;

use super::{CLIENT, Library, Pace, Source, digits, shared_client, vndb};
use records::{Change, Record};
use reqwest::{
    Method,
    blocking::RequestBuilder,
    header::{AUTHORIZATION, HeaderValue, USER_AGENT},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::Read,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use tauri::{AppHandle, Manager};
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, &'static str>;
type Secret = Zeroizing<String>;

#[derive(Default)]
pub(crate) struct Accounts {
    next: Mutex<Slot>,
    bangumi: Mutex<Slot>,
    vndb: Mutex<Slot>,
    cancel: AtomicBool,
}

#[derive(Default)]
struct Slot {
    loaded: bool,
    saved: Option<Saved>,
    access: Option<(Secret, Instant)>,
    persistent: bool,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    account: Account,
    // Only the refresh token for NextMoe. Access tokens stay in memory.
    token: Secret,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Account {
    name: String,
    id: String,
    revision: String,
    #[serde(skip_deserializing)]
    persistent: bool,
}

#[cfg(not(windows))]
fn store(source: Source) -> crate::credentials::CredentialStore {
    crate::credentials::CredentialStore(match source {
        Source::Nextmoe => "play.nextmoe",
        Source::Bangumi => "play.bangumi",
        Source::Vndb => "play.vndb",
    })
}

#[cfg(not(windows))]
fn path(app: &AppHandle, source: Source) -> Result<std::path::PathBuf> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|_| "storage")?
        .join("play-accounts")
        .join(format!("{}.bin", source.key())))
}

fn forget(_app: &AppHandle, _source: Source) -> Result<()> {
    #[cfg(not(windows))]
    if let Err(e) = std::fs::remove_file(path(_app, _source)?)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err("storage");
    }
    Ok(())
}

impl Slot {
    fn load(&mut self, _app: &AppHandle, _source: Source) -> Result<()> {
        if !self.loaded {
            #[cfg(not(windows))]
            {
                let saved = store(_source)
                    .read_protected::<Saved>(&path(_app, _source)?)
                    .map_err(|_| "storage")?;
                self.persistent = saved.is_some();
                self.saved = saved;
            }
            self.loaded = true;
        }
        Ok(())
    }

    fn save(&mut self, _app: &AppHandle, _source: Source, saved: Saved) -> Result<()> {
        #[cfg(not(windows))]
        {
            let protected = store(_source)
                .save_protected(&path(_app, _source)?, &saved)
                .is_ok();
            if !protected && self.persistent {
                forget(_app, _source)?;
            }
            self.persistent = protected;
        }
        self.saved = Some(saved);
        Ok(())
    }

    fn public(&self) -> Option<Account> {
        self.saved.as_ref().map(|s| Account {
            persistent: self.persistent,
            ..s.account.clone()
        })
    }

    fn session(&mut self, app: &AppHandle, source: Source, revision: &str) -> Result<Session> {
        let saved = self
            .saved
            .as_ref()
            .filter(|s| s.account.revision == revision)
            .ok_or("changed")?;
        let id = saved.account.id.clone();
        if source != Source::Nextmoe {
            return Ok(Session {
                source,
                id,
                token: saved.token.clone(),
            });
        }
        if let Some((token, expires)) = &self.access
            && *expires > Instant::now()
        {
            return Ok(Session {
                source,
                id,
                token: token.clone(),
            });
        }
        let fresh = oauth::refresh(&saved.token)?;
        let account = saved.account.clone();
        self.save(
            app,
            source,
            Saved {
                account,
                token: fresh.refresh_token,
            },
        )?;
        self.access = Some((fresh.access_token.clone(), fresh.expires));
        Ok(Session {
            source,
            id,
            token: fresh.access_token,
        })
    }
}

struct Session {
    source: Source,
    id: String,
    token: Secret,
}

fn request(builder: RequestBuilder, missing_ok: bool) -> Result<Value> {
    let response = builder
        .header(USER_AGENT, CLIENT)
        .send()
        .map_err(|_| "network")?;
    match response.status().as_u16() {
        204 => return Ok(Value::Null),
        200 | 201 => (),
        401 => return Err("expired"),
        403 => return Err("denied"),
        404 if missing_ok => return Ok(Value::Null),
        400 | 422 => return Err("invalid"),
        409 => return Err("conflict"),
        429 => return Err("limited"),
        _ => return Err("service"),
    }
    serde_json::from_reader(response.take(512 * 1024)).map_err(|_| "service")
}

const BANGUMI_API: &str = "https://api.bgm.tv/v0";
static BANGUMI: Pace = Pace::new(1000);

fn authorization(scheme: &str, token: &str) -> Result<HeaderValue> {
    let raw = Zeroizing::new(format!("{scheme} {token}"));
    let mut header = HeaderValue::from_str(&raw).map_err(|_| "invalid")?;
    header.set_sensitive(true);
    Ok(header)
}

/// Catalog calls can use a bound account even when no play page is mounted.
/// Only fixed Bangumi API routes are eligible. Media always stays anonymous.
#[derive(Clone, Copy, Default)]
pub(super) struct Catalog<'a>(pub Option<&'a AppHandle>);

impl Catalog<'_> {
    pub(super) fn bangumi(
        self,
        method: Method,
        path: &str,
    ) -> std::result::Result<RequestBuilder, String> {
        BANGUMI.wait();
        let builder = shared_client()?
            .request(method, format!("{BANGUMI_API}/{path}"))
            .header(USER_AGENT, CLIENT);
        let Some(app) = self.0 else {
            return Ok(builder);
        };
        let accounts = app.state::<Accounts>();
        let mut slot = accounts.bangumi.lock().map_err(|_| "Bangumi unavailable")?;
        slot.load(app, Source::Bangumi)
            .map_err(|_| "Cannot unlock Bangumi credentials")?;
        match slot.saved.as_ref() {
            Some(saved) => {
                Ok(builder.header(AUTHORIZATION, authorization("Bearer", &saved.token)?))
            }
            None => Ok(builder),
        }
    }
}

impl Session {
    fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        static NEXT: Pace = Pace::new(500);
        let (base, scheme, pace) = match self.source {
            Source::Nextmoe => ("https://api.nextmoe.dev/v2/me", "Bearer", &NEXT),
            Source::Bangumi => (BANGUMI_API, "Bearer", &BANGUMI),
            Source::Vndb => ("https://api.vndb.org/kana", "token", &vndb::KANA_PACE),
        };
        let header = authorization(scheme, &self.token)?;
        let missing_ok =
            self.source == Source::Bangumi && method == Method::GET && path.starts_with("/users/");
        let mut builder = shared_client()
            .map_err(|_| "network")?
            .request(method, format!("{base}{path}"))
            .header(AUTHORIZATION, header);
        if let Some(data) = body {
            builder = builder.json(data);
        }
        pace.wait();
        request(builder, missing_ok)
    }

    fn identity(&self) -> Result<(String, String)> {
        let data = self.call(
            Method::GET,
            match self.source {
                Source::Nextmoe => "/privacy",
                Source::Bangumi => "/me",
                Source::Vndb => "/authinfo",
            },
            None,
        )?;
        if self.source == Source::Nextmoe {
            // Only display the subject after the API has accepted this token.
            let id = oauth::subject(&self.token).unwrap_or_default();
            return Ok((id.clone(), format!("NextMoe {id}")));
        }
        let username = data["username"].as_str().ok_or("service")?;
        let id = if self.source == Source::Vndb {
            let permissions = data["permissions"].as_array().ok_or("denied")?;
            if !["listread", "listwrite"]
                .iter()
                .all(|p| permissions.iter().any(|v| v == p))
            {
                return Err("denied");
            }
            data["id"].as_str().ok_or("service")?
        } else {
            username
        };
        if id.is_empty()
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        {
            return Err("service");
        }
        Ok((id.into(), username.into()))
    }
}

async fn with_slot<T: Send + 'static>(
    app: AppHandle,
    source: Source,
    action: impl FnOnce(&AppHandle, &mut Slot) -> Result<T> + Send + 'static,
) -> Result<T> {
    tauri::async_runtime::spawn_blocking(move || {
        let accounts = app.state::<Accounts>();
        let mut slot = match source {
            Source::Nextmoe => &accounts.next,
            Source::Bangumi => &accounts.bangumi,
            Source::Vndb => &accounts.vndb,
        }
        .lock()
        .map_err(|_| "service")?;
        action(&app, &mut slot)
    })
    .await
    .map_err(|_| "service")?
}

#[tauri::command]
pub(crate) async fn play_account(app: AppHandle, source: Source) -> Result<Option<Account>> {
    with_slot(app, source, move |app, slot| {
        slot.load(app, source)?;
        Ok(slot.public())
    })
    .await
}

#[tauri::command]
pub(crate) async fn play_disconnect(app: AppHandle, source: Source) -> Result<()> {
    with_slot(app, source, move |app, slot| {
        forget(app, source)?;
        *slot = Slot::default();
        Ok(())
    })
    .await
}

#[tauri::command]
pub(crate) fn play_cancel_login(accounts: tauri::State<'_, Accounts>) {
    accounts.cancel.store(true, Ordering::Release);
}

#[tauri::command]
pub(crate) async fn play_connect(
    app: AppHandle,
    source: Source,
    token: Option<String>,
) -> Result<Account> {
    let input = Zeroizing::new(token.unwrap_or_default());
    with_slot(app, source, move |app, slot| {
        slot.load(app, source)?;
        let (secret, access) = if source == Source::Nextmoe {
            let accounts = app.state::<Accounts>();
            accounts.cancel.store(false, Ordering::Release);
            let tokens = oauth::login(app, &accounts.cancel)?;
            (
                tokens.refresh_token,
                Some((tokens.access_token, tokens.expires)),
            )
        } else {
            let value = input.trim();
            if value.is_empty()
                || value.len() > 8192
                || !value.bytes().all(|b| b.is_ascii_graphic())
            {
                return Err("invalid");
            }
            (Zeroizing::new(value.to_owned()), None)
        };
        let session = Session {
            source,
            id: String::new(),
            token: access.as_ref().map(|a| &a.0).unwrap_or(&secret).clone(),
        };
        let (id, name) = session.identity()?;
        if source == Source::Nextmoe && app.state::<Accounts>().cancel.load(Ordering::Acquire) {
            return Err("cancelled");
        }
        let account = Account {
            id,
            name,
            revision: oauth::random()?,
            persistent: false,
        };
        slot.save(
            app,
            source,
            Saved {
                account,
                token: secret,
            },
        )?;
        slot.access = access;
        slot.public().ok_or("storage")
    })
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Target {
    source: Source,
    revision: String,
    game_id: String,
    work: String,
}

impl Target {
    // Never trust a path or playtime supplied by the webview.
    fn check(&self, app: &AppHandle) -> Result<Option<u64>> {
        let lib = app.state::<Mutex<Library>>();
        let lib = lib.lock().map_err(|_| "service")?;
        let game = &lib.games[lib.game(&self.game_id).map_err(|_| "changed")?];
        let matches = if self.source == Source::Vndb {
            self.work.strip_prefix('v').is_some_and(digits)
                && game.vndb.as_ref().is_some_and(|vn| vn.id == self.work)
        } else {
            digits(&self.work)
                && game
                    .works
                    .iter()
                    .any(|w| w.source == self.source && w.id == self.work)
        };
        if !matches {
            return Err("changed");
        }
        Ok((lib.track_play_time && game.setup.is_none())
            .then_some(game.play_seconds.saturating_add(30) / 60))
    }
}

async fn sync(
    app: AppHandle,
    target: Target,
    action: impl FnOnce(&AppHandle, &Target, &Session) -> Result<Record> + Send + 'static,
) -> Result<Record> {
    with_slot(app, target.source, move |app, slot| {
        target.check(app)?;
        slot.load(app, target.source)?;
        let session = slot.session(app, target.source, &target.revision)?;
        let result = action(app, &target, &session);
        if matches!(result, Err("expired")) {
            slot.access = None;
        }
        result
    })
    .await
}

#[tauri::command]
pub(crate) async fn play_read(app: AppHandle, target: Target) -> Result<Record> {
    sync(app, target, |_, target, session| session.read(&target.work)).await
}

#[tauri::command]
pub(crate) async fn play_send(
    app: AppHandle,
    target: Target,
    expected: Record,
    change: Change,
) -> Result<Record> {
    sync(app, target, move |app, target, session| {
        let current = session.read(&target.work)?;
        if expected != current {
            return Err("conflict");
        }
        let minutes = target.check(app)?;
        session.write(&target.work, &current, change, minutes)?;
        session.read(&target.work).map_err(|_| "unconfirmed")
    })
    .await
}

#[tauri::command]
pub(crate) async fn play_minutes(app: AppHandle, target: Target) -> Result<()> {
    if target.source != Source::Nextmoe {
        return Err("invalid");
    }
    sync(app, target, |app, target, session| {
        let current = session.read(&target.work)?;
        session.write(&target.work, &current, Change::Minutes, target.check(app)?)?;
        Ok(current)
    })
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-VNDB-7
    #[test]
    fn credentials_are_never_part_of_the_webview_account_or_diagnostic_headers() {
        let value = "sample-personal-token";
        let header = authorization("Bearer", value).unwrap();
        assert!(header.is_sensitive());
        assert!(!format!("{header:?}").contains(value));
        assert!(authorization("token", "one\r\ntwo").is_err());
        let slot = Slot {
            saved: Some(Saved {
                account: Account {
                    name: "sample".into(),
                    id: "u1".into(),
                    revision: "revision".into(),
                    persistent: false,
                },
                token: Zeroizing::new(value.into()),
            }),
            ..Slot::default()
        };
        let public = serde_json::to_value(slot.public()).unwrap();
        assert_eq!(
            public,
            serde_json::json!({
                "name":"sample", "id":"u1", "revision":"revision", "persistent":false
            })
        );
    }

    // spec: HOST-VNDB-7
    #[test]
    fn a_catalog_request_without_an_account_is_anonymous_and_bound_to_the_api() {
        let request = Catalog::default()
            .bangumi(Method::GET, "subjects/42")
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.url().as_str(), "https://api.bgm.tv/v0/subjects/42");
        assert!(!request.headers().contains_key(AUTHORIZATION));
    }
}
