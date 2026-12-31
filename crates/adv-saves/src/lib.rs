//! Shared platform-neutral save classification, naming, normalization and
//! directory safety rules used by both the Wine runtime (`adv-runtime`) and
//! the cross-platform launcher (`adv-launcher`, including native Windows).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Single-file size ceiling for automatic inclusion (32 MiB).
pub const MAX_AUTO_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum size of any single unwritten file inside an auto-promoted directory (16 MiB).
pub const MAX_UNWRITTEN_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum total size of an auto-promoted directory (128 MiB).
pub const MAX_AUTO_DIR_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum entries inspected before truncating directory safety inspection.
pub const MAX_DIR_INSPECT_ENTRIES: usize = 2048;

/// Portable logical root for a tracked save location.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SaveAnchor {
    GameDir,
    UserProfile,
    ProgramData,
    ProgramFiles,
    DriveCRoot,
}

/// Outcome of inspecting a live host directory before whole-directory adoption.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirSafety {
    Safe,
    TooLarge,
    Unsafe,
}

fn is_link_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn is_executable_or_system_ext(ext: &str) -> bool {
    matches!(
        ext,
        "exe"
            | "dll"
            | "ocx"
            | "msi"
            | "sys"
            | "so"
            | "dylib"
            | "bat"
            | "cmd"
            | "ps1"
            | "vbs"
            | "com"
            | "scr"
            | "cpl"
            | "ax"
            | "asi"
            | "flt"
    )
}

pub fn is_unwritten_asset_ext(ext: &str) -> bool {
    matches!(
        ext,
        "ttf"
            | "otf"
            | "ttc"
            | "fon"
            | "woff"
            | "woff2"
            | "xp3"
            | "arc"
            | "pck"
            | "pak"
            | "ypf"
            | "cpk"
            | "rpa"
            | "nsa"
            | "sar"
            | "ns2"
            | "pfs"
            | "pack"
            | "int"
            | "ogg"
            | "wav"
            | "mp3"
            | "flac"
            | "opus"
            | "wma"
            | "mpg"
            | "mpeg"
            | "mp4"
            | "mkv"
            | "avi"
            | "wmv"
            | "ogv"
            | "webm"
            | "omv"
            | "hlsl"
            | "fx"
            | "cso"
            | "spv"
    )
}

/// Script extensions rejected when unwritten ONLY if the game did not itself
/// write that extension in the inspected directory (preserves rare engines
/// that serialize saves as `.tjs` or `.lua`).
pub fn is_unwritten_script_ext(ext: &str) -> bool {
    matches!(
        ext,
        "ks" | "tjs" | "lua" | "py" | "rpy" | "rpyc" | "js" | "ts"
    )
}

/// Transient noise extensions dropped by file classification and ignored when
/// checking unwritten files during directory inspection.
pub fn is_transient_noise_ext(ext: &str) -> bool {
    matches!(
        ext,
        "tmp" | "temp" | "log" | "dmp" | "mdmp" | "lock" | "lck"
    )
}

pub fn is_os_junk_filename(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "thumbs.db" | ".ds_store" | "desktop.ini" | "icon\r"
    )
}

/// Reference, full-CG, clear and backup save folders distributed beside a game
/// are not active engine save directories and should not be auto-probed or
/// auto-rolled up by name alone.
pub fn is_reference_save_dir_name(leaf: &str) -> bool {
    let lower = leaf.to_ascii_lowercase();
    if lower.contains("100%")
        || lower.contains("全cg")
        || lower.contains("全回想")
        || lower.contains("全剧情")
        || lower.contains("全劇情")
        || lower.contains("全结局")
        || lower.contains("全結局")
        || lower.contains("全解锁")
        || lower.contains("全解鎖")
        || lower.contains("全收集")
        || lower.contains("全通")
        || lower.contains("全開放")
        || lower.contains("全解放")
        || lower.contains("通关")
        || lower.contains("通關")
        || lower.contains("完美")
        || lower.contains("回想")
        || lower.contains("攻略")
        || lower.contains("特典")
        || lower.contains("福利")
        || lower.contains("备份")
        || lower.contains("備份")
        || lower.contains("原版")
        || lower.contains("初始")
        || lower.contains("参考")
        || lower.contains("參考")
        || lower.contains("赠品")
        || lower.contains("贈品")
        || lower.contains("附带")
        || lower.contains("附帶")
        || lower.contains("附赠")
        || lower.contains("附贈")
        || lower.contains("クリア")
        || lower.contains("コンプ")
        || lower.contains("おまけ")
        || lower.contains("オマケ")
        || lower.contains("バックアップ")
        || lower.contains("予備")
        || lower.contains("初期")
    {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| {
            matches!(
                token,
                "cg" | "allcg"
                    | "fullcg"
                    | "cgsave"
                    | "cgsaves"
                    | "allcgsave"
                    | "fullcgsave"
                    | "backup"
                    | "backups"
                    | "bak"
                    | "backupsave"
                    | "savebackup"
                    | "savebak"
                    | "clear"
                    | "cleared"
                    | "clearsave"
                    | "complete"
                    | "completed"
                    | "completesave"
                    | "fullsave"
                    | "omake"
                    | "bonus"
                    | "extra"
                    | "gallery"
                    | "unlock"
                    | "unlocked"
                    | "100pct"
                    | "100percent"
                    | "old"
                    | "oldsave"
                    | "saveold"
                    | "orig"
                    | "original"
            )
        })
}

