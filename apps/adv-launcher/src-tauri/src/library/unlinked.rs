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

pub(super) fn validate_exe(folder: &Path, exe: &str) -> Reply<()> {
    let mut comps = Path::new(exe).components();
    let single_normal = matches!(comps.next(), Some(std::path::Component::Normal(_)))
        && comps.next().is_none()
        && exe.to_ascii_lowercase().ends_with(".exe");
    let path = folder.join(exe);
    if !single_normal
        || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
        || fs::File::open(&path).is_err()
        || !(cfg!(windows) || translated(machine(&path)))
    {
        return Err("Choose an unused folder and a supported top-level executable".into());
    }
    Ok(())
}

pub(super) fn validate(lib: &Library, folder: &Path, exe: &str) -> Reply<()> {
    if lib.games.iter().any(|g| g.folder == folder) {
        return Err("Choose an unused folder and a supported top-level executable".into());
    }
    validate_exe(folder, exe)
}

fn preserved_codepage(game: &LibraryGame, detected: u32) -> u32 {
    if matches!(game.codepage, 932 | 936 | 950) {
        game.codepage
    } else {
        detected
    }
}

pub(crate) fn normalized(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

struct PendingGame<'a> {
    idx: usize,
    game: &'a LibraryGame,
    hash: Option<String>,
}

fn pending_games<'a>(
    games: &'a [LibraryGame],
    state: &save_sync::SyncLocalState,
) -> Vec<PendingGame<'a>> {
    games
        .iter()
        .enumerate()
        .filter(|(_, g)| g.folder.as_os_str().is_empty())
        .map(|(idx, g)| {
            let key = save_sync::resolve_work_key(g, state, "", None);
            let hash = key
                .as_deref()
                .and_then(|k| k.strip_prefix("exe:").or_else(|| k.strip_prefix("fp:")))
                .map(str::to_owned)
                .or_else(|| {
                    key.as_deref()
                        .and_then(|k| save_sync::portable::fingerprint(state, k))
                });
            PendingGame { idx, game: g, hash }
        })
        .collect()
}

fn score_game(
    pending: &PendingGame<'_>,
    folder_title: &str,
    extra_title: &str,
    exe_path: &str,
    fp: Option<&crate::save_sets::LaunchFingerprint>,
    primary: bool,
) -> Option<usize> {
    let same = |name: &str| {
        let norm = normalized(name);
        !norm.is_empty()
            && (norm == folder_title || (!extra_title.is_empty() && norm == extra_title))
    };
    let game = pending.game;
    let metadata = game.works.iter().flat_map(Work::titles).any(same)
        || game.vndb.as_ref().is_some_and(|v| {
            same(&v.title)
                || v.alttitle.as_deref().is_some_and(same)
                || v.aliases.iter().any(|a| same(a))
        });
    if fp
        .as_ref()
        .is_some_and(|f| Some(&f.exe_sha256) == pending.hash.as_ref())
    {
        Some(4)
    } else if (metadata || same(&game.title))
        && !game.exe.is_empty()
        && game.exe.eq_ignore_ascii_case(exe_path)
    {
        Some(3)
    } else if metadata && primary {
        Some(2)
    } else if same(&game.title) && (primary || game.exe.is_empty()) {
        Some(1)
    } else {
        None
    }
}

/// Finds the single unambiguous unlinked library entry that matches one folder
/// and executable being imported, using the same fingerprint -> metadata ->
/// title ladder as batch unlinked matching.
pub(super) fn match_folder(
    games: &[LibraryGame],
    state: &save_sync::SyncLocalState,
    folder: &Path,
    exe: &str,
    codepage: u32,
    title: &str,
) -> Option<usize> {
    if exe.is_empty()
        || Path::new(exe).is_absolute()
        || Path::new(exe)
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    let pending = pending_games(games, state);
    if pending.is_empty() {
        return None;
    }
    let path = folder.join(exe);
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let fp = if pending.iter().any(|p| p.hash.is_some()) {
        compute_launch_fingerprint(&path, codepage).ok()
    } else {
        None
    };
    let folder_title = folder
        .file_name()
        .and_then(|n| n.to_str())
        .map(normalized)
        .unwrap_or_default();
    let extra_title = normalized(title);
    let mut best: Option<(usize, usize, bool)> = None; // (score, idx, tied)
    for p in &pending {
        let Some(score) = score_game(p, &folder_title, &extra_title, exe, fp.as_ref(), true) else {
            continue;
        };
        match best {
            Some((b_score, _, _)) if score > b_score => best = Some((score, p.idx, false)),
            Some((b_score, _, ref mut tied)) if score == b_score => *tied = true,
            None => best = Some((score, p.idx, false)),
            _ => {}
        }
    }
    match best {
        Some((_, idx, false)) => Some(idx),
        _ => None,
    }
}

