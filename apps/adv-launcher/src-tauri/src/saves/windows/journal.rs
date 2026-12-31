//! A game session owns its watches. Directory events have no writer identity,
//! so even a convincing save name outside the game stays a local suggestion.
mod adoption;
pub(crate) mod check;
mod directories;
mod etw;
mod native;
pub(crate) mod service;
use super::*;
use crate::saves::{is_known_save_dir_name, reg_keys_overlap};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

#[derive(Clone, Copy, Default, Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Coverage {
    #[default]
    Limited,
    Process,
    Incomplete,
}

impl Coverage {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Process => "process",
            Self::Limited => "limited",
            Self::Incomplete => "incomplete",
        }
    }
}

#[derive(Default)]
pub(crate) struct Evidence {
    keys: BTreeSet<String>,
    files: BTreeSet<(Anchor, String)>,
    writes: BTreeSet<(Anchor, String)>,
    coverage: Coverage,
    etw_incomplete: bool,
}

const LIMIT: usize = 512;

fn interesting(game_local: bool, name: &str, attributed: bool) -> bool {
    let lower = name.to_ascii_lowercase();
    // Drivers and overlays can write from the game's process.
    let mut prefix = "";
    if lower.split('/').any(|part| {
        let system_root = !game_local
            && matches!(
                prefix,
                "" | "local"
                    | "locallow"
                    | "roaming"
                    | "programdata"
                    | "temp"
                    | "tmp"
                    | "program files"
                    | "program files (x86)"
                    | "windows"
            );
        prefix = part;
        matches!(
            part,
            "windows"
                | "microsoft"
                | "temp"
                | "tmp"
                | "cache"
                | "code cache"
                | "cache_storage"
                | "logs"
                | "crashes"
                | "crashdumps"
                | "gpucache"
                | "ebwebview"
                | "webview2"
                | "history"
                | "node_modules"
                | "cookies"
                | "package cache"
                | "shader_cache"
                | "shadercache"
                | "d3dscache"
                | "dxcache"
                | "glcache"
                | "nv_cache"
        ) || (system_root
            && matches!(
                part,
                "nvidia"
                    | "nvidia corporation"
                    | "amd"
                    | "radeon"
                    | "intel"
                    | "khronos"
                    | "vulkan"
                    | "mesa"
                    | "directx"
                    | "dxvk"
                    | "rtss"
                    | "rivatuner"
                    | "afterburner"
                    | "discord"
                    | "obs-studio"
                    | "reshade"
                    | "specialk"
                    | "nahimic"
                    | "realtek"
                    | "dolby"
                    | "razer"
                    | "logitech"
                    | "corsair"
                    | "steelseries"
                    | "steam"
                    | "magpie"
                    | "lunatranslator"
                    | "hitode"
                    | "org.hitode.launcher"
                    | "fontconfig"
                    | "cef"
                    | "squirreltemp"
                    | "connecteddevicesplatform"
                    | "comms"
                    | "deployment"
                    | "assembly"
                    | "packages"
                    | "mozilla"
                    | "google"
            ))
            || matches!(part, "credentials" | "passwords")
    }) {
        return false;
    }
    let (parent, file) = lower.rsplit_once('/').unwrap_or(("", &lower));
    let (stem, ext) = file.rsplit_once('.').unwrap_or((file, ""));
    if matches!(
        ext,
        "log"
            | "tmp"
            | "dmp"
            | "etl"
            | "lock"
            | "part"
            | "db"
            | "sqlite"
            | "js"
            | "html"
            | "txt"
            | "xml"
            | "reg"
            | "lnk"
            | "url"
            | "exe"
            | "dll"
            | "ocx"
            | "msi"
            | "sys"
            | "bat"
            | "cmd"
            | "ps1"
            | "vbs"
            | "com"
            | "scr"
    ) || file == "nvapptimestamps"
        || file.starts_with('.')
    {
        return false;
    }
    matches!(
        ext,
        "sav" | "save" | "rpgsave" | "rmmzsave" | "rvdata2" | "lsd" | "ksd" | "asd"
    ) || (attributed
        && (ext.contains("sav")
            || stem.starts_with("save")
            || stem.starts_with("slot")
            || matches!(stem, "resume" | "quicksave" | "autosave")))
        || ((matches!(ext, "dat" | "bin" | "json" | "ini" | "cfg" | "")
            || ext.chars().all(|c| c.is_ascii_digit()))
            && (attributed
                || is_known_save_dir_name(parent)
                || stem.starts_with("save")
                || stem.starts_with("slot")
                || matches!(stem, "global" | "systemsave" | "persistent" | "gamedata")))
}

