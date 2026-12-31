//! Registry snapshots are raw value bytes, never scripts. Each access uses
//! the same 32-bit view as the portable guest (HOST-SAVE-13).
use super::{Permissions, Reply, ci_eq};
use crate::save_archive::{PortableRegTree, PortableRegValue, is_safe_save_registry_key};
use crate::save_sets::RegistryIo;
use std::{collections::BTreeMap, io, path::Path};
use winreg::{RegKey, RegValue, enums::*};

fn valid_parts(path: &str) -> bool {
    !path.contains(['/', '\0'])
        && path.split('\\').all(|part| {
            !matches!(part, "" | "." | "..")
                && part.trim() == part
                && part.encode_utf16().count() <= 255
        })
}

pub(crate) fn logical_key(key: &str) -> Reply<String> {
    let (hive, rest) = key.split_once('\\').ok_or("Missing registry hive")?;
    if (!hive.eq_ignore_ascii_case("HKCU") && !hive.eq_ignore_ascii_case("HKEY_CURRENT_USER"))
        || !is_safe_save_registry_key(key)
        || !valid_parts(rest)
        || rest.split('\\').count() < 3
    {
        return Err(r"Choose a game-specific key under HKCU\Software\Vendor\Game".into());
    }
    Ok(format!("HKCU\\{rest}"))
}

pub(crate) struct NativeRegistry<'a> {
    pub(crate) data: &'a Path,
    pub(crate) game: &'a str,
}

const VIEW: u32 = KEY_WOW64_32KEY;

