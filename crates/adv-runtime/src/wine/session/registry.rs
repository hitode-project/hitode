//! Registry restoration for games that ship `.reg` or `.bat` setup files.
//!
//! `.reg` files are parsed directly and written to the live Wine server through
//! `adv_nt::registry::Client`, normalizing 64-bit `WOW6432Node` paths onto
//! Hitode's 32-bit (`win32`) prefix. `.bat` / `.cmd` scripts run as programs
//! (WINE-SES-11): Wine's `cmd.exe` reads a copy with common UAC elevation and
//! `pause` steps neutralized, so the original file stays untouched. A
//! [`RegistryWatch`] taken before the run mirrors the `WOW6432Node` keys it
//! wrote on a win32 prefix to the 32-bit `SOFTWARE` tree afterwards.
use super::*;
use adv_nt::registry::{Client as RegistryClient, TreeSnapshot};
use adv_os::nls::Codec;
use std::collections::BTreeSet;

pub(super) const WOW64_ROOT: &str = r"\Registry\Machine\Software\WOW6432Node";
const MACHINE: &str = r"\Registry\Machine\";
pub(super) const SOFTWARE_ROOT: &str = r"\Registry\Machine\Software";

/// Summary of a completed registry restore operation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegistryReport {
    /// Registry values or keys written, deleted, or observed as changed.
    pub entries: usize,
    /// Those of the entries that the 32-bit view of `HKLM\Software` holds.
    pub normalized_wow64: usize,
}

/// One portable registry value captured from a save-tracked key tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryValue {
    pub name: String,
    pub kind: u32,
    pub data: Vec<u8>,
}

/// Portable registry subtree keyed by relative subkey path (`""` for the root).
pub type RegistryTree = BTreeMap<String, Vec<RegistryValue>>;

/// Decodes raw bytes as UTF-8 when valid, otherwise using Windows `codepage`
/// (e.g. 932 Shift-JIS, 936 GBK, 950 Big5, 1252 Latin-1).
pub fn decode_codepage_text(bytes: &[u8], codepage: u32) -> String {
    decode_text(bytes, codepage)
}

/// Validates that `logical` names a safe, non-system vendor subtree under
/// `HKCU\Software\<vendor>` or `HKLM\Software\<vendor>`.
pub fn validate_save_registry_root(logical: &str) -> Option<(bool, String)> {
    save_registry_root(logical, PrefixArch::Win32)
}

fn save_registry_root(logical: &str, arch: PrefixArch) -> Option<(bool, String)> {
    let parts: Vec<&str> = logical.split('\\').filter(|p| !p.is_empty()).collect();
    if parts.len() < 3 {
        return None;
    }
    let is_hkcu = if parts[0].eq_ignore_ascii_case("hkcu")
        || parts[0].eq_ignore_ascii_case("hkey_current_user")
    {
        true
    } else if parts[0].eq_ignore_ascii_case("hklm")
        || parts[0].eq_ignore_ascii_case("hkey_local_machine")
    {
        false
    } else {
        return None;
    };
    if !parts[1].eq_ignore_ascii_case("software") {
        return None;
    }
    let first_sub =
        if !is_hkcu && arch == PrefixArch::Win64 && parts[2].eq_ignore_ascii_case("WOW6432Node") {
            *parts.get(3)?
        } else {
            parts[2]
        };
    if SKIPPED_SOFTWARE_SUBKEYS
        .iter()
        .any(|skip| first_sub.eq_ignore_ascii_case(skip))
    {
        return None;
    }
    Some((is_hkcu, parts[2..].join("\\")))
}

/// Maps a validated portable save registry root to the single NT registry key
/// path it owns on a Win64 prefix.
///
/// Legacy 32-bit save sets record plain `HKLM\Software\<vendor>` names from
/// before every prefix was Win64; for a 32-bit program (`narrow == true`),
/// those map consistently to the 32-bit WOW64 view across export, clear, and
/// restore, avoiding stale native-view shadowing or implicit dual-writes.
fn save_registry_nt_path(logical: &str, user_key: &str, narrow: bool) -> Option<(bool, String)> {
    let (is_hkcu, rest) = save_registry_root(logical, PrefixArch::Win64)?;
    let explicit_wow64 = !is_hkcu && is_wow64(&rest);
    let nt_path = if is_hkcu {
        format!("{user_key}\\Software\\{rest}")
    } else if narrow && !explicit_wow64 {
        format!("{WOW64_ROOT}\\{rest}")
    } else {
        format!("{SOFTWARE_ROOT}\\{rest}")
    };
    Some((explicit_wow64, nt_path))
}

/// Snapshots the requested portable `HKCU\Software\...` / `HKLM\Software\...`
/// subtrees from the host's live Wine server.
pub(super) fn export_trees(
    host: &mut Host,
    config: &Config<'_>,
    logical_keys: &[String],
) -> Result<BTreeMap<String, RegistryTree>, String> {
    if logical_keys.is_empty() {
        return Ok(BTreeMap::new());
    }
    host.serve(config, |socket, shared, time| {
        let (mut connection, _) = adv_nt::server::Connection::connect(socket, shared, time)
            .map_err(|e| format!("registry export connection: {e}"))?;
        let mut client = RegistryClient::new(&mut connection, shared, time);
        let user_key = client
            .user_key()
            .map_err(|e| format!("resolve user registry hive: {e:?}"))?;
        let narrow = runs_i386(config);
        let mut out = BTreeMap::new();
        for logical in logical_keys {
            let Some((_, nt_path)) = save_registry_nt_path(logical, &user_key, narrow) else {
                continue;
            };
            let snapshot = client
                .snapshot(&nt_path)
                .map_err(|e| format!("export registry {logical}: {e:?}"))?;
            if snapshot.is_empty() {
                continue;
            }
            let tree: RegistryTree = snapshot
                .into_iter()
                .map(|(subkey, vals)| {
                    let list = vals
                        .into_iter()
                        .map(|(name, (kind, data))| RegistryValue { name, kind, data })
                        .collect();
                    (subkey, list)
                })
                .collect();
            out.insert(logical.clone(), tree);
        }
        drop(connection);
        Ok(out)
    })
}

/// Records which 64-bit template the registry has.
const NATIVE_TEMPLATE: (&str, &str) = (r"\Registry\Machine\Software\Wine\Hitode", "Win64Template");