impl Permissions {
    pub(super) fn prune_journal(&mut self) {
        self.journal.retain(|candidate| {
            // Directories were grouped from observed files, not observed as files.
            interesting(
                candidate.anchor == Anchor::GameDir,
                &candidate.path,
                candidate.kind == LocationKind::Directory
                    || candidate.reason == CandidateReason::GameWrite,
            )
        });
    }
}

impl Evidence {
    fn add(&mut self, anchor: Anchor, path: String, attributed: bool) {
        // The game folder is already a narrow scope. Other watches start at
        // shared roots, where a bare file name cannot identify a game's save.
        if (!attributed && anchor != Anchor::GameDir && !path.contains('/'))
            || !interesting(anchor == Anchor::GameDir, &path, attributed)
            || is_unsafe_import_target(anchor, &path)
            || sanitize_rel_path(&path).as_deref() != Ok(path.as_str())
        {
            return;
        }
        let files = if attributed {
            &mut self.writes
        } else {
            &mut self.files
        };
        if files.len() >= LIMIT {
            if attributed {
                self.etw_incomplete = true;
            }
            self.coverage = Coverage::Incomplete;
            return;
        }
        files.insert((anchor, path));
    }

    pub(crate) fn merge(
        self,
        roots: &save_sets::HostRoots<'_>,
        profile: &SaveProfile,
        local: &mut Permissions,
    ) {
        local.prune_journal();
        local.discovery = Some(self.coverage);
        for key in self.keys {
            if local.registry_hints.len() < 64
                && !local.registry_hints.iter().any(|k| ci_eq(k, &key))
                && !local.registry.iter().any(|k| reg_keys_overlap(k, &key))
                && !profile
                    .registry_keys
                    .iter()
                    .any(|k| reg_keys_overlap(&k.path, &key))
            {
                local.registry_hints.push(key);
            }
        }
        let mut write_parents = std::collections::BTreeMap::<(Anchor, String), usize>::new();
        for (anchor, path) in &self.writes {
            if let Some((parent, _)) = path.rsplit_once('/') {
                *write_parents
                    .entry((*anchor, parent.to_lowercase()))
                    .or_default() += 1;
            }
        }
        let mut pending = BTreeSet::new();
        let written = self
            .writes
            .into_iter()
            .map(|entry| (entry, CandidateReason::GameWrite));
        let observed = self
            .files
            .into_iter()
            .map(|entry| (entry, CandidateReason::SessionChange));
        let now = crate::library::now();
        for ((anchor, path), reason) in written.chain(observed) {
            if is_ignored(profile, anchor, &path) || local.allows(anchor, &path, LocationKind::File)
            {
                continue;
            }
            let Some(host) = resolve(anchor, &path, roots.game_folder) else {
                continue;
            };
            if !fs::symlink_metadata(host).is_ok_and(|m| {
                m.is_file() && !reparse(&m) && m.len() <= save_sets::MAX_BLOB_BYTES as u64
            }) {
                continue;
            }
            // Offer a directory for a game-scoped save folder (e.g.
            // `Saved Games/Vendor/Game` with multiple game writes, or a known
            // save subfolder) instead of listing every individual slot file.
            let (path, kind) = match path.rsplit_once('/') {
                Some((parent, _))
                    if adoption::private_parent(anchor, parent)
                        && (is_known_save_dir_name(parent)
                            || (reason == CandidateReason::GameWrite
                                && (write_parents
                                    .get(&(anchor, parent.to_lowercase()))
                                    .copied()
                                    .unwrap_or(0)
                                    > 1
                                    || relative(parent, "Saved Games").is_some())))
                        && !profile
                            .ignored
                            .iter()
                            .any(|r| r.anchor == anchor && ci_is_under(&r.path, parent)) =>
                {
                    (parent.to_string(), LocationKind::Directory)
                }
                _ => (path, LocationKind::File),
            };
            if !pending.insert((anchor, path.to_lowercase()))
                || save_sets::validate_save_location(anchor, &path, kind, roots).is_err()
            {
                continue;
            }
            if kind == LocationKind::Directory {
                local.journal.retain(|c| {
                    !(c.anchor == anchor
                        && c.kind == LocationKind::File
                        && ci_is_under(&c.path, &path))
                });
            }
            if let Some(previous) = local
                .journal
                .iter_mut()
                .find(|candidate| candidate.anchor == anchor && ci_eq(&candidate.path, &path))
            {
                if reason == CandidateReason::GameWrite {
                    previous.reason = reason;
                }
                previous.last_seen_at = now;
                continue;
            }
            if local.journal.len() >= 64 {
                local.discovery = Some(Coverage::Incomplete);
                if reason != CandidateReason::GameWrite {
                    break;
                }
                let Some(index) = local
                    .journal
                    .iter()
                    .position(|candidate| candidate.reason == CandidateReason::SessionChange)
                else {
                    break;
                };
                local.journal.remove(index);
            }
            local.journal.push(TrackedCandidate {
                anchor,
                path,
                kind,
                reason,
                last_seen_at: now,
            });
        }
    }
}

