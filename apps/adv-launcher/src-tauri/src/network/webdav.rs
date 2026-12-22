//! WebDAV as a source of game files. Reads are ranged GET requests; a server
//! may redirect them to where the bytes are, such as a cloud drive's CDN.
use super::{Failure, Listed, Remote};
use adv_shell::network::Version;
use quick_xml::events::Event;
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::header::{CONTENT_RANGE, ETAG, RANGE};
use reqwest::{Method, StatusCode, Url};
use std::io::Read;
use std::time::Duration;

const LISTING_LIMIT: u64 = 32 * 1024 * 1024;
const PROPERTIES: &str = concat!(
    r#"<?xml version="1.0" encoding="utf-8"?><propfind xmlns="DAV:"><prop>"#,
    "<resourcetype/><getcontentlength/><getlastmodified/><getetag/>",
    "</prop></propfind>"
);

pub struct WebDav {
    base: Url,
    username: String,
    password: String,
    client: Client,
}

impl WebDav {
    pub fn new(
        address: &str,
        username: &str,
        password: &str,
        allow_http: bool,
    ) -> Result<Self, Failure> {
        let mut base = crate::sync_cloud::validate_endpoint_url(address, allow_http)
            .map_err(Failure::Denied)?;
        base.set_query(None);
        base.set_fragment(None);
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        // reqwest drops the credentials when a redirect leaves the server. HTTPS
        // stays encrypted unless the player accepted plain HTTP.
        let policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() > 5 {
                attempt.error("too many redirects")
            } else if allow_http || attempt.url().scheme() == "https" {
                attempt.follow()
            } else {
                attempt.error("a redirect left for an unencrypted server")
            }
        });
        let client = Client::builder()
            .redirect(policy)
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("Hitode/", env!("CARGO_PKG_VERSION")));
        #[cfg(target_os = "android")]
        let client = client
            .tls_certs_only(crate::vndb::system_certificates().map_err(Failure::Unreachable)?);
        Ok(Self {
            base,
            username: username.into(),
            password: password.into(),
            client: client
                .build()
                .map_err(|error| Failure::Unreachable(error.to_string()))?,
        })
    }

    fn url(&self, path: &str) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("an http URL")
            .pop_if_empty()
            .extend(path.split('/').filter(|part| !part.is_empty()));
        url
    }

    fn send(&self, request: RequestBuilder) -> Result<Response, Failure> {
        let request = if self.username.is_empty() && self.password.is_empty() {
            request
        } else {
            request.basic_auth(&self.username, Some(&self.password))
        };
        let response = request
            .send()
            .map_err(|error| Failure::Unreachable(error.without_url().to_string()))?;
        match response.status() {
            status if status.is_success() => Ok(response),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                Err(Failure::Denied(response.status().to_string()))
            }
            StatusCode::NOT_FOUND | StatusCode::GONE => Err(Failure::Missing),
            StatusCode::RANGE_NOT_SATISFIABLE => Err(Failure::Changed),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => Err(Failure::Busy),
            status => Err(Failure::Unreachable(status.to_string())),
        }
    }
}

/// A tag without its quotes and weakness, which servers write in a listing
/// differently from a response.
fn opaque(tag: &str) -> &str {
    tag.trim_start_matches("W/").trim_matches('"')
}

impl Remote for WebDav {
    fn list(&self, path: &str) -> Result<Vec<Listed>, Failure> {
        let mut url = self.url(path);
        // Servers redirect a folder without the final slash.
        if !url.path().ends_with('/') {
            url.path_segments_mut().expect("an http URL").push("");
        }
        let method = Method::from_bytes(b"PROPFIND").expect("a method name");
        let response = self.send(
            self.client
                .request(method, url.clone())
                .header("Depth", "1")
                .header("Content-Type", "application/xml; charset=utf-8")
                .body(PROPERTIES),
        )?;
        let mut body = String::new();
        response
            .take(LISTING_LIMIT)
            .read_to_string(&mut body)
            .map_err(|error| Failure::Unreachable(error.to_string()))?;
        parse(&body, &url)
    }