/// Adds the 64-bit keys of an installation's template that the running
/// registry lacks. A prefix made without the 64-bit half has those that both
/// halves share; the rest, such as 64-bit type libraries, come with it. Keys
/// that exist keep their values.
pub(super) fn seed_native(
    template: &Path,
    socket: &Path,
    shared: &mut Shared,
    time: Time,
) -> Result<(), String> {
    let path = template.join("system.reg");
    let hive = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mark = adv_nt::identity::fnv1a64(&hive).to_le_bytes();
    let (mut connection, _) =
        adv_nt::server::Connection::connect(socket, shared, time).map_err(|e| e.to_string())?;
    let mut client = RegistryClient::new(&mut connection, shared, time);
    let (key, name) = NATIVE_TEMPLATE;
    let known = client.snapshot(key).map_err(|e| format!("{key}: {e:?}"))?;
    if known
        .get("")
        .and_then(|values| values.get(name))
        .is_some_and(|(_, data)| data == &mark)
    {
        return Ok(());
    }
    for (path, values) in migration::native_keys(&hive) {
        let path = format!(r"\Registry\Machine\{path}");
        let fail = |e| format!("{path}: {e:?}");
        if client.has_key(&path).map_err(fail)? {
            continue;
        }
        client.create_key(&path).map_err(fail)?;
        for (name, kind, data) in values {
            client
                .set_value(&path, &name, kind as i32, &data)
                .map_err(fail)?;
        }
    }
    const REG_BINARY: i32 = 3;
    client
        .set_value(key, name, REG_BINARY, &mark)
        .map_err(|e| format!("{key}: {e:?}"))
}