enum Observer {
    Direct(etw::Trace),
    Installed(service::Broker),
    Temporary(service::Broker),
}

// One automatic consent attempt per launcher process, including across
// webview recreation. Manual retry remains available after cancellation.
static REQUESTED: AtomicBool = AtomicBool::new(false);

fn should_request(interactive: bool, error: &io::Error, requested: &AtomicBool) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PRIVILEGE_NOT_HELD};
    interactive
        && matches!(
            error.raw_os_error().map(|code| code as u32),
            Some(ERROR_ACCESS_DENIED | ERROR_PRIVILEGE_NOT_HELD)
        )
        && !requested.swap(true, Ordering::Relaxed)
}

impl Observer {
    fn prepare() -> io::Result<Self> {
        if let Some(pipe) = service::Broker::temporary() {
            return Ok(Self::Temporary(pipe));
        }
        match etw::Trace::prepare() {
            Ok(trace) => Ok(Self::Direct(trace)),
            Err(error) => service::Broker::prepare().map(Self::Installed).ok_or(error),
        }
    }

    fn for_game(interactive: bool) -> Option<Self> {
        match Self::prepare() {
            Ok(observer) => Some(observer),
            Err(error) if should_request(interactive, &error, &REQUESTED) => {
                service::authorize().ok().map(Self::Temporary)
            }
            Err(_) => None,
        }
    }

    fn attach(&mut self, pid: u32, handle: windows_sys::Win32::Foundation::HANDLE) -> Option<()> {
        match self {
            Self::Direct(trace) => trace.attach(pid, handle, None),
            Self::Installed(pipe) | Self::Temporary(pipe) => pipe.attach(pid),
        }
    }

    fn finish(self) -> Option<etw::Changes> {
        match self {
            Self::Direct(trace) => Some(trace.finish()),
            Self::Installed(pipe) | Self::Temporary(pipe) => pipe.finish(),
        }
    }
}

pub(crate) struct WriteJournal {
    trace: Option<(Observer, PathBuf)>,
    dir_incomplete: bool,
    trace_incomplete: bool,
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<Evidence>>,
}

impl WriteJournal {
    /// Use the broker's account and session boundary for lifetime tracking too.
    pub(crate) fn same_player(pid: u32, handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
        let Some(session) = service::session(pid) else {
            return false;
        };
        // SAFETY: the launcher owns this pseudo-handle throughout the query.
        let current = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
        service::session(std::process::id()) == Some(session)
            && native::owner(current)
                .is_some_and(|sid| native::owner(handle).as_ref() == Some(&sid))
    }