pub(super) fn preview(
    games: &[LibraryGame],
    state: &save_sync::SyncLocalState,
    rows: Vec<ScanFound>,
) -> Vec<Match> {
    preview_slice(games, state, &rows)
}

fn preview_slice(
    games: &[LibraryGame],
    state: &save_sync::SyncLocalState,
    rows: &[ScanFound],
) -> Vec<Match> {
    let pending = pending_games(games, state);
    if pending.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for row in rows.iter().filter(|r| r.in_library.is_none()) {
        let title = normalized(&row.title);
        for e in row.exes.iter().filter(|e| e.supported()) {
            let path = row.folder.join(&e.path);
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                continue;
            }
            let fp = if pending.iter().any(|p| p.hash.is_some()) {
                compute_launch_fingerprint(&path, e.codepage).ok()
            } else {
                None
            };
            let primary = row.exe.as_ref().is_some_and(|x| x.path == e.path)
                || row.exes.iter().filter(|x| x.supported()).count() == 1;
            for p in &pending {
                let Some(score) = score_game(p, &title, "", &e.path, fp.as_ref(), primary) else {
                    continue;
                };
                candidates.push((
                    score,
                    Match {
                        input: UnlinkedMatchInput {
                            game_id: p.game.id.clone(),
                            folder: row.folder.clone(),
                            exe: e.path.clone(),
                            codepage: preserved_codepage(p.game, e.codepage),
                        },
                        game_title: p.game.title.clone(),
                        confidence: ["", "title", "metadata", "metadata", "fingerprint"][score],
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

/// Annotates a single-folder inspection with any unambiguous unlinked game
/// it will bind in place, pre-selecting the matching executable and its synced
/// code page.
pub(super) fn annotate_inspection(
    games: &[LibraryGame],
    state: &save_sync::SyncLocalState,
    info: &mut FolderInspection,
) {
    if info.in_library.is_some() {
        return;
    }
    let row = ScanFound {
        folder: info.folder.clone(),
        relative: String::new(),
        depth: 0,
        title: info.title.clone(),
        exe: info.suggested.and_then(|i| info.exes.get(i)).cloned(),
        exes: info.exes.clone(),
        setup: false,
        in_library: None,
        link_game_id: None,
        link_game_title: None,
        link_game_exe: None,
    };
    let mut matches = preview_slice(games, state, std::slice::from_ref(&row));
    if matches.len() != 1 {
        return;
    }
    let m = matches.pop().unwrap();
    info.link_game_id = Some(m.input.game_id);
    info.link_game_title = Some(m.game_title);
    info.link_game_exe = Some(m.input.exe.clone());
    if let Some((idx, matched_exe)) = info
        .exes
        .iter_mut()
        .enumerate()
        .find(|(_, e)| e.path.eq_ignore_ascii_case(&m.input.exe))
    {
        matched_exe.codepage = m.input.codepage;
        info.suggested = Some(idx);
    }
}

/// Annotates ordinary folder-scan results with any unambiguous unlinked game
/// each row will bind in place when added.
pub(super) fn annotate_scan(
    games: &[LibraryGame],
    state: &save_sync::SyncLocalState,
    rows: &mut [ScanFound],
) {
    let matches = preview_slice(games, state, rows);
    for m in matches {
        if let Some(row) = rows.iter_mut().find(|r| r.folder == m.input.folder) {
            row.link_game_id = Some(m.input.game_id);
            row.link_game_title = Some(m.game_title);
            row.link_game_exe = Some(m.input.exe.clone());
            if let Some(matched_exe) = row
                .exes
                .iter_mut()
                .find(|e| e.path.eq_ignore_ascii_case(&m.input.exe))
            {
                matched_exe.codepage = m.input.codepage;
                row.exe = Some(matched_exe.clone());
            }
        }
    }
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
    _app: AppHandle,
    state: Store<'_>,
    activity: State<'_, crate::game_storage::Activity>,
    matches: Vec<UnlinkedMatchInput>,
) -> Reply<usize> {
    let _lease = activity.acquire()?;
    let count = apply(&mut state.lock().unwrap(), matches)?;
    #[cfg(windows)]
    if count > 0 {
        crate::game_windows::tray::refresh(&_app);
    }
    Ok(count)
}