/// Replaces `managed_roots` in the host's Wine prefix with `trees`, leaving all
/// unrelated and system registry subtrees untouched.
pub(super) fn restore_trees(
    host: &mut Host,
    config: &Config<'_>,
    managed_roots: &[String],
    trees: &BTreeMap<String, RegistryTree>,
) -> Result<usize, String> {
    if managed_roots.is_empty() && trees.is_empty() {
        return Ok(0);
    }
    host.serve(config, |socket, shared, time| {
        let (mut connection, _) = adv_nt::server::Connection::connect(socket, shared, time)
            .map_err(|e| format!("registry restore connection: {e}"))?;
        let mut client = RegistryClient::new(&mut connection, shared, time);
        let user_key = client
            .user_key()
            .map_err(|e| format!("resolve user registry hive: {e:?}"))?;

        let narrow = runs_i386(config);
        // 1. Delete existing managed subtrees before writing replacements.
        let mut to_clear: Vec<&String> = managed_roots.iter().collect();
        for root in trees.keys() {
            if !to_clear
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(root))
            {
                to_clear.push(root);
            }
        }
        let mut cleared_paths = BTreeSet::new();
        for logical in to_clear.iter().copied() {
            let Some((_, nt_path)) = save_registry_nt_path(logical, &user_key, narrow) else {
                continue;
            };
            if !cleared_paths.insert(nt_path.to_ascii_lowercase()) {
                continue;
            }
            if !is_protected_root(&nt_path, &user_key) {
                client
                    .delete_key_tree(&nt_path)
                    .map_err(|e| format!("clear registry {logical}: {e:?}"))?;
            }
        }

        // 2. Materialize target subtrees deterministically. Each logical key
        // writes only its single mapped view (never implicitly dual-writing).
        // When both a legacy plain key and an explicit WOW6432Node key map to
        // the same WOW64 subtree, the explicit key runs last and replaces it.
        let mut written = 0usize;
        let mut wanted: Vec<_> = trees
            .iter()
            .filter_map(|(logical, tree)| {
                let (explicit, nt_path) = save_registry_nt_path(logical, &user_key, narrow)?;
                Some((explicit, nt_path, logical, tree))
            })
            .collect();
        wanted.sort_by_key(|(explicit, ..)| *explicit);
        let mut written_paths = BTreeSet::new();
        for (explicit, base_nt, logical, tree) in wanted {
            let canonical = base_nt.to_ascii_lowercase();
            if explicit
                && !written_paths.insert(canonical.clone())
                && !is_protected_root(&base_nt, &user_key)
            {
                client
                    .delete_key_tree(&base_nt)
                    .map_err(|e| format!("clear registry {logical}: {e:?}"))?;
            } else {
                written_paths.insert(canonical);
            }
            for (subkey, values) in tree {
                let full_nt = if subkey.is_empty() {
                    base_nt.clone()
                } else {
                    format!("{base_nt}\\{subkey}")
                };
                client
                    .create_key(&full_nt)
                    .map_err(|e| format!("create registry {logical}\\{subkey}: {e:?}"))?;
                for val in values {
                    client
                        .set_value(&full_nt, &val.name, val.kind as i32, &val.data)
                        .map_err(|e| {
                            format!("write registry {logical}\\{subkey}\\{}: {e:?}", val.name)
                        })?;
                }
                written += values.len().max(1);
            }
        }
        drop(connection);
        Ok(written)
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RegAction {
    CreateKey {
        path: String,
    },
    DeleteKey {
        path: String,
    },
    SetValue {
        key: String,
        name: String,
        kind: i32,
        data: Vec<u8>,
    },
    DeleteValue {
        key: String,
        name: String,
    },
}

fn codepage_for_locale(locale: u32) -> u32 {
    match locale {
        0x411 => 932,
        0x804 => 936,
        0x404 => 950,
        _ => 1252,
    }
}

fn is_wow64(rest: &str) -> bool {
    let first = rest.split('\\').next().unwrap_or_default();
    first.eq_ignore_ascii_case("WOW6432Node")
}

fn is_wow64_path(path: &str) -> bool {
    path.get(..SOFTWARE_ROOT.len())
        .is_some_and(|root| root.eq_ignore_ascii_case(SOFTWARE_ROOT))
        && is_wow64(path[SOFTWARE_ROOT.len()..].trim_start_matches('\\'))
}

/// Whether the session's program is a 32-bit one, whose plain keys name the
/// 32-bit view.
fn runs_i386(config: &Config<'_>) -> bool {
    let machine = config.exe.and_then(|exe| {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(exe).ok()?;
        let mut dos = [0u8; 0x40];
        file.read_exact(&mut dos).ok()?;
        if &dos[..2] != b"MZ" {
            return None;
        }
        let at = u32::from_le_bytes(dos[0x3c..0x40].try_into().ok()?);
        file.seek(SeekFrom::Start(u64::from(at))).ok()?;
        let mut pe = [0u8; 6];
        file.read_exact(&mut pe).ok()?;
        let machine = pe.strip_prefix(b"PE\0\0")?;
        Some(u16::from_le_bytes(machine.try_into().ok()?))
    });
    machine == Some(0x14c)
}

/// Whether `path` names a script `cmd.exe` runs.
pub(super) fn is_script(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
}

/// The registry before a script ran, to settle what it wrote afterwards.
pub struct RegistryWatch(WatchedSnapshot);

pub(super) fn watch(host: &mut Host, config: &Config<'_>) -> Result<RegistryWatch, String> {
    host.serve(config, |socket, shared, time| {
        snapshot_watched(socket, shared, time)
    })
    .map(RegistryWatch)
}

pub(super) fn settle(
    host: &mut Host,
    config: &Config<'_>,
    watch: &RegistryWatch,
) -> Result<RegistryReport, String> {
    host.serve(config, |socket, shared, time| {
        sync_and_count(socket, shared, time, &watch.0)
    })
}

/// Imports a `.reg` file into the host's shared Wine prefix.
pub(super) fn import_reg(
    host: &mut Host,
    config: &Config<'_>,
    file: &Path,
) -> Result<RegistryReport, String> {
    if !file.is_file() {
        return Err(format!("registry file not found: {}", file.display()));
    }
    let raw = std::fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let codepage = codepage_for_locale(config.locale);
    host.serve(config, |socket, shared, time| {
        let actions = parse_reg(&raw, codepage)?;
        let (mut connection, _) = adv_nt::server::Connection::connect(socket, shared, time)
            .map_err(|e| format!("registry connection: {e}"))?;
        let mut client = RegistryClient::new(&mut connection, shared, time);
        let user_key = client
            .user_key()
            .map_err(|e| format!("resolve user registry hive: {e:?}"))?;

        // A file made for a 32-bit program names keys as that program does.
        let narrow = runs_i386(config);
        let resolve = |path: &str| {
            let path = resolve_nt_path(path, &user_key)?;
            let own = path
                .strip_prefix(MACHINE)
                .filter(|_| narrow)
                .and_then(migration::wow64_key);
            Some(own.map_or(path, |key| format!("{MACHINE}{key}")))
        };
        let mut report = RegistryReport::default();
        let mut keys_with_values = BTreeSet::new();
        for action in &actions {
            if let RegAction::SetValue { key, .. } | RegAction::DeleteValue { key, .. } = action {
                keys_with_values.insert(key.to_ascii_lowercase());
            }
        }

        for action in actions {
            match action {
                RegAction::CreateKey { path } => {
                    let Some(nt_path) = resolve(&path) else {
                        continue;
                    };
                    client
                        .create_key(&nt_path)
                        .map_err(|e| format!("create key {path}: {e:?}"))?;
                    // Count empty keys only; keys with values count their values instead.
                    if !keys_with_values.contains(&path.to_ascii_lowercase()) {
                        report.entries += 1;
                        if is_wow64_path(&nt_path) {
                            report.normalized_wow64 += 1;
                        }
                    }
                }
                RegAction::DeleteKey { path } => {
                    let Some(nt_path) = resolve(&path) else {
                        continue;
                    };
                    if is_protected_root(&nt_path, &user_key) {
                        continue;
                    }
                    if client
                        .delete_key_tree(&nt_path)
                        .map_err(|e| format!("delete key {path}: {e:?}"))?
                    {
                        report.entries += 1;
                    }
                }
                RegAction::SetValue {
                    key,
                    name,
                    kind,
                    data,
                } => {
                    let Some(nt_path) = resolve(&key) else {
                        continue;
                    };
                    client
                        .set_value(&nt_path, &name, kind, &data)
                        .map_err(|e| format!("set value {key}\\{name}: {e:?}"))?;
                    report.entries += 1;
                    if is_wow64_path(&nt_path) {
                        report.normalized_wow64 += 1;
                    }
                }
                RegAction::DeleteValue { key, name } => {
                    let Some(nt_path) = resolve(&key) else {
                        continue;
                    };
                    if client
                        .delete_value(&nt_path, &name)
                        .map_err(|e| format!("delete value {key}\\{name}: {e:?}"))?
                    {
                        report.entries += 1;
                    }
                }
            }
        }
        drop(connection);
        Ok(report)
    })
}

struct WatchedSnapshot {
    wow64_vendor: BTreeMap<String, TreeSnapshot>,
    hklm_vendor: BTreeMap<String, TreeSnapshot>,
    hkcu_vendor: BTreeMap<String, TreeSnapshot>,
}

pub(super) const SKIPPED_SOFTWARE_SUBKEYS: &[&str] = &[
    "classes",
    "clients",
    "microsoft",
    "odbc",
    "policies",
    "registeredapplications",
    "wine",
    "wow6432node",
];

fn snapshot_watched(
    socket: &Path,
    shared: &mut Shared,
    time: Time,
) -> Result<WatchedSnapshot, String> {
    let (mut connection, _) = adv_nt::server::Connection::connect(socket, shared, time)
        .map_err(|e| format!("registry snapshot: {e}"))?;
    let mut client = RegistryClient::new(&mut connection, shared, time);
    let user_key = client.user_key().map_err(|e| format!("user key: {e:?}"))?;
    let wow64_vendor = snapshot_filtered_software(&mut client, WOW64_ROOT)?;
    let hklm_vendor = snapshot_filtered_software(&mut client, SOFTWARE_ROOT)?;
    let hkcu_vendor = snapshot_filtered_software(&mut client, &format!(r"{user_key}\Software"))?;
    drop(connection);
    Ok(WatchedSnapshot {
        wow64_vendor,
        hklm_vendor,
        hkcu_vendor,
    })
}

fn snapshot_filtered_software(
    client: &mut RegistryClient<'_>,
    root: &str,
) -> Result<BTreeMap<String, TreeSnapshot>, String> {
    let mut result = BTreeMap::new();
    let subkeys = client
        .subkeys(root)
        .map_err(|e| format!("enum {root}: {e:?}"))?;
    for sub in subkeys {
        if SKIPPED_SOFTWARE_SUBKEYS
            .iter()
            .any(|skip| sub.eq_ignore_ascii_case(skip))
        {
            continue;
        }
        let path = format!("{root}\\{sub}");
        let tree = client
            .snapshot(&path)
            .map_err(|e| format!("snapshot {path}: {e:?}"))?;
        result.insert(sub.to_ascii_lowercase(), tree);
    }
    Ok(result)
}

fn diff_tree_count(before: &TreeSnapshot, after: &TreeSnapshot) -> usize {
    let mut changed = 0usize;
    for (subkey, values) in after {
        let prev = before.get(subkey);
        let mut sub_changed = 0usize;
        for (name, entry) in values {
            if prev.and_then(|p| p.get(name)) != Some(entry) {
                sub_changed += 1;
            }
        }
        if sub_changed > 0 {
            changed += sub_changed;
        } else if prev.is_none() && values.is_empty() {
            changed += 1;
        }
    }
    changed
}

fn diff_vendor_maps(
    before: &BTreeMap<String, TreeSnapshot>,
    after: &BTreeMap<String, TreeSnapshot>,
) -> usize {
    let empty = TreeSnapshot::new();
    let mut changed = 0usize;
    for (vendor, after_tree) in after {
        let before_tree = before.get(vendor).unwrap_or(&empty);
        changed += diff_tree_count(before_tree, after_tree);
    }
    changed
}

fn sync_and_count(
    socket: &Path,
    shared: &mut Shared,
    time: Time,
    before: &WatchedSnapshot,
) -> Result<RegistryReport, String> {
    let (mut connection, _) = adv_nt::server::Connection::connect(socket, shared, time)
        .map_err(|e| format!("registry sync: {e}"))?;
    let mut client = RegistryClient::new(&mut connection, shared, time);
    let user_key = client.user_key().map_err(|e| format!("user key: {e:?}"))?;
    let after_wow64 = snapshot_filtered_software(&mut client, WOW64_ROOT)?;
    let after_hklm = snapshot_filtered_software(&mut client, SOFTWARE_ROOT)?;
    let after_hkcu = snapshot_filtered_software(&mut client, &format!(r"{user_key}\Software"))?;
    drop(connection);
    let normalized_wow64 = diff_vendor_maps(&before.wow64_vendor, &after_wow64);
    Ok(RegistryReport {
        entries: normalized_wow64
            + diff_vendor_maps(&before.hklm_vendor, &after_hklm)
            + diff_vendor_maps(&before.hkcu_vendor, &after_hkcu),
        normalized_wow64,
    })
}

fn decode_text(bytes: &[u8], codepage: u32) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_be_bytes(pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    let codec = Codec::new(codepage);
    let units = codec.to_utf16(codepage, bytes);
    String::from_utf16_lossy(&units)
}

fn encode_utf16_nul(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((text.len() + 1) * 2);
    for unit in text.encode_utf16().chain([0]) {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

fn parse_reg(bytes: &[u8], codepage: u32) -> Result<Vec<RegAction>, String> {
    let text = decode_text(bytes, codepage);
    let raw_lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut index = 0;
    while index < raw_lines.len() {
        let trimmed = raw_lines[index].trim();
        if trimmed.is_empty() || trimmed.starts_with(';') {
            index += 1;
            continue;
        }
        break;
    }
    let Some(&header) = raw_lines.get(index) else {
        return Err("empty registry file".into());
    };
    let header_trimmed = header.trim();
    let is_v4 = if header_trimmed.eq_ignore_ascii_case("Windows Registry Editor Version 5.00") {
        false
    } else if header_trimmed.eq_ignore_ascii_case("REGEDIT4") {
        true
    } else {
        return Err("not a Windows registry (.reg) file".into());
    };
    index += 1;

    // Join backslash line continuations used by long hex values.
    let mut lines: Vec<String> = Vec::new();
    while index < raw_lines.len() {
        let mut line = raw_lines[index].to_owned();
        index += 1;
        while !line.trim_start().starts_with('[')
            && !line.trim_start().starts_with(';')
            && line.contains('=')
            && !line.trim_end().ends_with('"')
            && line.trim_end().ends_with('\\')
            && index < raw_lines.len()
        {
            let trimmed_len = line.trim_end().len();
            line.truncate(trimmed_len - 1);
            line.push_str(raw_lines[index].trim_start());
            index += 1;
        }
        lines.push(line);
    }

    let mut actions = Vec::new();
    let mut current_key: Option<String> = None;
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(';') {
            continue;
        }
        if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if let Some(removed) = inner.strip_prefix('-') {
                actions.push(RegAction::DeleteKey {
                    path: normalize_key_path(removed.trim()),
                });
                current_key = None;
            } else {
                let path = normalize_key_path(inner.trim());
                actions.push(RegAction::CreateKey { path: path.clone() });
                current_key = Some(path);
            }
            continue;
        }
        let Some(ref key) = current_key else {
            continue;
        };
        let Some((name, rhs)) = split_reg_assignment(trimmed) else {
            continue;
        };
        if rhs == "-" {
            actions.push(RegAction::DeleteValue {
                key: key.clone(),
                name,
            });
            continue;
        }
        let (kind, data) = parse_reg_value(rhs, is_v4, codepage)?;
        actions.push(RegAction::SetValue {
            key: key.clone(),
            name,
            kind,
            data,
        });
    }
    Ok(actions)
}

fn split_reg_assignment(line: &str) -> Option<(String, &str)> {
    if let Some(rest) = line.strip_prefix('@') {
        let rest = rest.trim_start();
        let rhs = rest.strip_prefix('=')?.trim();
        return Some((String::new(), rhs));
    }
    if !line.starts_with('"') {
        return None;
    }
    let (name, rest) = parse_quoted_string(line)?;
    let rhs = rest.trim_start().strip_prefix('=')?.trim();
    Some((name, rhs))
}

fn parse_quoted_string(input: &str) -> Option<(String, &str)> {
    let bytes = input.as_bytes();
    if *bytes.first()? != b'"' {
        return None;
    }
    let mut out = String::new();
    let mut chars = input[1..].char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '\\' => {
                if let Some((_, escaped)) = chars.next() {
                    out.push(escaped);
                } else {
                    out.push('\\');
                }
            }
            '"' => {
                return Some((out, &input[1 + idx + 1..]));
            }
            other => out.push(other),
        }
    }
    None
}