    pub(crate) fn begin(folder: &Path, interactive: bool) -> Self {
        // Ask before arming directory watches so time spent in the system
        // dialog cannot contribute unrelated file changes to the game.
        let observer = Observer::for_game(interactive);
        let mut roots = vec![(Anchor::GameDir, String::new(), folder.to_path_buf())];
        roots.extend(FOLDERS.iter().filter_map(|(a, p, id)| {
            let root = known_folder(id)?;
            (root.is_dir() && root.parent().is_some()).then_some((*a, p.to_string(), root))
        }));
        let mut journal = Self::start(roots);
        journal.trace = observer.map(|observer| (observer, folder.to_owned()));
        journal
    }

    pub(crate) fn external(folder: &Path) -> Self {
        let mut result = Self::begin(folder, false);
        result.trace_incomplete = true;
        result
    }

    fn start(roots: Vec<(Anchor, String, PathBuf)>) -> Self {
        let (ready, started) = mpsc::sync_channel(1);
        let (stop, stopped) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("save-journal".into())
            .spawn(move || directories::observe(roots, ready, stopped))
            .ok();
        let dir_incomplete = started
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_err();
        Self {
            trace: None,
            dir_incomplete,
            trace_incomplete: false,
            stop: Some(stop),
            thread,
        }
    }

    pub(crate) fn attach(&mut self, pid: u32, handle: windows_sys::Win32::Foundation::HANDLE) {
        if let Some((observer, _)) = self.trace.as_mut()
            && observer.attach(pid, handle).is_none()
        {
            self.trace = None;
            self.trace_incomplete = true;
        }
    }

