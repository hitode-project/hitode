//! Native public client, ephemeral IPv4 loopback redirect and S256 PKCE.
use super::{AppHandle, Result, Secret, request, shared_client};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use reqwest::Url;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use tauri_plugin_opener::OpenerExt;
use zeroize::Zeroizing;

const CLIENT_ID: &str = "17f92d1e0717686d47f0804fee6333be";
const OAUTH: &str = "https://account.nextmoe.com/api/v1/oauth";

pub(super) struct Tokens {
    pub access_token: Secret,
    pub refresh_token: Secret,
    pub expires: Instant,
}

pub(super) fn random() -> Result<String> {
    let mut raw = [0; 32];
    getrandom::fill(&mut raw).map_err(|_| "service")?;
    Ok(B64.encode(raw))
}

pub(super) fn subject(jwt: &str) -> Option<String> {
    let bytes = B64.decode(jwt.split('.').nth(1)?).ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    match &claims["sub"] {
        Value::String(s) if s.len() <= 100 => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn exchange(body: Value) -> Result<Tokens> {
    let builder = shared_client()
        .map_err(|_| "network")?
        .post(format!("{OAUTH}/token"))
        .json(&body);
    let mut data = request(builder, false)?;
    let mut take = |key: &str| match data[key].take() {
        Value::String(s) if !s.is_empty() => Ok(Zeroizing::new(s)),
        _ => Err("service"),
    };
    Ok(Tokens {
        access_token: take("access_token")?,
        refresh_token: take("refresh_token")?,
        expires: Instant::now()
            + Duration::from_secs(data["expires_in"].as_u64().unwrap_or(900).clamp(30, 900) - 30),
    })
}

pub(super) fn refresh(token: &str) -> Result<Tokens> {
    exchange(json!({"grant_type":"refresh_token","client_id":CLIENT_ID,"refresh_token":token}))
        .map_err(|e| if e == "invalid" { "expired" } else { e })
}

fn callback(reader: impl Read, host: &str, state: &str) -> Option<Result<String>> {
    let mut lines = BufReader::new(reader.take(8192)).lines();
    let line = lines.next()?.ok()?;
    let target = line.strip_prefix("GET ")?.strip_suffix(" HTTP/1.1")?;
    let query = target.strip_prefix("/callback?")?;
    let mut valid_host = false;
    loop {
        let header = lines.next()?.ok()?;
        if header.is_empty() {
            break;
        }
        let (key, value) = header.split_once(':')?;
        if key.eq_ignore_ascii_case("host") {
            if valid_host || value.trim() != host {
                return None;
            }
            valid_host = true;
        }
    }
    let mut code = None;
    let mut matched = false;
    let mut denied = false;
    for (k, v) in reqwest::Url::parse(&format!("http://{host}/callback?{query}"))
        .ok()?
        .query_pairs()
    {
        match k.as_ref() {
            "state" if !matched && v == state => matched = true,
            "state" => return None,
            "code" if code.is_none() && !v.is_empty() => code = Some(v.into_owned()),
            "code" => return None,
            "error" => denied = true,
            _ => (),
        }
    }
    (valid_host && matched).then_some(if denied {
        Err("denied")
    } else {
        code.ok_or("invalid")
    })
}

fn listen(listener: TcpListener, host: &str, state: &str, cancel: &AtomicBool) -> Result<String> {
    listener.set_nonblocking(true).map_err(|_| "browser")?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(180) {
        if cancel.load(Ordering::Acquire) {
            return Err("cancelled");
        }
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(80));
                continue;
            }
            Err(_) => return Err("browser"),
        };
        let timeout = Some(Duration::from_secs(2));
        stream.set_nonblocking(false).map_err(|_| "browser")?;
        stream.set_read_timeout(timeout).map_err(|_| "browser")?;
        stream.set_write_timeout(timeout).map_err(|_| "browser")?;
        if let Some(result) = callback(&stream, host, state) {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\nReturn to Hitode to finish signing in. You can close this tab.");
            return result;
        }
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
    }
    Err("timeout")
}

pub(super) fn login(app: &AppHandle, cancel: &AtomicBool) -> Result<Tokens> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|_| "browser")?;
    let host = listener.local_addr().map_err(|_| "browser")?.to_string();
    let redirect = format!("http://{host}/callback");
    let state = random()?;
    let verifier = Zeroizing::new(random()?);
    let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = Url::parse(&format!("{OAUTH}/authorize")).map_err(|_| "browser")?;
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", CLIENT_ID),
        ("redirect_uri", &redirect),
        ("scope", "openid playtime:read playtime:write"),
        ("state", &state),
        ("code_challenge_method", "S256"),
        ("code_challenge", &challenge),
    ]);
    app.opener()
        .open_url(url.as_str(), None::<&str>)
        .map_err(|_| "browser")?;
    let code = listen(listener, &host, &state, cancel)?;
    exchange(
        json!({"grant_type":"authorization_code","client_id":CLIENT_ID,"code":code,
        "redirect_uri":redirect,"code_verifier":verifier.as_str()}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-VNDB-7
    #[test]
    fn only_this_loopback_request_can_finish_login() {
        let parse = |host: &str, query: &str| {
            let http = format!("GET /callback?{query} HTTP/1.1\r\nHost: {host}\r\n\r\n");
            callback(http.as_bytes(), "127.0.0.1:4123", "expected")
        };
        let host = "127.0.0.1:4123";
        assert_eq!(
            parse(host, "code=a%2Bb&state=expected"),
            Some(Ok("a+b".into()))
        );
        assert_eq!(
            parse(host, "error=denied&state=expected"),
            Some(Err("denied"))
        );
        assert_eq!(parse(host, "code=a&state=other"), None);
        assert_eq!(parse(host, "state=expected&state=other&code=a"), None);
        assert_eq!(parse("example.org", "state=expected&code=a"), None);
        assert_eq!(random().unwrap().len(), 43);
    }
}