/// Returns `true` when the leaf directory name unambiguously denotes a save
/// folder (e.g. `savedata`, `savedatacn`, `save_cn`, `svdata`, `userdata`,
/// `krkr_savedata`, `存档`, `セーブデータ`).
pub fn is_known_save_dir_name(rel_dir: &str) -> bool {
    let leaf = rel_dir.rsplit('/').next().unwrap_or(rel_dir);
    if is_reference_save_dir_name(leaf) {
        return false;
    }
    if leaf.contains("存档") || leaf.contains("存檔") || leaf.contains("セーブ") {
        return true;
    }
    let lower = leaf.to_ascii_lowercase();
    if lower == "sav"
        || lower.starts_with("sav_")
        || lower.starts_with("sav-")
        || lower.contains("savedat")
        || lower.contains("save_data")
        || lower.contains("save-data")
        || lower.contains("svdata")
        || lower.contains("userdata")
        || lower.contains("user_data")
        || lower.contains("user-data")
        || lower.contains("savedgames")
        || lower.contains("saved_games")
        || lower.contains("saved-games")
        || lower.ends_with("save")
        || lower.ends_with("saves")
    {
        return true;
    }
    lower.starts_with("save") && !lower.starts_with("saver") && !lower.starts_with("saving")
}

pub fn min_dir_depth(anchor: SaveAnchor, dir: &str) -> usize {
    if dir.is_empty() {
        return usize::MAX;
    }
    match anchor {
        SaveAnchor::GameDir
        | SaveAnchor::ProgramData
        | SaveAnchor::ProgramFiles
        | SaveAnchor::DriveCRoot => 1,
        SaveAnchor::UserProfile => {
            let parts: Vec<&str> = dir.split('/').collect();
            let (offset, trimmed) = if parts
                .first()
                .is_some_and(|p| p.eq_ignore_ascii_case("public"))
            {
                (1, &parts[1..])
            } else {
                (0, &parts[..])
            };
            let is_appdata_sub = trimmed
                .first()
                .is_some_and(|p| p.eq_ignore_ascii_case("appdata"))
                && trimmed.get(1).is_some_and(|p| {
                    p.eq_ignore_ascii_case("roaming")
                        || p.eq_ignore_ascii_case("local")
                        || p.eq_ignore_ascii_case("locallow")
                });
            let is_my_games = trimmed.first().is_some_and(|p| {
                p.eq_ignore_ascii_case("documents") || p.eq_ignore_ascii_case("my documents")
            }) && trimmed
                .get(1)
                .is_some_and(|p| p.eq_ignore_ascii_case("my games"));
            let base = if is_appdata_sub || is_my_games {
                3
            } else if trimmed.first().is_some_and(|p| {
                p.eq_ignore_ascii_case("appdata")
                    || p.eq_ignore_ascii_case("documents")
                    || p.eq_ignore_ascii_case("my documents")
                    || p.eq_ignore_ascii_case("saved games")
            }) {
                2
            } else {
                1
            };
            offset + base
        }
    }
}

