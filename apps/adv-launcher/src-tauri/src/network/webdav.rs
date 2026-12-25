//! WebDAV as a source of game files. Reads are ranged GET requests; a server
//! may redirect them to where the bytes are, such as a cloud drive's CDN. A
//! request that writes stays on the server that the player entered.
use super::{Failure, Listed, Remote};
use adv_shell::network::Version;
use quick_xml::events::Event;
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::header::{CONTENT_RANGE, ETAG, IF_NONE_MATCH, LAST_MODIFIED, RANGE};
use reqwest::{Method, StatusCode, Url};
use std::io::Read;
use std::time::Duration;

/// An upload of the largest save on a slow connection.
const UPLOAD: Duration = Duration::from_secs(300);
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
    /// Follows no redirect.
    writer: Client,
}

/// Whether a redirect to `url` keeps the encryption that the player expects.
pub(super) fn may_follow(url: &Url, allow_http: bool) -> bool {
    allow_http || url.scheme() == "https"
}

impl WebDav {
    pub fn new(
        address: &str,
        username: &str,
        password: &str,
        allow_http: bool,
    ) -> Result<Self, Failure> {
        let mut base =
            crate::credentials::validate_endpoint_url(address, true).map_err(Failure::Address)?;
        if base.scheme() == "http" && !allow_http {
            return Err(Failure::Insecure);
        }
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
            } else if may_follow(attempt.url(), allow_http) {
                attempt.follow()
            } else {
                attempt.error("a redirect left for an unencrypted server")
            }
        });
        let client = |policy| {
            let client = Client::builder()
                .redirect(policy)
                .connect_timeout(Duration::from_secs(8))
                .timeout(Duration::from_secs(60))
                .user_agent(concat!("Hitode/", env!("CARGO_PKG_VERSION")));
            #[cfg(target_os = "android")]
            let client = client.tls_certs_only(
                crate::metadata::system_certificates().map_err(Failure::Unreachable)?,
            );
            client
                .build()
                .map_err(|error| Failure::Unreachable(error.to_string()))
        };
        Ok(Self {
            base,
            username: username.into(),
            password: password.into(),
            client: client(policy)?,
            writer: client(reqwest::redirect::Policy::none())?,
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

    /// What the server says about `url`, and about its children with `depth` 1.
    fn properties(&self, url: Url, depth: &str) -> Result<Answer, Failure> {
        let method = Method::from_bytes(b"PROPFIND").expect("a method name");
        let response = self.send(
            self.client
                .request(method, url.clone())
                .header("Depth", depth)
                .header("Content-Type", "application/xml; charset=utf-8")
                .body(PROPERTIES),
        )?;
        // A login page answers 200.
        if response.status() != StatusCode::MULTI_STATUS {
            return Err(Failure::Unreachable(response.status().to_string()));
        }
        parse(&text(response)?, &url)
    }

    fn method(&self, name: &str, url: Url) -> RequestBuilder {
        let method = Method::from_bytes(name.as_bytes()).expect("a method name");
        self.writer.request(method, url)
    }

    /// Sends a request that writes. A server without that method is read-only.
    fn change(&self, request: RequestBuilder) -> Result<(), Failure> {
        let response = match self.send(request) {
            Err(Failure::Refused(status)) => {
                return Err(match status {
                    StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED => {
                        Failure::Denied("the server takes no files".into())
                    }
                    StatusCode::LOCKED => Failure::InUse,
                    StatusCode::PRECONDITION_FAILED => Failure::Changed,
                    status if status.is_redirection() => {
                        Failure::Denied("the server sends files elsewhere".into())
                    }
                    status => Failure::Refused(status),
                });
            }
            response => response?,
        };
        // This success lists what failed.
        if response.status() == StatusCode::MULTI_STATUS {
            return Err(if text(response)?.contains(" 423 ") {
                Failure::InUse
            } else {
                Failure::Refused(StatusCode::MULTI_STATUS)
            });
        }
        Ok(())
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
            status => Err(Failure::Refused(status)),
        }
    }
}

fn text(response: Response) -> Result<String, Failure> {
    let mut body = String::new();
    response
        .take(LISTING_LIMIT)
        .read_to_string(&mut body)
        .map_err(|error| Failure::Unreachable(error.to_string()))?;
    Ok(body)
}

/// A tag without its quotes and weakness, which servers write in a listing
/// differently from a response.
fn opaque(tag: &str) -> &str {
    tag.trim_start_matches("W/").trim_matches('"')
}

