//! Preview by identity first. Recheck all selected folders before replacing the library.
use super::*;
use crate::{save_sets::compute_launch_fingerprint, save_sync};

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UnlinkedMatchInput {
    game_id: String,
    folder: PathBuf,
    exe: String,
    codepage: u32,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Match {
    #[serde(flatten)]
    pub(super) input: UnlinkedMatchInput,
    game_title: String,
    pub(super) confidence: &'static str,
}

#[cfg(windows)]
pub(super) fn add_unlinked_work(
    lib: &mut Library,
    work_key: &str,
    title: &str,
    exe: &str,
    codepage: Option<u32>,
) -> Reply<LibraryGame> {
    let title = title.trim();
    let codepage = codepage.unwrap_or(932);
    if !save_sync::valid_work_key(work_key)
        || !save_sync::portable::portable_title(title)
        || (!exe.is_empty() && !save_sync::portable::filename(exe))
        || !matches!(codepage, 932 | 936 | 950)
    {
        return Err("Invalid cloud game metadata".into());
    }
    let data = lib.data_dir().to_owned();
    // Another import may have linked this work since the repository was opened.
    if let Some(game) = crate::sync_cloud::browse::matched_games(&data, &lib.games)?.get(work_key) {
        return Ok(present_game((*game).clone()));
    }
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    let game = LibraryGame {
        id: bytes.iter().map(|b| format!("{b:02x}")).collect(),
        title: title.into(),
        folder: PathBuf::new(),
        exe: exe.into(),
        codepage,
        added_at: now(),
        ..Default::default()
    };
    // A new placeholder has no linked work IDs. Save its identity before
    // publishing the library entry so a retry cannot create a duplicate.
    save_sync::set_work_key_override(&data, &game.id, Some(work_key))?;
    lib.games.push(game.clone());
    if let Err(e) = lib.save() {
        lib.games.pop();
        save_sync::set_work_key_override(&data, &game.id, None)?;
        return Err(e.to_string());
    }
    Ok(present_game(game))
}

#[cfg(windows)]
#[tauri::command]
pub(crate) async fn library_add_unlinked_work(
    app: AppHandle,
    work_key: String,
    title: String,
    exe: String,
    codepage: Option<u32>,
) -> Reply<LibraryGame> {
    tauri::async_runtime::spawn_blocking(move || {
        let _lease = app.state::<crate::game_storage::Activity>().acquire()?;
        let state = app.state::<Mutex<Library>>();
        add_unlinked_work(
            &mut state.lock().unwrap(),
            &work_key,
            &title,
            &exe,
            codepage,
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

fn supported(e: &ExeCandidate) -> bool {
    e.arch == "x86" || (cfg!(windows) && e.arch == "x64")
}

pub(super) fn validate(lib: &Library, folder: &Path, exe: &str) -> Reply<()> {
    if lib.games.iter().any(|g| g.folder == folder)
        || !reply(inspect(&vec![], folder))?
            .exes
            .iter()
            .any(|e| supported(e) && e.path == exe)
        || !reply(fs::symlink_metadata(folder.join(exe)))?.is_file()
    {
        return Err("Choose an unused folder and a supported top-level executable".into());
    }
    Ok(())
}

pub(crate) fn normalized(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn preview(
    games: &[LibraryGame],
    state: &save_sync::SyncLocalState,
    rows: Vec<ScanFound>,
) -> Vec<Match> {
    let pending: Vec<_> = games
        .iter()
        .filter(|g| g.folder.as_os_str().is_empty())
        .map(|g| {
            let key = save_sync::resolve_work_key(g, state, "", None);
            let hash = key
                .as_deref()
                .and_then(|k| k.strip_prefix("exe:").or_else(|| k.strip_prefix("fp:")))
                .map(str::to_owned)
                .or_else(|| {
                    key.as_deref()
                        .and_then(|k| save_sync::portable::fingerprint(state, k))
                });
            (g, hash)
        })
        .collect();
    let mut candidates = Vec::new();
    for row in rows.into_iter().filter(|r| r.in_library.is_none()) {
        let title = normalized(&row.title);
        for e in row.exes.iter().filter(|e| supported(e)) {
            let path = row.folder.join(&e.path);
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                continue;
            }
            let fp = if pending.iter().any(|(_, fp)| fp.is_some()) {
                compute_launch_fingerprint(&path, e.codepage).ok()
            } else {
                None
            };
            for (game, hash) in &pending {
                let same = |name: &str| !title.is_empty() && normalized(name) == title;
                let metadata = game.works.iter().flat_map(Work::titles).any(same)
                    || game.vndb.as_ref().is_some_and(|v| {
                        same(&v.title)
                            || v.alttitle.as_deref().is_some_and(same)
                            || v.aliases.iter().any(|a| same(a))
                    });
                let primary = row.exe.as_ref().is_some_and(|x| x.path == e.path)
                    || row.exes.iter().filter(|x| supported(x)).count() == 1;
                let score = if fp
                    .as_ref()
                    .is_some_and(|f| Some(&f.exe_sha256) == hash.as_ref())
                {
                    3
                } else if (metadata || same(&game.title)) && game.exe.eq_ignore_ascii_case(&e.path)
                    || metadata && primary
                {
                    2
                } else if same(&game.title) && primary {
                    1
                } else {
                    continue;
                };
                candidates.push((
                    score,
                    Match {
                        input: UnlinkedMatchInput {
                            game_id: game.id.clone(),
                            folder: row.folder.clone(),
                            exe: e.path.clone(),
                            codepage: e.codepage,
                        },
                        game_title: game.title.clone(),
                        confidence: ["", "title", "metadata", "fingerprint"][score],
                    },
                ));
            }
        }
    }
    // A tie for either endpoint is ambiguous. Never choose by directory order.
    let mut result = Vec::new();
    for (score, m) in &candidates {
        if candidates
            .iter()
            .filter(|(s, x)| {
                s >= score
                    && (m.input.game_id == x.input.game_id || m.input.folder == x.input.folder)
            })
            .count()
            == 1
        {
            result.push(Match {
                input: m.input.clone(),
                game_title: m.game_title.clone(),
                confidence: m.confidence,
            });
        }
    }
    result
}

pub(super) fn apply(lib: &mut Library, matches: Vec<UnlinkedMatchInput>) -> Reply<usize> {
    let mut games = lib.games.clone();
    let mut folders = HashSet::new();
    let count = matches.len();
    for m in matches {
        let g = &mut games[reply(lib.game(&m.game_id))?];
        let folder = reply(fs::canonicalize(m.folder))?;
        if !g.folder.as_os_str().is_empty()
            || !folders.insert(folder.clone())
            || !matches!(m.codepage, 932 | 936 | 950)
        {
            return Err("Invalid or stale match".into());
        }
        validate(lib, &folder, &m.exe)?;
        g.folder = folder;
        g.exe = m.exe;
        g.codepage = m.codepage;
        g.offline = None;
    }
    std::mem::swap(&mut lib.games, &mut games);
    if let Err(e) = lib.save() {
        lib.games = games;
        return Err(e.to_string());
    }
    Ok(count)
}

#[tauri::command]
pub(crate) async fn library_match_unlinked(
    state: Store<'_>,
    root: PathBuf,
    max_depth: Option<u32>,
) -> Reply<Vec<Match>> {
    let (known, games, data) = {
        let lib = state.lock().unwrap();
        (lib.known(), lib.games.clone(), lib.data_dir().to_owned())
    };
    tauri::async_runtime::spawn_blocking(move || {
        let state = save_sync::load_sync_state(&data)?;
        let rows = reply(scan(&known, root, max_depth.unwrap_or(3).clamp(1, 3) as u8))?;
        Ok(preview(&games, &state, rows))
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub(crate) fn library_apply_unlinked_matches(
    state: Store<'_>,
    activity: State<'_, crate::game_storage::Activity>,
    matches: Vec<UnlinkedMatchInput>,
) -> Reply<usize> {
    let _lease = activity.acquire()?;
    apply(&mut state.lock().unwrap(), matches)
}
