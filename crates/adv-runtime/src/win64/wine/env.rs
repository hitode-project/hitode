//! Initial Wine64 guest environment block.
//!
//! Builds the UTF-16LE `NAME=value\0…\0\0` block written into
//! `RTL_USER_PROCESS_PARAMETERS`. The fixed identity set matches the
//! Wine64 prefix template; callers may add further pairs that pass the
//! name/value whitelist.

use std::io;

/// Computer name published to every Wine64 prefix (`COMPUTERNAME`).
pub const COMPUTER_NAME: &str = "HITODE";
/// User name published to every Wine64 prefix (`USERNAME` / `WINEUSERNAME`).
pub const USER_NAME: &str = "Player";

/// Upper bound on one environment block, including the final NULs.
pub const ENV_BLOCK_BYTE_LIMIT: usize = 64 * 1024;
/// Maximum UTF-16 units in a variable name (excluding `=`).
const NAME_UNIT_LIMIT: usize = 255;
/// Maximum UTF-16 units in a variable value.
const VALUE_UNIT_LIMIT: usize = 32_767;

const BASE: &[(&str, &str)] = &[
    ("ALLUSERSPROFILE", r"C:\ProgramData"),
    ("APPDATA", r"C:\Users\Player\AppData\Roaming"),
    ("COMPUTERNAME", COMPUTER_NAME),
    ("CommonProgramFiles", r"C:\Program Files\Common Files"),
    ("LOCALAPPDATA", r"C:\Users\Player\AppData\Local"),
    ("PUBLIC", r"C:\Users\Public"),
    ("ProgramData", r"C:\ProgramData"),
    ("ProgramFiles", r"C:\Program Files"),
    ("SystemDrive", "C:"),
    ("SystemRoot", r"C:\windows"),
    ("TEMP", r"C:\windows\temp"),
    ("TMP", r"C:\windows\temp"),
    ("USERNAME", USER_NAME),
    ("USERPROFILE", r"C:\Users\Player"),
    ("WINEUSERNAME", USER_NAME),
];

/// Names the session always owns; extras with the same name replace them.
fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.encode_utf16().count() <= NAME_UNIT_LIMIT
}

fn valid_value(value: &str) -> bool {
    !value.as_bytes().contains(&0) && value.encode_utf16().count() <= VALUE_UNIT_LIMIT
}

/// Validate and merge `extras` over the fixed Wine64 identity set, then
/// encode the UTF-16LE environment block.
pub fn build_environment_block(extras: &[(String, String)]) -> io::Result<Vec<u8>> {
    let mut pairs: Vec<(String, String)> = BASE
        .iter()
        .map(|&(n, v)| (n.to_owned(), v.to_owned()))
        .collect();
    for (name, value) in extras {
        if !valid_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Wine64 guest environment name is not allowlisted: {name}"),
            ));
        }
        if !valid_value(value) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Wine64 guest environment value for {name} is invalid"),
            ));
        }
        if let Some(slot) = pairs.iter_mut().find(|(n, _)| same_name(n, name)) {
            slot.0 = name.clone();
            slot.1 = value.clone();
        } else {
            pairs.push((name.clone(), value.clone()));
        }
    }
    let mut units: Vec<u16> = Vec::new();
    for (name, value) in &pairs {
        units.extend(format!("{name}={value}").encode_utf16());
        units.push(0);
    }
    units.push(0);
    let bytes: Vec<u8> = units.into_iter().flat_map(u16::to_le_bytes).collect();
    if bytes.len() > ENV_BLOCK_BYTE_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Wine64 guest environment block exceeds the Unicode size limit",
        ));
    }
    Ok(bytes)
}

/// Parse a UTF-16LE environment block into `(name, value)` pairs.
pub fn parse_environment_block(bytes: &[u8]) -> Vec<(String, String)> {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect();
    let mut out = Vec::new();
    let mut start = 0;
    while start < units.len() {
        if let Some(rel) = units[start..].iter().position(|&u| u == 0) {
            if rel == 0 {
                break;
            }
            let entry = String::from_utf16_lossy(&units[start..start + rel]);
            if let Some((name, value)) = entry.split_once('=') {
                out.push((name.to_owned(), value.to_owned()));
            }
            start += rel + 1;
        } else {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: EXEC-AMD64-60
    #[test]
    fn identity_block_includes_template_user_and_machine() {
        let block = build_environment_block(&[]).unwrap();
        let pairs = parse_environment_block(&block);
        let get = |name: &str| {
            pairs
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("USERNAME"), Some(USER_NAME));
        assert_eq!(get("WINEUSERNAME"), Some(USER_NAME));
        assert_eq!(get("COMPUTERNAME"), Some(COMPUTER_NAME));
        assert_eq!(get("SystemRoot"), Some(r"C:\windows"));
        assert_eq!(get("ProgramFiles"), Some(r"C:\Program Files"));
        assert_eq!(get("SystemDrive"), Some("C:"));
        assert!(block.ends_with(&[0, 0, 0, 0]));
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn allowlisted_extras_override_and_append() {
        let extras = vec![
            ("ProgramFiles".into(), r"C:\Program Files".into()),
            ("HITODEtest".into(), "value".into()),
        ];
        let pairs = parse_environment_block(&build_environment_block(&extras).unwrap());
        assert!(pairs.iter().any(|(n, v)| n == "HITODEtest" && v == "value"));
        assert_eq!(
            pairs
                .iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case("ProgramFiles"))
                .count(),
            1
        );
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn rejects_invalid_names_values_and_oversized_blocks() {
        assert!(build_environment_block(&[("bad-name".into(), "x".into())]).is_err());
        assert!(build_environment_block(&[("OK".into(), "a\0b".into())]).is_err());
        let huge = "x".repeat(VALUE_UNIT_LIMIT + 1);
        assert!(build_environment_block(&[("OK".into(), huge)]).is_err());
    }
}