/// Open one component at a time and reject registry links before traversing
/// children. A missing key can represent a fresh game. A denied key cannot.
fn child(parent: &RegKey, name: &str) -> io::Result<Option<RegKey>> {
    let key =
        match parent.open_subkey_with_options_flags(name, REG_OPTION_OPEN_LINK, KEY_READ | VIEW) {
            Ok(key) => key,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
    match key.get_raw_value("SymbolicLinkValue") {
        Ok(value) if value.vtype == REG_LINK => {
            return Err(io::Error::other("Cannot track a registry link"));
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    Ok(Some(key))
}

fn open_root(root: &str) -> io::Result<Option<RegKey>> {
    let mut key = RegKey::predef(HKEY_CURRENT_USER);
    for name in root.split('\\') {
        let Some(next) = child(&key, name)? else {
            return Ok(None);
        };
        key = next;
    }
    Ok(Some(key))
}

fn read_tree(root: &str) -> io::Result<Option<PortableRegTree>> {
    let Some(key) = open_root(root)? else {
        return Ok(None);
    };
    let mut tree = PortableRegTree::new();
    let mut work = vec![(String::new(), key)];
    let mut count = 0;
    let mut bytes = 0usize;
    while let Some((path, key)) = work.pop() {
        let mut values = vec![];
        for entry in key.enum_values() {
            let (name, value) = entry?;
            count += 1;
            bytes += value.bytes.len();
            if count > 4096 || bytes > 8 * 1024 * 1024 || value.vtype == REG_LINK {
                return Err(io::Error::other("Unsupported or oversized registry save"));
            }
            values.push(PortableRegValue::from_raw(
                name,
                value.vtype as u32,
                &value.bytes,
            ));
        }
        values.sort_by(|a, b| a.name.cmp(&b.name));
        for name in key.enum_keys() {
            let name = name?;
            if !valid_parts(&name) || tree.len() + work.len() >= 1024 {
                return Err(io::Error::other("Unsupported registry subtree"));
            }
            let sub = child(&key, &name)?
                .ok_or_else(|| io::Error::other("Registry changed while reading"))?;
            let path = if path.is_empty() {
                name
            } else {
                format!("{path}\\{name}")
            };
            work.push((path, sub));
        }
        tree.insert(path, values);
    }
    Ok(Some(tree))
}

fn value_type(kind: u32) -> Reply<RegType> {
    match kind {
        0 => Ok(REG_NONE),
        1 => Ok(REG_SZ),
        2 => Ok(REG_EXPAND_SZ),
        3 => Ok(REG_BINARY),
        4 => Ok(REG_DWORD),
        5 => Ok(REG_DWORD_BIG_ENDIAN),
        7 => Ok(REG_MULTI_SZ),
        11 => Ok(REG_QWORD),
        _ => Err("Unsupported registry value type".to_owned()),
    }
}

pub(super) fn validate_tree(tree: &PortableRegTree) -> Reply<()> {
    let mut bytes = 0usize;
    let mut count = 0;
    for (sub, values) in tree {
        if (!sub.is_empty() && !valid_parts(sub)) || tree.len() > 1024 {
            return Err("Invalid registry subtree".to_owned());
        }
        for value in values {
            value_type(value.kind)?;
            bytes += value.decode_data()?.len();
            count += 1;
            if value.name.contains('\0') || count > 4096 || bytes > 8 * 1024 * 1024 {
                return Err("Invalid registry save".to_owned());
            }
        }
    }
    Ok(())
}

/// Check for existing progress before a batch overwrite decision, without
/// granting access. Traversal also rejects links and unreadable keys.
pub(crate) fn registry_exists(key: &str) -> Reply<bool> {
    let key = logical_key(key)?;
    open_root(&key[5..])
        .map(|root| root.is_some())
        .map_err(|e| e.to_string())
}

impl NativeRegistry<'_> {
    pub(super) fn approved(&self, key: &str) -> Reply<String> {
        let key = logical_key(key)?;
        let mut local = Permissions::read(self.data, self.game)?;
        if local.registry.iter().any(|k| ci_eq(k, &key)) {
            return Ok(key[5..].to_string());
        }
        if local.registry_hints.len() < 64 && !local.registry_hints.contains(&key) {
            local.registry_hints.push(key.clone());
            local.write(self.data, self.game)?;
        }
        Err("save_location_unavailable: Windows registry key is not tracked".into())
    }
}

impl RegistryIo for NativeRegistry<'_> {
    fn export_trees(&self, logical_keys: &[String]) -> Reply<BTreeMap<String, PortableRegTree>> {
        let mut trees = BTreeMap::new();
        for key in logical_keys {
            let root = self.approved(key)?;
            if let Some(tree) = read_tree(&root).map_err(|e| e.to_string())? {
                validate_tree(&tree)?;
                trees.insert(key.clone(), tree);
            }
        }
        Ok(trees)
    }

    fn restore_trees(
        &self,
        managed_roots: &[String],
        trees: &BTreeMap<String, PortableRegTree>,
    ) -> Reply<usize> {
        // Resolve every permission and decode every value before mutation.
        let mut targets = BTreeMap::new();
        for key in managed_roots {
            let root = self.approved(key)?;
            let current = read_tree(&root).map_err(|e| e.to_string())?;
            targets.insert(root.to_lowercase(), (root, current.is_some(), None));
        }
        for (key, tree) in trees {
            validate_tree(tree)?;
            let root = self.approved(key)?;
            let entry = targets
                .get_mut(&root.to_lowercase())
                .ok_or("Unmanaged registry target")?;
            if entry.2.replace(tree).is_some() {
                return Err("Duplicate registry target".into());
            }
        }
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let mut written = 0;
        // Older journals may manage a parent and a child. Delete deepest
        // first, then rebuild in parent-first order, including on retries.
        for (path, exists, _) in targets.values().rev() {
            if *exists {
                let (parent, name) = path.rsplit_once('\\').ok_or("Missing registry parent")?;
                let parent = hkcu
                    .open_subkey_with_flags(parent, KEY_READ | KEY_WRITE | DELETE | VIEW)
                    .map_err(|e| e.to_string())?;
                parent.delete_subkey_all(name).map_err(|e| e.to_string())?;
            }
        }
        for (path, _, tree) in targets.into_values() {
            if let Some(tree) = tree {
                for (sub, values) in tree {
                    let subkey = if sub.is_empty() {
                        path.clone()
                    } else {
                        format!("{path}\\{sub}")
                    };
                    let (key, _) = hkcu
                        .create_subkey_with_flags(&subkey, KEY_WRITE | VIEW)
                        .map_err(|e| e.to_string())?;
                    for value in values {
                        let raw = RegValue {
                            bytes: value.decode_data()?.into(),
                            vtype: value_type(value.kind)?,
                        };
                        key.set_raw_value(&value.name, &raw)
                            .map_err(|e| e.to_string())?;
                        written += 1;
                    }
                }
            }
        }
        Ok(written)
    }

    fn import_reg_file(&self, _reg_path: &Path) -> Reply<usize> {
        Err("Native saves support portable registry snapshots only".into())
    }
}
