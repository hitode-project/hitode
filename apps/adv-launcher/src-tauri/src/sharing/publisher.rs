//! Windows binds each published game to a directory and an opaque per-peer share ID.
//! Full-library peers inherit access to new titles unless explicitly excluded.
mod files;
mod local;
mod private;
#[cfg(test)]
mod tests;

use super::compatibility::Checks;
use super::protocol::{Access, Game, PAGE, Readiness, Request, Response};
use crate::library::LibraryGame;
use crate::{metadata, save_sets, save_sync};
use local::Root;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

type Reply<T> = Result<T, String>;
const MISSING: &str = "network_missing";
const BUSY: &str = "network_busy";
const DENIED: &str = "network_denied";
const HARDLINK: &str = "network_hardlink";
const CHANGED: &str = "network_changed";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Grant {
    pub game_id: String,
    pub access: Access,
    pub offered: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Rule {
    peer: String,
    share: String,
    binding: String,
    grant: Grant,
}

impl Rule {
    fn root(&self, game: &LibraryGame, data: &Path) -> Reply<Root> {
        let root = Root::new(&game.folder, data)?;
        if root.binding() != self.binding {
            return Err(DENIED.into());
        }
        Ok(root)
    }
}

fn program_tag(game: &LibraryGame, program: &local::Open) -> String {
    program
        .stamp
        .tag(&format!("{}#{}", game.exe, game.codepage))
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Policy {
    rules: Vec<Rule>,
    // Presence means full-library access. The set records explicit exclusions.
    libraries: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Permissions {
    pub(super) full_library: bool,
    excluded: BTreeSet<String>,
    pub(super) grants: Vec<Grant>,
}

pub(crate) struct Publisher {
    data: PathBuf,
    rules: Mutex<Reply<Policy>>,
    checks: Checks,
    cache: files::Cache,
}

impl Publisher {
    pub(crate) fn new(data: &Path) -> Self {
        let rules = match fs::read(data.join("library-shares.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .or_else(|_| {
                    // Older installations stored explicit grants only.
                    serde_json::from_slice(&bytes).map(|rules| Policy {
                        rules,
                        ..Default::default()
                    })
                })
                .map_err(|_| DENIED.to_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Policy::default()),
            Err(_) => Err(DENIED.into()),
        };
        Self {
            data: data.to_owned(),
            rules: Mutex::new(rules),
            checks: Checks::default(),
            cache: files::Cache::default(),
        }
    }

    fn edit(&self, apply: impl FnOnce(&mut Policy) -> Reply<()>) -> Reply<()> {
        let mut locked = self.rules.lock().map_err(|_| BUSY)?;
        let mut next = locked.clone()?;
        apply(&mut next)?;
        save_sets::write_json_atomic(&self.data.join("library-shares.json"), &next)
            .map_err(|_| BUSY)?;
        self.cache.retain_grants(&next.rules);
        *locked = Ok(next);
        Ok(())
    }

    fn rules(&self, peer: &str) -> Reply<Vec<Rule>> {
        let locked = self.rules.lock().map_err(|_| BUSY)?;
        Ok(locked
            .as_ref()
            .map_err(|_| DENIED)?
            .rules
            .iter()
            .filter(|r| r.peer == peer)
            .cloned()
            .collect())
    }

    pub(crate) fn grants(&self, peer: &str) -> Reply<Vec<Grant>> {
        Ok(self.rules(peer)?.into_iter().map(|r| r.grant).collect())
    }

    pub(crate) fn permissions(&self, peer: &str) -> Reply<Permissions> {
        let locked = self.rules.lock().map_err(|_| BUSY)?;
        let policy = locked.as_ref().map_err(|_| DENIED)?;
        Ok(Permissions {
            full_library: policy.libraries.contains_key(peer),
            excluded: policy.libraries.get(peer).cloned().unwrap_or_default(),
            grants: policy
                .rules
                .iter()
                .filter(|r| r.peer == peer)
                .map(|r| r.grant.clone())
                .collect(),
        })
    }

    pub(crate) fn share_library(&self, peer: &str) -> Reply<()> {
        self.edit(|policy| {
            policy.libraries.entry(peer.into()).or_default();
            Ok(())
        })
    }

    // Bind new titles once. Never refresh an existing binding after a folder swap.
    fn bind_new_games(&self, peer: &str, library: &[LibraryGame]) -> Reply<()> {
        let permissions = self.permissions(peer)?;
        if !permissions.full_library {
            return Ok(());
        }
        let known: BTreeSet<_> = permissions.grants.iter().map(|g| &g.game_id).collect();
        let additions: Vec<_> = library
            .iter()
            .filter_map(|game| {
                if game.setup.is_some()
                    || known.contains(&game.id)
                    || permissions.excluded.contains(&game.id)
                    || !save_sets::valid_id(&game.id)
                    || !local::component(&game.exe)
                {
                    return None;
                }
                let root = Root::new(&game.folder, &self.data).ok()?;
                let program = root.program(&game.exe).ok()?;
                if !self.assess(game, &root, &program).supported() {
                    return None;
                }
                Some(Rule {
                    peer: peer.into(),
                    share: save_sets::new_random_id("share"),
                    binding: root.binding(),
                    grant: Grant {
                        game_id: game.id.clone(),
                        access: Access::Download,
                        offered: false,
                    },
                })
            })
            .collect();
        if additions.is_empty() {
            return Ok(());
        }
        self.edit(|policy| {
            // Recheck overrides made while opening directories.
            let excluded = policy.libraries.get(peer).ok_or(DENIED)?;
            let existing: BTreeSet<_> = policy
                .rules
                .iter()
                .filter(|r| r.peer == peer)
                .map(|r| r.grant.game_id.clone())
                .collect();
            policy.rules.extend(additions.into_iter().filter(|r| {
                !excluded.contains(&r.grant.game_id) && !existing.contains(&r.grant.game_id)
            }));
            Ok(())
        })
    }

    pub(crate) fn grant(
        &self,
        peer: &str,
        game: &LibraryGame,
        access: Option<Access>,
        offer: bool,
    ) -> Reply<()> {
        if !save_sets::valid_id(peer)
            || !save_sets::valid_id(&game.id)
            || (offer && access != Some(Access::Download))
        {
            return Err(DENIED.into());
        }
        let binding = if let Some(mode) = access {
            let root = Root::new(&game.folder, &self.data)?;
            let program = root.program(&game.exe)?;
            if mode != Access::Browse && !self.assess(game, &root, &program).supported() {
                return Err("network_program_unsupported".into());
            }
            root.binding()
        } else {
            String::new()
        };
        self.edit(|policy| {
            if let Some(excluded) = policy.libraries.get_mut(peer) {
                if access.is_some() {
                    excluded.remove(&game.id);
                } else {
                    excluded.insert(game.id.clone());
                }
            }
            let rules = &mut policy.rules;
            let same = |r: &Rule| r.peer == peer && r.grant.game_id == game.id;
            if let Some(access) = access {
                let grant = Grant {
                    game_id: game.id.clone(),
                    access,
                    offered: offer,
                };
                if let Some(rule) = rules.iter_mut().find(|r| same(r)) {
                    if rule.binding != binding {
                        rule.share = save_sets::new_random_id("share");
                    }
                    rule.binding = binding;
                    rule.grant = grant;
                } else {
                    rules.push(Rule {
                        peer: peer.to_owned(),
                        share: save_sets::new_random_id("share"),
                        binding,
                        grant,
                    });
                }
                // Keep the page order stable while a recipient acknowledges
                // invitations. Only a new send moves a title to the front.
                if offer && let Some(index) = rules.iter().position(same) {
                    let first = rules.remove(index);
                    rules.insert(0, first);
                }
            } else {
                rules.retain(|r| !same(r));
            }
            Ok(())
        })
    }

    pub(crate) fn revoke_peer(&self, peer: &str) -> Reply<()> {
        self.edit(|policy| {
            policy.libraries.remove(peer);
            policy.rules.retain(|r| r.peer != peer);
            Ok(())
        })
    }

    pub(crate) fn readiness(&self, game: &LibraryGame) -> Reply<Readiness> {
        let root = Root::new(&game.folder, &self.data)?;
        let program = root.program(&game.exe)?;
        Ok(self.assess(game, &root, &program))
    }

    fn assess(&self, game: &LibraryGame, root: &Root, program: &local::Open) -> Readiness {
        self.checks.assess(
            &root.path.join(&game.exe),
            &program.file,
            &program_tag(game, program),
            game.codepage,
        )
    }

    fn catalog(&self, peer: &str, library: &[LibraryGame], cursor: u32) -> Reply<Response> {
        self.bind_new_games(peer, library)?;
        let rules = self.rules(peer)?;
        let by_id: std::collections::HashMap<_, _> = library.iter().map(|g| (&g.id, g)).collect();
        let entries: Vec<_> = rules
            .iter()
            .filter_map(|r| {
                let g = *by_id.get(&r.grant.game_id)?;
                local::component(&g.exe).then_some((r, g))
            })
            .collect();
        let start = cursor as usize;
        let end = entries.len().min(start + PAGE);
        let mut games = Vec::new();
        // Multiple library entries can use the same executable and list of
        // exclusions. Inspect that tree once per page.
        let mut editions = std::collections::HashMap::new();
        let started = std::time::Instant::now();
        if end > start {
            let sync = save_sync::load_sync_state(&self.data).map_err(|_| BUSY)?;
            let identity =
                save_sync::load_or_create_device_identity(&self.data).map_err(|_| BUSY)?;
            for &(rule, game) in &entries[start..end] {
                // A cold resource index for several large games can exceed
                // the LAN request deadline. Continue on a shorter next page.
                if !games.is_empty() && started.elapsed() >= std::time::Duration::from_secs(2) {
                    break;
                }
                let opened = rule
                    .root(game, &self.data)
                    .and_then(|root| {
                        let program = root.program(&game.exe)?;
                        Ok((root, program))
                    })
                    .ok();
                let mut entry = Game {
                    share: rule.share.clone(),
                    title: if game.title.contains(['/', '\\']) {
                        game.exe.clone()
                    } else {
                        game.title
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(256)
                            .collect()
                    },
                    exe: game.exe.clone(),
                    codepage: game.codepage,
                    work_key: None,
                    edition: String::new(),
                    access: rule.grant.access,
                    available: opened.is_some(),
                    offered: rule.grant.offered,
                    cover: game.has_cover(),
                    readiness: Readiness::default(),
                    nsfw: game.nsfw,
                    works: metadata::work_keys(game)
                        .into_iter()
                        .filter(|key| save_sync::valid_work_key(key))
                        .take(8)
                        .collect(),
                };
                if let Some((root, program)) = opened {
                    entry.readiness = self.assess(game, &root, &program);
                    entry.codepage = entry.readiness.codepage;
                    let edition = editions
                        .entry((&game.folder, program_tag(game, &program)))
                        .or_insert_with(|| self.edition(game, library, &root, &program));
                    match edition {
                        Ok(version) => entry.edition = version.clone(),
                        Err(_) => entry.available = false,
                    }
                    entry.work_key = save_sync::resolve_work_key(
                        game,
                        &sync,
                        &identity.device_id,
                        Some(&root.path),
                    );
                }
                if !entry.available || !entry.readiness.supported() {
                    entry.access = Access::Browse;
                    entry.offered = false;
                }
                games.push(entry);
            }
        }
        let end = start + games.len();
        Ok(Response::Catalog {
            games,
            next: (end < entries.len()).then_some(end as u32),
        })
    }

    fn rule(&self, peer: &str, share: &str) -> Reply<Rule> {
        self.rules
            .lock()
            .map_err(|_| BUSY)?
            .as_ref()
            .map_err(|_| DENIED)?
            .rules
            .iter()
            .find(|r| r.peer == peer && r.share == share)
            .cloned()
            .ok_or_else(|| DENIED.into())
    }

    /// A routing hint for the library projection only. The handler checks
    /// authorization again after it receives the projected game list.
    pub(crate) fn share_game_id(&self, peer: &str, share: &str) -> Reply<String> {
        Ok(self.rule(peer, share)?.grant.game_id)
    }

    fn lookup<'a>(
        &self,
        peer: &str,
        library: &'a [LibraryGame],
        share: &str,
    ) -> Reply<(Rule, &'a LibraryGame, Root)> {
        let rule = self.rule(peer, share)?;
        let game = library
            .iter()
            .find(|g| g.id == rule.grant.game_id)
            .ok_or(MISSING)?;
        let root = rule.root(game, &self.data)?;
        Ok((rule, game, root))
    }

    pub(crate) fn handle(
        &self,
        peer: &str,
        games: &[LibraryGame],
        request: Request,
    ) -> Reply<(Response, Vec<u8>)> {
        let response = match request {
            Request::Catalog { cursor } => self.catalog(peer, games, cursor)?,
            Request::Accept {
                share,
                edition: expected,
            } => {
                let (_, game, root) = self.lookup(peer, games, &share)?;
                let program = root.program(&game.exe)?;
                if self.edition(game, games, &root, &program)? != expected {
                    return Err(CHANGED.into());
                }
                if !self.assess(game, &root, &program).supported() {
                    return Err("network_program_unsupported".into());
                }
                self.edit(|policy| {
                    let rule = policy
                        .rules
                        .iter_mut()
                        .find(|r| {
                            r.peer == peer && r.share == share && r.grant.access == Access::Download
                        })
                        .ok_or(DENIED)?;
                    rule.grant.offered = false;
                    Ok(())
                })?;
                Response::Accepted
            }
            request => return self.resource(peer, games, request),
        };
        Ok((response, Vec::new()))
    }
}