    fn read(
        &self,
        path: &str,
        version: &Version,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), Failure> {
        let end = offset + bytes.len() as u64 - 1;
        let url = self.url(path);
        let mut response = self.send(
            self.client
                .get(url.clone())
                .header(RANGE, format!("bytes={offset}-{end}")),
        )?;
        let header = |name| response.headers().get(name).and_then(|v| v.to_str().ok());
        if response.status() == StatusCode::PARTIAL_CONTENT {
            let range = header(CONTENT_RANGE).unwrap_or_default();
            let (sent, total) = range
                .strip_prefix("bytes ")
                .and_then(|range| range.split_once('/'))
                .ok_or(Failure::Unsupported)?;
            if total != "*" && total.parse() != Ok(version.size) {
                return Err(Failure::Changed);
            }
            if sent != format!("{offset}-{end}") {
                return Err(Failure::Unsupported);
            }
        } else if offset != 0 || bytes.len() as u64 != version.size {
            // The server ignores ranges and would send whole files.
            return Err(Failure::Unsupported);
        }
        // Where a redirect leads, tags follow another scheme.
        if response.url().origin() == url.origin()
            && !version.tag.is_empty()
            && header(ETAG).is_some_and(|tag| opaque(tag) != opaque(&version.tag))
        {
            return Err(Failure::Changed);
        }
        response
            .read_exact(bytes)
            .map_err(|error| Failure::Unreachable(error.to_string()))
    }
}

/// The children in a `207 Multi-Status` answer about `folder`.
fn parse(body: &str, folder: &Url) -> Result<Vec<Listed>, Failure> {
    let bad = |error: quick_xml::Error| Failure::Unreachable(format!("listing: {error}"));
    let mut reader = quick_xml::Reader::from_str(body);
    let mut entries = Vec::new();
    let mut href = String::new();
    let mut version = Version::default();
    let mut directory = false;
    let mut text = String::new();
    loop {
        match reader.read_event().map_err(bad)? {
            Event::Start(tag) | Event::Empty(tag) => {
                match tag.local_name().as_ref() {
                    "response" => {
                        href.clear();
                        version = Version::default();
                        directory = false;
                    }
                    "collection" => directory = true,
                    _ => {}
                }
                text.clear();
            }
            Event::Text(part) => text.push_str(&part),
            Event::CData(part) => text.push_str(&part),
            Event::GeneralRef(name) => match name.resolve_char_ref().map_err(bad)? {
                Some(character) => text.push(character),
                None => text.push_str(
                    quick_xml::escape::resolve_predefined_entity(&name).unwrap_or_default(),
                ),
            },
            Event::End(tag) => match tag.local_name().as_ref() {
                "href" => href = text.trim().to_owned(),
                "getcontentlength" => version.size = text.trim().parse().unwrap_or(0),
                "getlastmodified" => {
                    version.modified = chrono::DateTime::parse_from_rfc2822(text.trim())
                        .ok()
                        .and_then(|time| time.timestamp().try_into().ok())
                        .unwrap_or(0);
                }
                "getetag" => version.tag = text.trim().to_owned(),
                "response" => {
                    if let Some(name) = child(&href, folder) {
                        entries.push(Listed {
                            name,
                            directory,
                            version: if directory {
                                Version::default()
                            } else {
                                std::mem::take(&mut version)
                            },
                        });
                    }
                }
                _ => {}
            },
            Event::Eof => return Ok(entries),
            _ => {}
        }
    }
}

/// The name of the direct child of `folder` that `href` points at.
fn child(href: &str, folder: &Url) -> Option<String> {
    let path = |url: &Url| -> Option<Vec<String>> {
        url.path_segments()?
            .filter(|part| !part.is_empty())
            .map(|part| {
                let name = crate::sync_cloud::percent_decode(part);
                (!name.contains('/')).then_some(name)
            })
            .collect()
    };
    let mut parts = path(&folder.join(href).ok()?)?;
    let name = parts.pop()?;
    (parts == path(folder)?).then_some(name)
}