impl Remote for WebDav {
    fn list(&self, path: &str) -> Result<Vec<Listed>, Failure> {
        // Servers redirect a folder without the final slash.
        let url = folder(self.url(path));
        Ok(self.properties(url, "1")?.children)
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
            // An unknown size would hide that the file grew.
            if total == "*" {
                return Err(Failure::Unsupported);
            }
            if total.parse() != Ok(version.size) {
                return Err(Failure::Changed);
            }
            if sent != format!("{offset}-{end}") {
                return Err(Failure::Unsupported);
            }
        } else if offset != 0 || bytes.len() as u64 != version.size {
            // The server ignores ranges and would send whole files.
            return Err(Failure::Unsupported);
        }
        // Where a redirect leads, tags and times follow another scheme.
        if response.url().origin() == url.origin() {
            let changed = match header(ETAG).filter(|_| !version.tag.is_empty()) {
                Some(tag) => opaque(tag) != opaque(&version.tag),
                None => header(LAST_MODIFIED)
                    .filter(|_| version.modified != 0)
                    .is_some_and(|time| seconds(time) != version.modified),
            };
            if changed {
                return Err(Failure::Changed);
            }
        }
        let broken = |error: std::io::Error| Failure::Unreachable(error.to_string());
        response.read_exact(bytes).map_err(broken)?;
        // The whole file ends here, or it grew.
        if response.status() != StatusCode::PARTIAL_CONTENT
            && response.read(&mut [0]).map_err(broken)? != 0
        {
            return Err(Failure::Changed);
        }
        Ok(())
    }

    fn version(&self, path: &str) -> Result<Option<Version>, Failure> {
        match self.properties(self.url(path), "0") {
            Err(Failure::Missing) => Ok(None),
            Ok(Answer { itself, .. }) if itself.directory => Err(Failure::Changed),
            Ok(Answer { itself, .. }) if itself.unsized_file => Err(Failure::Unsupported),
            answer => Ok(Some(answer?.itself.version)),
        }
    }

    fn create(&self, path: &str, bytes: &[u8]) -> Result<(), Failure> {
        let request = self.method("PUT", self.url(path)).timeout(UPLOAD);
        self.change(request.header(IF_NONE_MATCH, "*").body(bytes.to_vec()))
    }

    fn rename(&self, from: &str, to: &str, replace: bool) -> Result<(), Failure> {
        self.change(
            self.method("MOVE", self.url(from))
                .header("Destination", self.url(to).as_str())
                .header("Overwrite", if replace { "T" } else { "F" }),
        )
    }

    fn delete(&self, path: &str) -> Result<(), Failure> {
        self.change(self.method("DELETE", self.url(path)))
    }

    fn create_folder(&self, path: &str) -> Result<(), Failure> {
        // Some servers redirect a folder without the final slash.
        self.change(self.method("MKCOL", folder(self.url(path))))
    }
}

/// `url` with a final slash.
fn folder(mut url: Url) -> Url {
    if !url.path().ends_with('/') {
        url.path_segments_mut().expect("an http URL").push("");
    }
    url
}

/// An HTTP date in seconds since 1970, or 0.
fn seconds(date: &str) -> u64 {
    chrono::DateTime::parse_from_rfc2822(date.trim())
        .ok()
        .and_then(|time| time.timestamp().try_into().ok())
        .unwrap_or(0)
}

struct Answer {
    itself: Listed,
    children: Vec<Listed>,
}

/// The `207 Multi-Status` answer about `asked`. One that is cut short or about
/// something else is none.
fn parse(body: &str, asked: &Url) -> Result<Answer, Failure> {
    let bad = |error: quick_xml::Error| Failure::Unreachable(format!("listing: {error}"));
    let mut reader = quick_xml::Reader::from_str(body);
    let mut children = Vec::new();
    let mut href = String::new();
    let mut version = Version::default();
    let mut directory = false;
    let mut size = None;
    let (mut itself, mut whole) = (None, false);
    let mut text = String::new();
    loop {
        match reader.read_event().map_err(bad)? {
            Event::Start(tag) | Event::Empty(tag) => {
                match tag.local_name().as_ref() {
                    "response" => {
                        href.clear();
                        version = Version::default();
                        directory = false;
                        size = None;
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
                "getcontentlength" => size = text.trim().parse().ok(),
                "getlastmodified" => {
                    version.modified = seconds(&text);
                }
                "getetag" => version.tag = text.trim().to_owned(),
                "response" => {
                    let Some(parts) = asked.join(&href).ok().and_then(|url| parts(&url)) else {
                        continue;
                    };
                    let itself_named = Some(&parts) == self::parts(asked).as_ref();
                    let name = if itself_named {
                        String::new()
                    } else if let Some(name) = child(parts, asked) {
                        name
                    } else {
                        continue;
                    };
                    version.size = size.unwrap_or(0);
                    let entry = Listed {
                        name,
                        directory,
                        version: if directory {
                            Version::default()
                        } else {
                            std::mem::take(&mut version)
                        },
                        unsized_file: !directory && size.is_none(),
                    };
                    if itself_named {
                        itself = Some(entry);
                    } else {
                        children.push(entry);
                    }
                }
                "multistatus" => whole = true,
                _ => {}
            },
            Event::Eof => {
                return match itself {
                    Some(itself) if whole => Ok(Answer { itself, children }),
                    _ => Err(Failure::Unreachable(
                        "the listing is incomplete or about another folder".into(),
                    )),
                };
            }
            _ => {}
        }
    }
}

/// The names along a URL's path.
fn parts(url: &Url) -> Option<Vec<String>> {
    url.path_segments()?
        .filter(|part| !part.is_empty())
        .map(|part| {
            let name = crate::sync_cloud::percent_decode(part);
            (!name.contains('/')).then_some(name)
        })
        .collect()
}

/// The last of `path` when the rest of it is `folder`.
fn child(mut path: Vec<String>, folder: &Url) -> Option<String> {
    let name = path.pop()?;
    (path == parts(folder)?).then_some(name)
}