fn parse_reg_value(rhs: &str, is_v4: bool, codepage: u32) -> Result<(i32, Vec<u8>), String> {
    if rhs.starts_with('"') {
        let (text, _) = parse_quoted_string(rhs)
            .ok_or_else(|| format!("unterminated registry string: {rhs}"))?;
        return Ok((1, encode_utf16_nul(&text)));
    }
    let lower = rhs.to_ascii_lowercase();
    if let Some(hex_digits) = lower.strip_prefix("dword:") {
        let value = u32::from_str_radix(hex_digits.trim(), 16)
            .map_err(|_| format!("invalid dword value: {rhs}"))?;
        return Ok((4, value.to_le_bytes().to_vec()));
    }
    if let Some(hex_body) = lower.strip_prefix("hex:") {
        let bytes = parse_hex_bytes(hex_body)?;
        return Ok((3, bytes));
    }
    if let Some(rest) = lower.strip_prefix("hex(")
        && let Some((type_hex, hex_body)) = rest.split_once("):")
    {
        let kind = u32::from_str_radix(type_hex.trim(), 16)
            .map_err(|_| format!("invalid hex type: {rhs}"))? as i32;
        let bytes = parse_hex_bytes(hex_body)?;
        if is_v4 && matches!(kind, 2 | 7) {
            // REGEDIT4 encodes REG_EXPAND_SZ (2) and REG_MULTI_SZ (7) in ANSI.
            return Ok((kind, ansi_bytes_to_utf16le(&bytes, codepage)));
        }
        return Ok((kind, bytes));
    }
    Err(format!("unsupported registry value: {rhs}"))
}