/// Returns `true` when `rel_dir` is a known save folder name that may safely
/// roll up a single nested child subdirectory (e.g. `savedata/slot01` ->
/// `savedata`).
///
/// On shared prefix anchors (`UserProfile`, `ProgramData`, `ProgramFiles`,
/// `DriveCRoot`), directories sitting at `min_dir_depth` (such as
/// `Documents/SaveData`) are potential cross-game buckets and therefore MUST
/// NOT swallow a single child directory solely by name.
pub fn is_rollup_save_dir_name(anchor: SaveAnchor, rel_dir: &str) -> bool {
    if !is_known_save_dir_name(rel_dir) {
        return false;
    }
    if anchor == SaveAnchor::GameDir {
        return true;
    }
    let depth = rel_dir.split('/').filter(|s| !s.is_empty()).count();
    depth > min_dir_depth(anchor, rel_dir)
}

/// Normalizes a lowercased filename's extension for type-closure comparison:
/// pure-digit slot extensions (`.000`, `.001`, `.099`) share one equivalence
/// class, and extensionless files map to `""`.
pub fn ext_family_key(lower_name: &str) -> String {
    match lower_name.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() => {
            if ext.bytes().all(|b| b.is_ascii_digit()) {
                "<digits>".to_owned()
            } else {
                ext.to_owned()
            }
        }
        _ => String::new(),
    }
}

fn all_nonempty_subdirs_have_writes(
    host_parent: &Path,
    rel_parent: &str,
    active_lower: &HashSet<String>,
) -> bool {
    let Ok(entries) = fs::read_dir(host_parent) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            return false;
        };
        if is_link_or_reparse(&meta) || !meta.is_dir() {
            continue;
        }
        let is_nonempty = fs::read_dir(entry.path())
            .ok()
            .and_then(|mut iter| iter.next())
            .is_some();
        if !is_nonempty {
            continue;
        }
        let name = normalize_nfc(&entry.file_name().to_string_lossy());
        let child_prefix = format!("{rel_parent}/{name}/").to_ascii_lowercase();
        if !active_lower.iter().any(|p| p.starts_with(&child_prefix)) {
            return false;
        }
    }
    true
}

/// Returns `true` when `(anchor, rel_dir)` on disk satisfies all physical
/// safety invariants (`WINE-SES-16`, `HOST-SAVE-15`) and at least one
/// ownership principle (zero-risk provenance, explicit save-folder stem, or
/// multi-file write-type closure) to be promoted or consolidated as a
/// whole-directory save location.
pub fn is_safe_save_directory(
    anchor: SaveAnchor,
    rel_dir: &str,
    host_dir: &Path,
    active_rel_files: &HashSet<String>,
    dir_created: bool,
) -> bool {
    inspect_directory_safety(anchor, rel_dir, host_dir, active_rel_files, dir_created)
        == DirSafety::Safe
}