    pub(crate) fn finish(mut self) -> Evidence {
        self.stop.take();
        let mut evidence = self
            .thread
            .take()
            .and_then(|t| t.join().ok())
            .unwrap_or_else(|| Evidence {
                coverage: Coverage::Incomplete,
                ..Default::default()
            });
        if let Some((trace, folder)) = self.trace.take() {
            match trace.finish() {
                Some(changes) => evidence.include(changes, &folder),
                None => {
                    evidence.etw_incomplete = true;
                    evidence.coverage = Coverage::Incomplete;
                }
            }
        } else if self.dir_incomplete {
            evidence.coverage = Coverage::Incomplete;
        }
        if self.trace_incomplete {
            evidence.etw_incomplete = true;
            evidence.coverage = Coverage::Incomplete;
        }
        evidence
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: HOST-SAVE-15 HOST-SAVE-16
    #[test]
    fn injected_driver_writes_never_become_save_candidates() {
        let mut observed = Evidence::default();
        let mut local = Permissions::default();
        for (anchor, path) in [
            (
                Anchor::ProgramData,
                "NVIDIA Corporation/Drs/nvAppTimestamps",
            ),
            (Anchor::ProgramData, "Studio/Drs/nvAppTimestamps"),
            (Anchor::UserProfile, "AppData/Local/D3DSCache/slot.bin"),
            (Anchor::UserProfile, "AppData/Local/NVIDIA/DXCache/save.sav"),
            (Anchor::UserProfile, "AppData/Local/AMD/DxCache/1"),
            (Anchor::UserProfile, "AppData/Local/Intel/ShaderCache/1"),
            (Anchor::UserProfile, "AppData/Local/Discord/slot.dat"),
            (Anchor::ProgramData, "Studio/Game/save01.sav"),
            (Anchor::GameDir, "Engine/ShaderCache/slot.bin"),
            (Anchor::GameDir, "Steam/Save/slot.sav"),
            (Anchor::GameDir, "savedata/data01.sav"),
        ] {
            observed.add(anchor, path.into(), true);
            local.journal.push(TrackedCandidate {
                anchor,
                path: path.into(),
                reason: CandidateReason::GameWrite,
                kind: LocationKind::File,
                last_seen_at: 0,
            });
        }
        let expected = BTreeSet::from([
            (Anchor::ProgramData, "Studio/Game/save01.sav".to_owned()),
            (Anchor::GameDir, "Steam/Save/slot.sav".to_owned()),
            (Anchor::GameDir, "savedata/data01.sav".to_owned()),
        ]);
        assert_eq!(observed.writes, expected);
        let data = std::env::temp_dir().join(save_sets::new_random_id("journal"));
        local.write(&data, "game").unwrap();
        let saved = Permissions::read(&data, "game").unwrap();
        assert_eq!(
            saved
                .journal
                .into_iter()
                .map(|c| (c.anchor, c.path))
                .collect::<BTreeSet<_>>(),
            expected
        );
        fs::remove_dir_all(data).unwrap();
    }

    // spec: HOST-SAVE-17
    #[test]
    fn only_the_first_interactive_permission_failure_requests_consent() {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PRIVILEGE_NOT_HELD};
        let attempted = AtomicBool::new(false);
        let denied = io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32);
        let privilege = io::Error::from_raw_os_error(ERROR_PRIVILEGE_NOT_HELD as i32);
        assert!(!should_request(false, &denied, &attempted));
        assert!(!should_request(true, &io::Error::other("busy"), &attempted));
        assert!(should_request(true, &denied, &attempted));
        assert!(!should_request(true, &denied, &attempted));
        assert!(!should_request(true, &privilege, &attempted));
        assert!(should_request(true, &privilege, &AtomicBool::new(false)));
    }

    // spec: HOST-SAVE-15
    #[test]
    fn normal_user_watches_observe_renames_without_granting_permissions() {
        let root = std::env::temp_dir().join(save_sets::new_random_id("journal"));
        let slot = root.join("studio").join("title").join("slot1.sav");
        fs::create_dir_all(slot.parent().unwrap()).unwrap();
        let journal = WriteJournal::start(vec![(
            Anchor::UserProfile,
            "AppData/Roaming".into(),
            root.clone(),
        )]);
        fs::write(root.join("temp.tmp"), b"save").unwrap();
        fs::rename(root.join("temp.tmp"), &slot).unwrap();
        fs::write(root.join("unrelated.log"), b"noise").unwrap();
        let evidence = journal.finish();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(evidence.coverage, Coverage::Limited);
        assert_eq!(
            evidence.files,
            BTreeSet::from([(
                Anchor::UserProfile,
                "AppData/Roaming/studio/title/slot1.sav".into()
            )])
        );
    }
    // spec: HOST-SAVE-15, HOST-SAVE-16
    #[test]
    fn game_writes_keep_priority_over_unattributed_changes_and_stay_local() {
        let dir = std::env::temp_dir().join(save_sets::new_random_id("journal"));
        fs::create_dir(&dir).unwrap();
        let roots = save_sets::HostRoots {
            data_dir: &dir,
            game_folder: &dir,
            drive_c: Path::new(""),
            exe: "app.exe",
            program_files: None,
            codepage: 932,
        };
        let mut profile = SaveProfile::default();
        let mut local = Permissions::default();
        let mut noise = Evidence::default();
        let folder = dir.join("studio");
        fs::create_dir(&folder).unwrap();
        for i in 0..65 {
            let name = format!("studio/{i}.sav");
            fs::write(dir.join(&name), b"data").unwrap();
            noise.add(Anchor::GameDir, name, false);
        }
        noise.merge(&roots, &profile, &mut local);
        let mut traced = Evidence::default();
        fs::write(folder.join("last.sav"), b"data").unwrap();
        traced.add(Anchor::GameDir, "studio/last.sav".into(), true);
        traced.merge(&roots, &profile, &mut local);
        assert_eq!(local.discovery, Some(Coverage::Incomplete));
        assert!(profile.candidates.is_empty() && local.files.is_empty());
        local.show_hints(&mut profile);
        assert_eq!(profile.candidates.len(), 64);
        assert_eq!(profile.candidates[0].reason, CandidateReason::GameWrite);
        assert_eq!(profile.candidates[1].reason, CandidateReason::SessionChange);
        assert_eq!(profile.candidates[0].path, "studio/last.sav");
        fs::remove_dir_all(dir).unwrap();
    }

    // spec: HOST-SAVE-15, HOST-SAVE-16
    #[test]
    fn ordinary_watches_keep_loose_slots_beside_the_executable_as_local_hints() {
        let dir = std::env::temp_dir().join(save_sets::new_random_id("slots"));
        fs::create_dir(&dir).unwrap();
        let folder = dir.canonicalize().unwrap();
        let journal = WriteJournal::start(vec![(Anchor::GameDir, String::new(), folder.clone())]);
        for name in [
            "SAVE001.DAT",
            "slot.sav",
            "script.dat",
            "debug.log",
            "slot.exe",
        ] {
            fs::write(folder.join(name), b"test").unwrap();
        }
        let evidence = journal.finish();
        let roots = save_sets::HostRoots {
            data_dir: &folder,
            game_folder: &folder,
            drive_c: Path::new(""),
            exe: "app.exe",
            program_files: None,
            codepage: 932,
        };
        let mut local = Permissions::default();
        let mut profile = SaveProfile::default();
        evidence.merge(&roots, &profile, &mut local);
        fs::remove_dir_all(dir).unwrap();
        assert!(local.files.is_empty() && profile.candidates.is_empty());
        local.show_hints(&mut profile);
        assert_eq!(profile.candidates.len(), 2);
        for hint in profile.candidates {
            assert_eq!(hint.anchor, Anchor::GameDir);
            assert_eq!(hint.kind, LocationKind::File);
            assert_eq!(hint.reason, CandidateReason::SessionChange);
            assert!(matches!(hint.path.as_str(), "SAVE001.DAT" | "slot.sav"));
        }
        let mut shared = Evidence::default();
        shared.add(Anchor::ProgramData, "slot.sav".into(), false);
        assert!(shared.files.is_empty());
    }

    // spec: HOST-SAVE-15
    #[test]
    fn overflow_and_bystanders_never_grant_access() {
        let mut log = Evidence::default();
        for path in [
            "x/cache/save.sav",
            "x/../slot.dat",
            "x/file.dat",
            "x/credentials/slot.bin",
            "x/savedata/run.exe",
        ] {
            log.add(Anchor::UserProfile, path.into(), false);
        }
        assert!(log.files.is_empty());
        for n in 0..=LIMIT {
            log.add(Anchor::UserProfile, format!("Studio/save{n}.dat"), false)
        }
        assert_eq!(log.coverage, Coverage::Incomplete);
        assert_eq!(log.files.len(), LIMIT);
    }

    // spec: HOST-SAVE-15
    #[test]
    fn multiple_game_writes_in_a_private_folder_group_into_one_directory_suggestion() {
        let root = std::env::temp_dir().join(save_sets::new_random_id("group-hint"));
        let sub = root.join("SubSaveDir");
        fs::create_dir_all(&sub).unwrap();
        let folder = root.canonicalize().unwrap();
        for name in ["MessageFlag.dat", "Save000", "Save000GS"] {
            fs::write(sub.join(name), b"save").unwrap();
        }
        let mut evidence = Evidence {
            coverage: Coverage::Incomplete,
            ..Default::default()
        };
        for name in ["MessageFlag.dat", "Save000", "Save000GS"] {
            evidence.add(Anchor::GameDir, format!("SubSaveDir/{name}"), true);
        }
        let roots = save_sets::HostRoots {
            data_dir: &folder,
            game_folder: &folder,
            drive_c: Path::new(""),
            exe: "app.exe",
            program_files: None,
            codepage: 932,
        };
        let profile = SaveProfile::default();
        let mut local = Permissions::default();
        // Pre-existing loose file hints under the same folder are replaced by the directory hint.
        local.journal.push(TrackedCandidate {
            anchor: Anchor::GameDir,
            path: "SubSaveDir/Save000".into(),
            kind: LocationKind::File,
            reason: CandidateReason::GameWrite,
            last_seen_at: 1,
        });
        evidence.merge(&roots, &profile, &mut local);
        let _ = fs::remove_dir_all(root);
        assert_eq!(local.journal.len(), 1);
        assert_eq!(local.journal[0].path, "SubSaveDir");
        assert_eq!(local.journal[0].kind, LocationKind::Directory);
        assert_eq!(local.journal[0].reason, CandidateReason::GameWrite);
    }
}