fn parse_hex_bytes(body: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for part in body.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let byte = u8::from_str_radix(part, 16).map_err(|_| format!("invalid hex byte: {part}"))?;
        out.push(byte);
    }
    Ok(out)
}

fn ansi_bytes_to_utf16le(bytes: &[u8], codepage: u32) -> Vec<u8> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let codec = Codec::new(codepage);
    let mut out = Vec::with_capacity(bytes.len() * 2);
    let segments: Vec<&[u8]> = bytes.split(|&b| b == 0).collect();
    for (index, segment) in segments.iter().enumerate() {
        if !segment.is_empty() {
            for unit in codec.to_utf16(codepage, segment) {
                out.extend_from_slice(&unit.to_le_bytes());
            }
        }
        if index + 1 < segments.len() {
            out.extend_from_slice(&0u16.to_le_bytes());
        }
    }
    out
}

/// Normalizes `HKEY_LOCAL_MACHINE\SOFTWARE\WOW6432Node\<subpath>` onto 32-bit
/// `HKEY_LOCAL_MACHINE\SOFTWARE\<subpath>` for Hitode's `win32` Wine prefix.
fn normalize_key_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('\\').filter(|p| !p.is_empty()).collect();
    parts.join("\\")
}

fn resolve_nt_path(path: &str, user_key: &str) -> Option<String> {
    let (root, rest) = match path.split_once('\\') {
        Some((root, rest)) => (root, Some(rest)),
        None => (path, None),
    };
    let base = if root.eq_ignore_ascii_case("HKEY_LOCAL_MACHINE")
        || root.eq_ignore_ascii_case("HKLM")
    {
        r"\Registry\Machine".to_owned()
    } else if root.eq_ignore_ascii_case("HKEY_CURRENT_USER") || root.eq_ignore_ascii_case("HKCU") {
        user_key.to_owned()
    } else if root.eq_ignore_ascii_case("HKEY_CLASSES_ROOT") || root.eq_ignore_ascii_case("HKCR") {
        r"\Registry\Machine\Software\Classes".to_owned()
    } else if root.eq_ignore_ascii_case("HKEY_USERS") || root.eq_ignore_ascii_case("HKU") {
        r"\Registry\User".to_owned()
    } else if root.eq_ignore_ascii_case("HKEY_CURRENT_CONFIG") || root.eq_ignore_ascii_case("HKCC")
    {
        r"\Registry\Machine\System\CurrentControlSet\Hardware Profiles\Current".to_owned()
    } else {
        return None;
    };
    Some(match rest {
        Some(rest) if !rest.is_empty() => format!("{base}\\{rest}"),
        _ => base,
    })
}

fn is_protected_root(nt_path: &str, user_key: &str) -> bool {
    let lower = nt_path.to_ascii_lowercase();
    let user_lower = user_key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        r"\registry\machine"
            | r"\registry\machine\software"
            | r"\registry\machine\software\classes"
            | r"\registry\machine\software\wow6432node"
            | r"\registry\machine\system"
            | r"\registry\user"
    ) || lower == user_lower
        || lower == format!(r"{user_lower}\software")
}

/// Neutralizes the pauses and the Windows UAC elevation boilerplate a script
/// carries for a console window and an administrator it does not need here.
pub(super) fn sanitize_batch(raw: &[u8], codepage: u32) -> Vec<u8> {
    let text = decode_text(raw, codepage);
    let mut out = String::with_capacity(text.len() + 64);
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        let cleaned = sanitize_batch_line(line);
        out.push_str(&cleaned);
        out.push_str("\r\n");
    }
    let codec = Codec::new(codepage);
    let units: Vec<u16> = out.encode_utf16().collect();
    codec.from_utf16(codepage, &units).0
}

fn sanitize_batch_line(line: &str) -> String {
    let trimmed = line.trim();
    let lower = trimmed.to_ascii_lowercase();

    // UAC self-elevation one-liners (very common in Chinese game rips).
    if lower.contains("mshta")
        && (lower.contains("vbscript") || lower.contains("shellexecute") || lower.contains("runas"))
    {
        return "rem [hitode] skipped elevation".into();
    }
    if lower.contains("powershell") && (lower.contains("runas") || lower.contains("-verb")) {
        return "rem [hitode] skipped elevation".into();
    }
    if lower.contains("getadmin.vbs") {
        return "rem [hitode] skipped elevation".into();
    }

    // Admin privilege checks whose failure jumps to a UACPrompt label.
    if (lower.contains("cacls.exe") || lower.contains("cacls ")) && lower.contains("config\\system")
        || lower.starts_with("fltmc")
        || lower.contains(" fltmc ")
        || lower.contains("net session")
    {
        return "ver >nul".into();
    }

    // Interactive pauses / waits.
    let without_at = lower.trim_start_matches('@').trim_start();
    if is_command(without_at, "pause") || is_command(without_at, "timeout") {
        return "rem [hitode] skipped pause".into();
    }

    // Strip trailing `& pause` or `&& pause` chained onto a real command.
    if let Some(pos) = find_trailing_pause(line) {
        return line[..pos].trim_end().to_owned();
    }

    line.to_owned()
}

fn is_command(lower_line: &str, name: &str) -> bool {
    match lower_line.strip_prefix(name) {
        None => false,
        Some(rest) => {
            rest.is_empty()
                || rest.starts_with(|c: char| {
                    c.is_ascii_whitespace() || matches!(c, '>' | '<' | '&' | '|')
                })
        }
    }
}