pub fn inspect_directory_safety(
    anchor: SaveAnchor,
    rel_dir: &str,
    host_dir: &Path,
    active_rel_files: &HashSet<String>,
    dir_created: bool,
) -> DirSafety {
    let depth = rel_dir.split('/').filter(|s| !s.is_empty()).count();
    let min_depth = min_dir_depth(anchor, rel_dir);
    if depth < min_depth {
        return DirSafety::Unsafe;
    }
    let Ok(meta) = fs::symlink_metadata(host_dir) else {
        return DirSafety::Unsafe;
    };
    if is_link_or_reparse(&meta) || !meta.is_dir() {
        return DirSafety::Unsafe;
    }

    let external_user_anchor = matches!(anchor, SaveAnchor::UserProfile | SaveAnchor::ProgramData);
    let shared_prefix_anchor = anchor != SaveAnchor::GameDir;
    let known_save_dir = is_known_save_dir_name(rel_dir);
    let active_lower: HashSet<String> = active_rel_files
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let dir_prefix = format!("{}/", rel_dir.to_ascii_lowercase());
    let written_in_dir = active_lower
        .iter()
        .filter(|p| p.starts_with(&dir_prefix))
        .count();
    let any_child_subdir_has_writes = active_lower.iter().any(|p| {
        p.strip_prefix(&dir_prefix)
            .is_some_and(|rest| rest.contains('/'))
    });

    // Reject directories containing unrelated non-empty subdirectories that
    // received no writes (e.g. `AppData/Roaming/Vendor` holding another title's
    // folder or `GameDir/data` holding untouched asset folders):
    // - Shared-prefix roots at `min_dir_depth` (e.g. `AppData/Roaming/Vendor`,
    //   `Documents/Vendor`, `ProgramData/Vendor`) NEVER swallow untouched
    //   sibling subdirectories because they are cross-game vendor buckets.
    // - Deeper `UserProfile`/`ProgramData` directories allow untouched sibling
    //   slot subdirectories when created at runtime, save-named, or another
    //   subdir was written.
    // - `GameDir` (and deeper `ProgramFiles`/`DriveCRoot`) allow untouched slot
    //   subdirs only when created at runtime, explicitly save-named, or part of
    //   a multi-file write that already touched a sibling subdir.
    let allow_untouched_subdirs = if shared_prefix_anchor && depth == min_depth {
        false
    } else if external_user_anchor {
        dir_created || known_save_dir || any_child_subdir_has_writes
    } else {
        dir_created || known_save_dir || (written_in_dir >= 2 && any_child_subdir_has_writes)
    };
    if !allow_untouched_subdirs
        && !all_nonempty_subdirs_have_writes(host_dir, rel_dir, &active_lower)
    {
        return DirSafety::Unsafe;
    }

    let mut active_ext_keys: HashSet<String> = HashSet::new();
    let mut active_raw_exts: HashSet<String> = HashSet::new();
    for p in active_lower.iter().filter(|p| p.starts_with(&dir_prefix)) {
        if let Some(file_name) = p.rsplit('/').next() {
            active_ext_keys.insert(ext_family_key(file_name));
            if let Some((_, ext)) = file_name.rsplit_once('.') {
                active_raw_exts.insert(ext.to_owned());
            }
        }
    }

    let mut stack: Vec<(PathBuf, String)> = vec![(host_dir.to_path_buf(), rel_dir.to_owned())];
    let mut visited = 0usize;
    let mut unwritten_files = 0usize;
    let mut all_unwritten_covered = true;
    let mut total_bytes = 0u64;
    let mut too_large = false;
    let mut truncated = false;

    while let Some((dir, rel_prefix)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            return DirSafety::Unsafe;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return DirSafety::Unsafe;
            };
            visited += 1;
            if visited > MAX_DIR_INSPECT_ENTRIES {
                truncated = true;
                break;
            }
            let Ok(file_meta) = fs::symlink_metadata(entry.path()) else {
                return DirSafety::Unsafe;
            };
            if is_link_or_reparse(&file_meta) {
                if cfg!(windows) {
                    return DirSafety::Unsafe;
                }
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let name_nfc = normalize_nfc(&name);
            let child_rel = format!("{rel_prefix}/{name_nfc}");
            if file_meta.is_dir() {
                stack.push((entry.path(), child_rel));
            } else if file_meta.is_file() {
                let lower = name_nfc.to_ascii_lowercase();
                if is_os_junk_filename(&lower) {
                    continue;
                }
                let ext = lower.rsplit_once('.').map(|(_, ext)| ext);
                if ext.is_some_and(is_transient_noise_ext) {
                    continue;
                }
                if ext.is_some_and(is_executable_or_system_ext) {
                    return DirSafety::Unsafe;
                }
                let len = file_meta.len();
                if !active_lower.contains(&child_rel.to_ascii_lowercase()) {
                    if ext.is_some_and(is_unwritten_asset_ext) {
                        return DirSafety::Unsafe;
                    }
                    if ext
                        .is_some_and(|e| is_unwritten_script_ext(e) && !active_raw_exts.contains(e))
                    {
                        return DirSafety::Unsafe;
                    }
                    if len > MAX_UNWRITTEN_FILE_BYTES {
                        return DirSafety::Unsafe;
                    }
                    unwritten_files += 1;
                    if !active_ext_keys.contains(&ext_family_key(&lower)) {
                        all_unwritten_covered = false;
                    }
                }
                total_bytes = total_bytes.saturating_add(len);
                if total_bytes > MAX_AUTO_DIR_BYTES {
                    too_large = true;
                }
            }
        }
        if truncated {
            break;
        }
    }

    if truncated {
        // An incomplete walk cannot prove Principle C type closure or absence of
        // executables beyond the inspection cap; only Principle A/B may surface a
        // `LargeDirectory` candidate.
        return if dir_created || external_user_anchor || known_save_dir {
            DirSafety::TooLarge
        } else {
            DirSafety::Unsafe
        };
    }

    let principle_a = dir_created || unwritten_files == 0 || external_user_anchor;
    let principle_b = known_save_dir;
    let principle_c = written_in_dir >= 2 && all_unwritten_covered;
    if !(principle_a || principle_b || principle_c) {
        return DirSafety::Unsafe;
    }

    if too_large {
        DirSafety::TooLarge
    } else {
        DirSafety::Safe
    }
}

