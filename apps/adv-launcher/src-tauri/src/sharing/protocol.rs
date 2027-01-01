//! Read-only requests inside the paired LAN session. Bytes travel in its binary tail.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Access {
    Browse,
    Play,
    Download,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Readiness {
    pub machine: String,
    pub codepage: u32,
    pub opengl: bool,
    pub disc: bool,
    pub registry: bool,
}

impl Readiness {
    /// An OpenGL import, a disc or a registry file only warrants a warning.
    pub(crate) fn supported(&self) -> bool {
        crate::library::translated(&self.machine) && matches!(self.codepage, 932 | 936 | 950)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Game {
    pub share: String,
    pub title: String,
    pub exe: String,
    pub codepage: u32,
    pub work_key: Option<String>,
    pub edition: String,
    pub access: Access,
    pub available: bool,
    pub offered: bool,
    pub cover: bool,
    pub readiness: Readiness,
    #[serde(default)]
    pub nsfw: bool,
    #[serde(default)]
    pub works: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct File {
    pub path: String,
    pub directory: bool,
    pub size: u64,
    pub modified: u64,
    pub tag: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Range {
    pub tag: String,
    pub offset: u64,
    pub length: u32,
}
pub(crate) const PAGE: usize = 32;
pub(crate) const MAX_READ: usize = 1024 * 1024;
pub(crate) const MAX_RANGES: usize = 128;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub(crate) enum Request {
    Catalog {
        cursor: u32,
    },
    Manifest {
        share: String,
        edition: String,
        cursor: u32,
        offline: bool,
    },
    Read {
        share: String,
        edition: String,
        ranges: Vec<Range>,
        offline: bool,
    },
    Cover {
        share: String,
    },
    Accept {
        share: String,
        edition: String,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "camelCase")]
pub(crate) enum Response {
    Catalog { games: Vec<Game>, next: Option<u32> },
    Manifest { files: Vec<File>, next: Option<u32> },
    Bytes,
    Accepted,
}

impl Request {
    pub(crate) fn valid(&self) -> bool {
        let id = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        };
        match self {
            Self::Catalog { cursor } => *cursor <= 200_000,
            Self::Cover { share } => id(share),
            Self::Accept { share, edition } => id(share) && id(edition),
            Self::Manifest {
                share,
                edition,
                cursor,
                ..
            } => id(share) && id(edition) && *cursor <= 200_000,
            Self::Read {
                share,
                edition,
                ranges,
                ..
            } => {
                id(share)
                    && id(edition)
                    && !ranges.is_empty()
                    && ranges.len() <= MAX_RANGES
                    && ranges.iter().all(|r| {
                        id(&r.tag)
                            && r.length > 0
                            && r.offset.checked_add(r.length.into()).is_some()
                    })
                    && ranges.iter().map(|r| r.length as u64).sum::<u64>() <= MAX_READ as u64
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // spec: HOST-NET-12
    #[test]
    fn bounded_nonempty_reads_have_no_path_parameter() {
        let read = |tag: &str, offset, length| Request::Read {
            share: "id".into(),
            edition: "version".into(),
            offline: false,
            ranges: vec![Range {
                tag: tag.into(),
                offset,
                length,
            }],
        };
        assert!(read("token", 1u64 << 33, 65536).valid());
        assert!(!read("token", u64::MAX, 1).valid());
        assert!(!read("token", 0, 0).valid());
        assert!(!read("../file", 0, 1).valid());
        assert!(!read("token", 0, 1_048_577).valid());
    }
}