fn find_trailing_pause(line: &str) -> Option<usize> {
    let lower = line.to_ascii_lowercase();
    let idx = lower.rfind('&')?;
    let after = lower[idx + 1..].trim_start();
    if !is_command(after, "pause") {
        return None;
    }
    let start = if idx > 0 && lower.as_bytes()[idx - 1] == b'&' {
        idx - 1
    } else {
        idx
    };
    Some(start)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-SES-1, WINE-SES-11, WINE-SES-14
    #[test]
    fn unified_prefix_keeps_native_and_wow64_views_separate() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wine::session::registry::tests::unified_server",
                "--ignored",
            ])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    #[ignore = "one in-process Wine server per test process"]
    fn unified_server() {
        use std::fs;
        let root = std::env::temp_dir().join(format!("adv-unified-{}", std::process::id()));
        let dist = root.join("dist");
        let prefix_dir = root.join("prefix");
        let template = dist.join(TEMPLATE);
        for d in [MODULES, MODULES64, TEMPLATE, "share/wine/nls"] {
            fs::create_dir_all(dist.join(d)).unwrap();
        }
        for d in [MODULES, MODULES64] {
            fs::write(dist.join(d).join("ntdll.dll"), d).unwrap();
            fs::write(dist.join(d).join("dxgi.dll"), d).unwrap();
        }
        fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../vendor/wine/nls/l_intl.nls"
            ),
            dist.join("share/wine/nls/l_intl.nls"),
        )
        .unwrap();
        fs::write(template.join("links.tsv"), "").unwrap();
        for hive in HIVES {
            fs::write(
                template.join(hive),
                "WINE REGISTRY Version 2\n\n#arch=win32\n",
            )
            .unwrap();
        }
        fs::write(
            template.join("system.reg"),
            r#"WINE REGISTRY Version 2
#arch=win32

[Software\\Wow6432Node\\Migrated] 1
"Existing"=dword:00000003
"Conflict"=dword:00000005

[Software\\Migrated] 2
"Save"=dword:0000002a
"Conflict"=dword:00000004

[Software\\Classes\\Shared] 3
"Native"=dword:00000007
"#,
        )
        .unwrap();
        let config = Config {
            dist: &dist,
            prefix: &prefix_dir,
            drive: None,
            locale: 0x409,
            fonts: "",
            exe: None,
            width: 640,
            height: 480,
            jit: false,
            debug: "",
            stdout: None,
        };
        let mut host = Host::default();
        let (_, drive, lock) = host.prefix(&config).unwrap();
        // A same-process migration must fail even before the server starts.
        let error = std::thread::scope(|scope| {
            scope
                .spawn(|| migrate_prefix_to_win64(&prefix_dir, &dist))
                .join()
                .unwrap()
                .unwrap_err()
        });
        assert_eq!(error, "prefix preparation or migration in progress");
        assert_eq!(prefix_arch(&prefix_dir).unwrap(), PrefixArch::Win64);
        for directory in ["system32", "syswow64"] {
            assert_eq!(
                drive
                    .join("windows")
                    .join(directory)
                    .join("dxgi.dll")
                    .is_symlink(),
                cfg!(feature = "gpu")
            );
        }
        let devices = prefix_dir.join("dosdevices");
        let native = adv_nt::file::volume::Mounts::default();
        let mut wow = native.clone();
        wow.enable_wow64();
        for (mounts, directory, expected) in [
            (&native, "system32", MODULES64),
            (&wow, "SyStEm32", MODULES),
            (&wow, "sysnative", MODULES64),
        ] {
            let name: Vec<_> = format!(r"\??\C:\windows\{directory}\ntdll.dll")
                .encode_utf16()
                .collect();
            let resolved = mounts
                .lookup(&devices, &name)
                .unwrap_or_else(|| adv_nt::path::lookup(&devices, &name))
                .unwrap();
            let adv_nt::path::Lookup::Found(file) = resolved else {
                panic!("missing ntdll")
            };
            assert_eq!(fs::read_to_string(file).unwrap(), expected);
        }
        assert_eq!(
            adv_unix::builtin::system_directory(&drive),
            drive.join("windows/syswow64")
        );
        let mut clock = adv_machine::Clock::real();
        let wake = WakeEvent::new().unwrap();
        let mut shared = host
            .connect(&config, &mut clock, &wake, native, lock)
            .unwrap();
        let socket = shared.driver.borrow().server.socket_dir().unwrap();
        let time = Time::now(&mut clock);
        let before = snapshot_watched(&socket, &mut shared, time).unwrap();
        let (mut conn, first) = Connection::connect(&socket, &mut shared, time).unwrap();
        assert_eq!(first.machines, [0x8664, 0x14c]);
        let mut client = RegistryClient::new(&mut conn, &mut shared, time);
        let migrated = client.snapshot(&format!(r"{WOW64_ROOT}\Migrated")).unwrap();
        for (name, value) in [("Save", 42u32), ("Existing", 3), ("Conflict", 5)] {
            assert_eq!(migrated[""][name].1, value.to_le_bytes());
        }
        assert!(
            client
                .has_any_value(&format!(r"{SOFTWARE_ROOT}\Classes\Shared"))
                .unwrap()
        );
        assert!(
            !client
                .has_any_value(&format!(r"{WOW64_ROOT}\Classes\Shared"))
                .unwrap()
        );
        RegistryClient::new(&mut conn, &mut shared, time)
            .set_value(
                &format!(r"{WOW64_ROOT}\Studio"),
                "Save",
                4,
                &42u32.to_le_bytes(),
            )
            .unwrap();
        let report = sync_and_count(&socket, &mut shared, time, &before).unwrap();
        assert_eq!((report.entries, report.normalized_wow64), (1, 1));
        assert!(
            RegistryClient::new(&mut conn, &mut shared, time)
                .snapshot(&format!(r"{SOFTWARE_ROOT}\Studio"))
                .unwrap()
                .is_empty()
        );
        drop(conn);
        drop(shared);
        // Exercise the host registry APIs against the already connected server.
        host.finish_boot();
        for folder in ["Native", "Guest", "Icon", "Remove"] {
            fs::create_dir_all(drive.join("Apps").join(folder)).unwrap();
        }
        let file = root.join("installed.reg");
        fs::write(
            &file,
            r#"Windows Registry Editor Version 5.00
[HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\Native]
"InstallLocation"="C:\\Apps\\Native"
[HKLM\Software\Wow6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Guest]
"InstallLocation"="C:\\Apps\\Guest"
[HKLM\Software\Wow6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Shared]
"InstallLocation"="C:\\Apps\\Native"
[HKLM\Software\Wow6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Icon]
"DisplayIcon"="C:\\Apps\\Icon\\app.exe,0"
[HKLM\Software\Wow6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Remove]
"UninstallString"="C:\\Apps\\Remove\\remove.exe /quiet"
[HKLM\Software\Wow6432Node\Microsoft\Windows\CurrentVersion\Uninstall\System]
"InstallLocation"="C:\\Windows"
"#,
        )
        .unwrap();
        let report = host.import_registry(&config, &file).unwrap();
        assert_eq!((report.entries, report.normalized_wow64), (6, 5));
        let apps = host.installed(&config, &SessionOptions::default()).unwrap();
        let folders = drive.canonicalize().unwrap().join("Apps");
        assert_eq!(
            apps,
            ["Native", "Guest", "Icon", "Remove"].map(|name| Installed {
                name: name.to_owned(),
                folder: folders.join(name)
            })
        );
        let mut journal = adv_nt::journal::WriteJournal::default();
        journal.record_registry_key(format!(r"{WOW64_ROOT}\Studio"));
        let mut context = SaveTrackingContext::new(None, drive, None, vec![]);
        context.arch = PrefixArch::Win64;
        let pending = saves::PendingSaves { journal, context };
        let keys = vec![r"HKLM\Software\WOW6432Node\Studio".to_owned()];
        assert_eq!(pending.settle_offline().registry_keys, keys);
        assert_eq!(
            host.settle_saves(&config, &pending).unwrap().registry_keys,
            keys
        );
        let saved = host.export_registry_trees(&config, &keys).unwrap();
        assert_eq!(saved[&keys[0]][""][0].data, 42u32.to_le_bytes());
        host.restore_registry_trees(&config, &keys, &BTreeMap::new())
            .unwrap();
        assert!(
            host.export_registry_trees(&config, &keys)
                .unwrap()
                .is_empty()
        );
        host.restore_registry_trees(&config, &keys, &saved).unwrap();
        assert_eq!(host.export_registry_trees(&config, &keys).unwrap(), saved);
        assert!(
            host.export_registry_trees(&config, &[r"HKLM\Software\Studio".to_owned()])
                .unwrap()
                .is_empty()
        );
        // A save set can own both views of the same vendor key.
        let both = [r"HKLM\Software\Studio".to_owned(), keys[0].clone()];
        let mut pair = saved.clone();
        let mut native = saved[&keys[0]].clone();
        native.get_mut("").unwrap()[0].data = 99u32.to_le_bytes().to_vec();
        pair.insert(both[0].clone(), native);
        host.restore_registry_trees(&config, &both, &pair).unwrap();
        assert_eq!(host.export_registry_trees(&config, &both).unwrap(), pair);
        host.restore_registry_trees(&config, &keys, &BTreeMap::new())
            .unwrap();
        pair.remove(&keys[0]);
        assert_eq!(host.export_registry_trees(&config, &both).unwrap(), pair);
        // A 32-bit program's plain key, as save sets of a win32 prefix hold it,
        // maps consistently to the WOW64 view across export, clear, and restore
        // without dual-writing or being shadowed by stale native values.
        let exe = root.join("game.exe");
        let mut image = vec![0u8; 0x80];
        image[..2].copy_from_slice(b"MZ");
        image[0x3c] = 0x40;
        image[0x40..0x46].copy_from_slice(b"PE\0\0\x4c\x01");
        fs::write(&exe, image).unwrap();
        let narrow = Config {
            exe: Some(&exe),
            ..config
        };
        let plain = [both[0].clone()];
        let old = BTreeMap::from([(plain[0].clone(), saved[&keys[0]].clone())]);
        // Seed a stale native key value (99) before restoring the legacy 32-bit save (42).
        let stale_native = BTreeMap::from([(both[0].clone(), pair[&both[0]].clone())]);
        host.restore_registry_trees(&config, &plain, &stale_native)
            .unwrap();
        host.restore_registry_trees(&narrow, &plain, &old).unwrap();
        // Native view stays untouched (no implicit dual-write); WOW view has 42.
        assert_eq!(
            host.export_registry_trees(&config, &plain).unwrap(),
            stale_native
        );
        assert_eq!(host.export_registry_trees(&config, &keys).unwrap(), saved);
        assert_eq!(host.export_registry_trees(&narrow, &plain).unwrap(), old);
        // Simulate the 32-bit game updating its WOW view to 77 while stale 99
        // remains in the native view: re-export -> restore must preserve 77.
        let mut updated_tree = saved[&keys[0]].clone();
        updated_tree.get_mut("").unwrap()[0].data = 77u32.to_le_bytes().to_vec();
        let updated_wow = BTreeMap::from([(keys[0].clone(), updated_tree.clone())]);
        host.restore_registry_trees(&config, &keys, &updated_wow)
            .unwrap();
        let reexported = host.export_registry_trees(&narrow, &plain).unwrap();
        assert_eq!(
            reexported,
            BTreeMap::from([(plain[0].clone(), updated_tree.clone())])
        );
        host.restore_registry_trees(&narrow, &plain, &BTreeMap::new())
            .unwrap();
        assert!(
            host.export_registry_trees(&config, &keys)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            host.export_registry_trees(&config, &plain).unwrap(),
            stale_native
        );
        host.restore_registry_trees(&narrow, &plain, &reexported)
            .unwrap();
        assert_eq!(
            host.export_registry_trees(&config, &keys).unwrap(),
            updated_wow
        );
        assert_eq!(
            host.export_registry_trees(&config, &plain).unwrap(),
            stale_native
        );
        // When a restore map holds both a legacy plain key and an explicit
        // WOW6432Node key for a 32-bit game, the explicit WOW6432Node entry wins.
        let mut mixed = old.clone();
        mixed.insert(keys[0].clone(), updated_tree.clone());
        host.restore_registry_trees(&narrow, &both, &mixed).unwrap();
        assert_eq!(
            host.export_registry_trees(&config, &keys).unwrap(),
            updated_wow
        );
        // Restoring a legacy-only save while managing both keys keeps WOW populated.
        host.restore_registry_trees(&narrow, &both, &old).unwrap();
        assert_eq!(host.export_registry_trees(&config, &keys).unwrap(), saved);
        host.restore_registry_trees(&narrow, &plain, &BTreeMap::new())
            .unwrap();
        // Nor does it reach the native view through a file made for it.
        fs::write(
            &file,
            "Windows Registry Editor Version 5.00\n[HKLM\\Software\\Patch]\n\"Done\"=dword:1\n",
        )
        .unwrap();
        let report = host.import_registry(&narrow, &file).unwrap();
        assert_eq!((report.entries, report.normalized_wow64), (1, 1));
        drop(host);
        fs::remove_dir_all(root).unwrap();
    }

    // spec: WINE-SES-11
    #[test]
    fn runs_i386_reads_pe_header_beyond_4096_bytes() {
        let root = std::env::temp_dir().join(format!("adv-runs-i386-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let make_pe = |name: &str, lfanew: usize, machine: u16, valid_mz: bool| {
            let path = root.join(name);
            let mut bytes = vec![0u8; lfanew + 8];
            if valid_mz {
                bytes[..2].copy_from_slice(b"MZ");
            }
            bytes[0x3c..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
            bytes[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
            bytes[lfanew + 4..lfanew + 6].copy_from_slice(&machine.to_le_bytes());
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let check_i386 = |exe: &Path| {
            runs_i386(&Config {
                dist: &root,
                prefix: &root,
                drive: None,
                locale: 0x409,
                fonts: "",
                exe: Some(exe),
                width: 640,
                height: 480,
                jit: false,
                debug: "",
                stdout: None,
            })
        };

        let i386_small = make_pe("small32.exe", 0x40, 0x014c, true);
        let i386_at_4k = make_pe("at4k32.exe", 0x1000, 0x014c, true);
        let i386_far = make_pe("far32.exe", 0x20000, 0x014c, true);
        let amd64_at_4k = make_pe("at4k64.exe", 0x1000, 0x8664, true);
        let no_mz = make_pe("nomz.exe", 0x1000, 0x014c, false);

        assert!(check_i386(&i386_small));
        assert!(check_i386(&i386_at_4k));
        assert!(check_i386(&i386_far));
        assert!(!check_i386(&amd64_at_4k));
        assert!(!check_i386(&no_mz));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn parses_v5_utf16le_and_keeps_wow6432node() {
        let text = concat!(
            "Windows Registry Editor Version 5.00\r\n",
            "\r\n",
            "[HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\Vendor\\Game]\r\n",
            "@=\"Default\\\\Path\"\r\n",
            "\"InstallDir\"=\"D:\\\\Game\\\\\"\r\n", // privacy: allow authored guest drive path
            "\"Flag\"=dword:00000001\r\n",
            "\"Blob\"=hex:01,02,\\\r\n",
            "  03,ff\r\n",
            "\"RemoveMe\"=-\r\n",
            "[-HKEY_CURRENT_USER\\Software\\OldVendor]\r\n",
        );
        let mut bytes = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let actions = parse_reg(&bytes, 936).unwrap();
        assert_eq!(actions.len(), 7);
        assert_eq!(
            actions[0],
            RegAction::CreateKey {
                path: r"HKEY_LOCAL_MACHINE\SOFTWARE\WOW6432Node\Vendor\Game".into(),
            }
        );
        assert_eq!(
            actions[1],
            RegAction::SetValue {
                key: r"HKEY_LOCAL_MACHINE\SOFTWARE\WOW6432Node\Vendor\Game".into(),
                name: String::new(),
                kind: 1,
                data: encode_utf16_nul(r"Default\Path"),
            }
        );
        assert_eq!(
            actions[2],
            RegAction::SetValue {
                key: r"HKEY_LOCAL_MACHINE\SOFTWARE\WOW6432Node\Vendor\Game".into(),
                name: "InstallDir".into(),
                kind: 1,
                data: encode_utf16_nul(r"D:\Game\"), // privacy: allow authored guest drive path
            }
        );
        assert_eq!(
            actions[3],
            RegAction::SetValue {
                key: r"HKEY_LOCAL_MACHINE\SOFTWARE\WOW6432Node\Vendor\Game".into(),
                name: "Flag".into(),
                kind: 4,
                data: 1u32.to_le_bytes().to_vec(),
            }
        );
        assert_eq!(
            actions[4],
            RegAction::SetValue {
                key: r"HKEY_LOCAL_MACHINE\SOFTWARE\WOW6432Node\Vendor\Game".into(),
                name: "Blob".into(),
                kind: 3,
                data: vec![0x01, 0x02, 0x03, 0xff],
            }
        );
        assert_eq!(
            actions[5],
            RegAction::DeleteValue {
                key: r"HKEY_LOCAL_MACHINE\SOFTWARE\WOW6432Node\Vendor\Game".into(),
                name: "RemoveMe".into(),
            }
        );
        assert_eq!(
            actions[6],
            RegAction::DeleteKey {
                path: r"HKEY_CURRENT_USER\Software\OldVendor".into(),
            }
        );
    }

    #[test]
    fn parses_regedit4_gbk_and_converts_ansi_expand_sz() {
        let codec = Codec::new(936);
        let text = concat!(
            "REGEDIT4\r\n",
            "[HKEY_CURRENT_USER\\Software\\测试]\r\n",
            "\"路径\"=\"D:\\\\游戏\"\r\n", // privacy: allow authored guest drive path
            "\"Expand\"=hex(2):44,3a,5c,00\r\n",
        );
        let units: Vec<u16> = text.encode_utf16().collect();
        let (gbk, _) = codec.from_utf16(936, &units);
        let actions = parse_reg(&gbk, 936).unwrap();
        assert_eq!(
            actions[1],
            RegAction::SetValue {
                key: r"HKEY_CURRENT_USER\Software\测试".into(),
                name: "路径".into(),
                kind: 1,
                data: encode_utf16_nul(r"D:\游戏"), // privacy: allow authored guest drive path
            }
        );
        assert_eq!(
            actions[2],
            RegAction::SetValue {
                key: r"HKEY_CURRENT_USER\Software\测试".into(),
                name: "Expand".into(),
                kind: 2,
                data: encode_utf16_nul(r"D:\"), // privacy: allow authored guest drive path
            }
        );
    }

    #[test]
    fn sanitizes_uac_elevation_and_pause_lines() {
        let script = concat!(
            "@echo off\r\n",
            "%1 mshta vbscript:CreateObject(\"Shell.Application\").ShellExecute(\"cmd.exe\",\"/c %~s0 ::\",\"\",\"runas\",1)(window.close)&&exit\r\n",
            ">nul 2>&1 \"%SYSTEMROOT%\\system32\\cacls.exe\" \"%SYSTEMROOT%\\system32\\config\\system\"\r\n",
            "reg add \"HKLM\\SOFTWARE\\Test\" /v Dir /d \"%~dp0\" /f && pause\r\n",
            "pause >nul\r\n",
        );
        let cleaned = String::from_utf8(sanitize_batch(script.as_bytes(), 1252)).unwrap();
        let lines: Vec<&str> = cleaned.lines().collect();
        assert_eq!(lines[0], "@echo off");
        assert!(lines[1].starts_with("rem "));
        assert_eq!(lines[2], "ver >nul");
        assert_eq!(
            lines[3],
            "reg add \"HKLM\\SOFTWARE\\Test\" /v Dir /d \"%~dp0\" /f"
        );
        assert!(lines[4].starts_with("rem "));
    }

    // spec: WINE-SES-11
    #[test]
    fn save_registry_root_validation_rejects_system_and_empty_roots() {
        assert_eq!(
            validate_save_registry_root(r"HKCU\Software\Brand\Game"),
            Some((true, r"Brand\Game".into()))
        );
        assert_eq!(
            validate_save_registry_root(r"HKLM\SOFTWARE\Brand\Game"),
            Some((false, r"Brand\Game".into()))
        );
        assert_eq!(validate_save_registry_root(r"HKCU\Software"), None);
        assert_eq!(
            validate_save_registry_root(r"HKCU\Software\Microsoft\Windows"),
            None
        );
        assert_eq!(
            validate_save_registry_root(r"HKLM\Software\WOW6432Node\Brand"),
            None
        );
        assert_eq!(
            validate_save_registry_root(r"HKLM\System\CurrentControlSet"),
            None
        );
        // CP932 Shift-JIS bytes for "セーブ"
        assert_eq!(
            decode_codepage_text(&[0x83, 0x5A, 0x81, 0x5B, 0x83, 0x75], 932),
            "セーブ"
        );
    }
}