/// Pure-Rust canonical NFC recomposition for the decomposed forms macOS/iOS
/// APFS produces (Japanese Hiragana/Katakana dakuten/handakuten and common
/// Latin combining marks). ASCII strings return unchanged in one pass.
pub fn normalize_nfc(input: &str) -> String {
    if input.is_ascii() {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(&next) = chars.peek()
            && let Some(composed) = compose_pair(ch, next)
        {
            chars.next();
            out.push(composed);
            continue;
        }
        out.push(ch);
    }
    out
}

fn compose_pair(base: char, mark: char) -> Option<char> {
    match mark {
        // Combining Katakana-Hiragana Voiced Sound Mark (dakuten)
        '\u{3099}' => match base {
            // Hiragana
            '\u{3046}' => Some('\u{3094}'), // う -> ゔ
            '\u{304B}' | '\u{304D}' | '\u{304F}' | '\u{3051}' | '\u{3053}' // か-こ
            | '\u{3055}' | '\u{3057}' | '\u{3059}' | '\u{305B}' | '\u{305D}' // さ-そ
            | '\u{305F}' | '\u{3061}' | '\u{3064}' | '\u{3066}' | '\u{3068}' // た-と
            | '\u{306F}' | '\u{3072}' | '\u{3075}' | '\u{3078}' | '\u{307B}' // は-ほ
            | '\u{309D}' => char::from_u32(base as u32 + 1), // ゝ -> ゞ
            // Katakana
            '\u{30A6}' => Some('\u{30F4}'), // ウ -> ヴ
            '\u{30EF}' => Some('\u{30F7}'), // ワ -> ヷ
            '\u{30F0}' => Some('\u{30F8}'), // ヰ -> ヸ
            '\u{30F1}' => Some('\u{30F9}'), // ヱ -> ヹ
            '\u{30F2}' => Some('\u{30FA}'), // ヲ -> ヺ
            '\u{30AB}' | '\u{30AD}' | '\u{30AF}' | '\u{30B1}' | '\u{30B3}' // カ-コ
            | '\u{30B5}' | '\u{30B7}' | '\u{30B9}' | '\u{30BB}' | '\u{30BD}' // サ-ソ
            | '\u{30BF}' | '\u{30C1}' | '\u{30C4}' | '\u{30C6}' | '\u{30C8}' // タ-ト
            | '\u{30CF}' | '\u{30D2}' | '\u{30D5}' | '\u{30D8}' | '\u{30DB}' // ハ-ホ
            | '\u{30FD}' => char::from_u32(base as u32 + 1), // ヽ -> ヾ
            _ => None,
        },
        // Combining Katakana-Hiragana Semi-Voiced Sound Mark (handakuten)
        '\u{309A}' => match base {
            '\u{306F}' | '\u{3072}' | '\u{3075}' | '\u{3078}' | '\u{307B}' // は-ほ -> ぱ-ぽ
            | '\u{30CF}' | '\u{30D2}' | '\u{30D5}' | '\u{30D8}' | '\u{30DB}' // ハ-ホ -> パ-ポ
                => char::from_u32(base as u32 + 2),
            _ => None,
        },
        // Common Latin NFD combining marks
        '\u{0300}' => match base {
            'A' => Some('À'),
            'E' => Some('È'),
            'I' => Some('Ì'),
            'O' => Some('Ò'),
            'U' => Some('Ù'),
            'a' => Some('à'),
            'e' => Some('è'),
            'i' => Some('ì'),
            'o' => Some('ò'),
            'u' => Some('ù'),
            _ => None,
        },
        '\u{0301}' => match base {
            'A' => Some('Á'),
            'E' => Some('É'),
            'I' => Some('Í'),
            'O' => Some('Ó'),
            'U' => Some('Ú'),
            'Y' => Some('Ý'),
            'a' => Some('á'),
            'e' => Some('é'),
            'i' => Some('í'),
            'o' => Some('ó'),
            'u' => Some('ú'),
            'y' => Some('ý'),
            _ => None,
        },
        '\u{0302}' => match base {
            'A' => Some('Â'),
            'E' => Some('Ê'),
            'I' => Some('Î'),
            'O' => Some('Ô'),
            'U' => Some('Û'),
            'a' => Some('â'),
            'e' => Some('ê'),
            'i' => Some('î'),
            'o' => Some('ô'),
            'u' => Some('û'),
            _ => None,
        },
        '\u{0303}' => match base {
            'A' => Some('Ã'),
            'N' => Some('Ñ'),
            'O' => Some('Õ'),
            'a' => Some('ã'),
            'n' => Some('ñ'),
            'o' => Some('õ'),
            _ => None,
        },
        '\u{0308}' => match base {
            'A' => Some('Ä'),
            'E' => Some('Ë'),
            'I' => Some('Ï'),
            'O' => Some('Ö'),
            'U' => Some('Ü'),
            'a' => Some('ä'),
            'e' => Some('ë'),
            'i' => Some('ï'),
            'o' => Some('ö'),
            'u' => Some('ü'),
            'y' => Some('ÿ'),
            _ => None,
        },
        '\u{030A}' => match base {
            'A' => Some('Å'),
            'a' => Some('å'),
            _ => None,
        },
        '\u{0327}' => match base {
            'C' => Some('Ç'),
            'c' => Some('ç'),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn unique_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "adv-saves-policy-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    // spec: WINE-SES-16, HOST-SAVE-15
    #[test]
    fn reference_dirs_are_excluded_while_real_save_dirs_match() {
        assert!(is_known_save_dir_name("savedata"));
        assert!(is_known_save_dir_name("汉化存档"));
        assert!(is_known_save_dir_name("セーブデータ"));
        assert!(!is_known_save_dir_name("全CG存档"));
        assert!(!is_known_save_dir_name("FullCG_SaveData"));
        assert!(!is_known_save_dir_name("savedata_backup"));
        assert!(!is_known_save_dir_name("クリアセーブ"));
        assert!(is_known_save_dir_name("Documents/Studio/Clear/savedata"));
    }

    // spec: WINE-SES-16, HOST-SAVE-15
    #[test]
    fn directory_safety_accepts_custom_engine_extensions_and_rejects_mixed_dirs() {
        let root = unique_dir("safety");
        let saved = root.join("Saved Games").join("Studio").join("Title");
        fs::create_dir_all(&saved).unwrap();
        for name in [
            "MessageFlag.dat",
            "Save000",
            "Save000GS",
            "Save001.png",
            "Resume.TitleSave-Custom",
            "Save001.TitleSave-Custom",
        ] {
            fs::write(saved.join(name), b"save").unwrap();
        }
        let active = HashSet::from([
            "Saved Games/Studio/Title/MessageFlag.dat".to_owned(),
            "Saved Games/Studio/Title/Save000".to_owned(),
            "Saved Games/Studio/Title/Save000GS".to_owned(),
        ]);
        assert!(is_safe_save_directory(
            SaveAnchor::UserProfile,
            "Saved Games/Studio/Title",
            &saved,
            &active,
            false,
        ));

        fs::write(saved.join("tool.exe"), b"MZ").unwrap();
        assert!(!is_safe_save_directory(
            SaveAnchor::UserProfile,
            "Saved Games/Studio/Title",
            &saved,
            &active,
            false,
        ));

        let mixed = root.join("chapter");
        fs::create_dir_all(&mixed).unwrap();
        fs::write(mixed.join("slot.sav"), b"save").unwrap();
        fs::write(mixed.join("unrelated.dat"), b"other").unwrap();
        assert!(!is_safe_save_directory(
            SaveAnchor::GameDir,
            "chapter",
            &mixed,
            &HashSet::from(["chapter/slot.sav".to_owned()]),
            false,
        ));
        let _ = fs::remove_dir_all(root);
    }

    // spec: WINE-SES-16
    #[test]
    fn nfc_composes_japanese_dakuten_and_latin_marks() {
        assert_eq!(normalize_nfc("セ\u{30FC}フ\u{3099}"), "セーブ");
        assert_eq!(normalize_nfc("Cafe\u{0301}"), "Café");
        assert_eq!(normalize_nfc("savedata/slot01.sav"), "savedata/slot01.sav");
    }
}
