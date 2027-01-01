//! Unpacks the `.tar.xz` archives of downloadable components. An archive is
//! untrusted until its files are checked: it can only create new regular files
//! and folders below an empty folder of ours, within fixed limits.
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const BLOCK: usize = 512;
/// Long names and extended headers stay far below this.
const MAX_HEADER_BYTES: u64 = 64 * 1024;
const MAX_NAME_BYTES: usize = 1024;
/// Zeros that fill the last tape record, far above the usual 10 KiB.
const MAX_TRAILER_BYTES: u64 = 64 * 1024;
/// The largest preset's 64 MiB dictionary and its decoder.
pub const MAX_DECODER_KIB: u32 = 80 * 1024;

/// What an archive may unpack to. Members that only describe others count too:
/// they cost the same work.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub entries: usize,
    pub bytes: u64,
}

/// An unpacked file: its size and SHA-256.
pub type File = (u64, [u8; 32]);

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// The path of a member below the target folder, with `/` between its parts;
/// None for the archive's own root. Windows separators, drive letters and
/// streams are refused too, as the guest sees these files.
pub fn relative(name: &str) -> io::Result<Option<String>> {
    let refused = || invalid(format!("the archive holds an unsafe path: {name:?}"));
    if name.len() > MAX_NAME_BYTES
        || name.starts_with('/')
        || name.contains(['\\', ':'])
        || name.contains(char::is_control)
    {
        return Err(refused());
    }
    let mut parts = Vec::new();
    for part in name.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(refused()),
            part => parts.push(part),
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join("/")))
}

fn text(field: &[u8]) -> io::Result<&str> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).map_err(|_| invalid("the archive holds an unreadable name"))
}

fn octal(field: &[u8]) -> io::Result<u64> {
    let digits = text(field)?.trim_matches(' ');
    if digits.is_empty() {
        return Ok(0);
    }
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid("the archive holds a damaged header"));
    }
    u64::from_str_radix(digits, 8).map_err(|_| invalid("the archive holds a damaged header"))
}

fn check_sum(header: &[u8; BLOCK]) -> io::Result<()> {
    let sum: u64 = header
        .iter()
        .enumerate()
        .map(|(i, &b)| u64::from(if (148..156).contains(&i) { b' ' } else { b }))
        .sum();
    if octal(&header[148..156])? != sum {
        return Err(invalid("the archive holds a damaged header"));
    }
    Ok(())
}

/// The bytes after a member that fill its last block.
fn padding(size: u64) -> u64 {
    size.next_multiple_of(BLOCK as u64) - size
}

fn skip(input: &mut impl Read, bytes: u64) -> io::Result<()> {
    if io::copy(&mut input.take(bytes), &mut io::sink())? != bytes {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// The contents of a member that describes the next one.
fn meta(input: &mut impl Read, size: u64) -> io::Result<Vec<u8>> {
    if size > MAX_HEADER_BYTES {
        return Err(invalid("the archive holds an oversized header"));
    }
    let mut bytes = vec![0; size as usize];
    input.read_exact(&mut bytes)?;
    skip(input, padding(size))?;
    Ok(bytes)
}

/// The `path` and `size` records of an extended header.
fn extended(mut records: &[u8]) -> io::Result<(Option<String>, Option<u64>)> {
    let damaged = || invalid("the archive holds a damaged extended header");
    let (mut path, mut size) = (None, None);
    while !records.is_empty() {
        let space = records
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(damaged)?;
        let length: usize = std::str::from_utf8(&records[..space])
            .ok()
            .and_then(|n| n.parse().ok())
            .ok_or_else(damaged)?;
        let record = records
            .get(space + 1..length)
            .and_then(|r| r.strip_suffix(b"\n"))
            .ok_or_else(damaged)?;
        let record = std::str::from_utf8(record).map_err(|_| damaged())?;
        let (key, value) = record.split_once('=').ok_or_else(damaged)?;
        match key {
            "path" => path = Some(value.to_owned()),
            "size" => size = Some(value.parse().map_err(|_| damaged())?),
            // Sparse members store something other than their contents.
            key if key.starts_with("GNU.sparse") => return Err(damaged()),
            _ => {}
        }
        records = &records[length..];
    }
    Ok((path, size))
}

/// The contents of the file `name`, the first member of the xz stream that
/// `input` starts with. Reads that stream to its end and nothing after it.
pub fn first(input: impl Read, name: &str, limit: u64) -> io::Result<Vec<u8>> {
    let mut input = lzma_rust2::XzReader::new_mem_limit(input, false, MAX_DECODER_KIB);
    let mut header = [0; BLOCK];
    input.read_exact(&mut header)?;
    check_sum(&header)?;
    let size = octal(&header[124..136])?;
    if text(&header[..100])? != name || header[156] != b'0' || size > limit {
        return Err(invalid(format!("the archive does not start with {name}")));
    }
    let mut bytes = vec![0; size as usize];
    input.read_exact(&mut bytes)?;
    // The other members describe folders; the end checks what was read.
    let rest = io::copy(&mut (&mut input).take(limit + 1), &mut io::sink())?;
    if rest > limit {
        return Err(invalid("the archive unpacks to more than expected"));
    }
    Ok(bytes)
}

/// Unpacks the `.tar.xz` stream `input` into the empty folder `out` and
/// returns its files. `wanted` names the paths the component consists of;
/// anything else fails the archive.
pub fn unpack(
    input: impl Read,
    out: &Path,
    limits: Limits,
    wanted: impl Fn(&str) -> bool,
) -> io::Result<BTreeMap<String, File>> {
    let mut input = lzma_rust2::XzReader::new_mem_limit(input, false, MAX_DECODER_KIB);
    let mut files = BTreeMap::new();
    let mut buffer = vec![0; 64 * 1024];
    let (mut entries, mut total) = (0usize, 0u64);
    let (mut long_name, mut long_size) = (None, None);
    loop {
        let mut header = [0; BLOCK];
        input.read_exact(&mut header)?;
        if header == [0; BLOCK] {
            break;
        }
        check_sum(&header)?;
        entries += 1;
        if entries > limits.entries {
            return Err(invalid("the archive holds too many files"));
        }
        let mut charge = |size: u64| {
            total = total.saturating_add(size);
            if total > limits.bytes {
                return Err(invalid("the archive unpacks to more than expected"));
            }
            Ok(())
        };
        let kind = header[156];
        let mut size = octal(&header[124..136])?;
        if matches!(kind, b'L' | b'x' | b'g') {
            charge(size)?;
        }
        match kind {
            b'L' => {
                long_name = Some(text(&meta(&mut input, size)?)?.to_owned());
                continue;
            }
            b'x' => {
                let (path, size) = extended(&meta(&mut input, size)?)?;
                long_name = path.or(long_name);
                long_size = size;
                continue;
            }
            // Defaults for every member, such as the commit it was packed from.
            b'g' => {
                meta(&mut input, size)?;
                continue;
            }
            _ => {}
        }
        let name = match long_name.take() {
            Some(name) => name,
            None => {
                let name = text(&header[..100])?;
                let prefix = if &header[257..263] == b"ustar\0" {
                    text(&header[345..500])?
                } else {
                    ""
                };
                if prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{prefix}/{name}")
                }
            }
        };
        size = long_size.take().unwrap_or(size);
        let path = relative(&name)?;
        // Links could lead out of the folder, so no component may hold any.
        let folder = match kind {
            b'5' => true,
            0 | b'0' if !name.ends_with('/') => false,
            _ => {
                return Err(invalid(format!(
                    "the archive holds a link or special file: {name:?}"
                )));
            }
        };
        if folder && size != 0 {
            return Err(invalid(format!(
                "the archive holds a damaged folder: {name:?}"
            )));
        }
        let Some(path) = path else {
            if folder {
                continue;
            }
            return Err(invalid("the archive holds a file without a name"));
        };
        if !wanted(&path) {
            return Err(invalid(format!(
                "the archive holds files of something else: {path:?}"
            )));
        }
        let target: PathBuf = out.join(&path);
        if folder {
            fs::create_dir_all(&target)?;
            continue;
        }
        charge(size)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        // A second member of that name fails, also where case does not count.
        let mut file = fs::File::create_new(&target)?;
        let mut hash = Sha256::new();
        let mut left = size;
        while left > 0 {
            let chunk = left.min(buffer.len() as u64) as usize;
            input.read_exact(&mut buffer[..chunk])?;
            hash.update(&buffer[..chunk]);
            file.write_all(&buffer[..chunk])?;
            left -= chunk as u64;
        }
        skip(&mut input, padding(size))?;
        files.insert(path, (size, hash.finalize().into()));
    }
    // Read to the end, so the decoder checks what it has unpacked.
    let mut rest = 0;
    loop {
        let n = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        rest += n as u64;
        if rest > MAX_TRAILER_BYTES || buffer[..n].iter().any(|&b| b != 0) {
            return Err(invalid("the archive goes on after its end"));
        }
    }
    Ok(files)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A tar member: name, type flag, contents and link target.
    pub fn member(name: &str, kind: u8, data: &[u8], link: &str) -> Vec<u8> {
        let mut header = [0u8; BLOCK];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..107].copy_from_slice(b"0000644");
        header[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
        header[156] = kind;
        header[157..157 + link.len()].copy_from_slice(link.as_bytes());
        header[257..265].copy_from_slice(b"ustar\x0000");
        seal(&mut header);
        let mut out = header.to_vec();
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(BLOCK), 0);
        out
    }

    fn seal(header: &mut [u8]) {
        header[148..156].copy_from_slice(b"        ");
        let sum: u32 = header[..BLOCK].iter().map(|&b| u32::from(b)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    }

    /// Extended header records.
    fn pax(records: &[(&str, &str)]) -> Vec<u8> {
        let mut out = String::new();
        for (key, value) in records {
            let rest = key.len() + value.len() + 3;
            let mut length = rest + 1;
            while length != rest + length.to_string().len() {
                length = rest + length.to_string().len();
            }
            out += &format!("{length} {key}={value}\n");
        }
        out.into_bytes()
    }

    pub fn pack(members: &[Vec<u8>]) -> Vec<u8> {
        pack_with(members, &[0; 2 * BLOCK])
    }

    pub fn pack_with(members: &[Vec<u8>], end: &[u8]) -> Vec<u8> {
        let mut tar = members.concat();
        tar.extend_from_slice(end);
        let options = lzma_rust2::XzOptions::with_preset(1);
        let mut writer = lzma_rust2::XzWriter::new(Vec::new(), options).unwrap();
        writer.write_all(&tar).unwrap();
        writer.finish().unwrap()
    }

    const LIMITS: Limits = Limits {
        entries: 8,
        bytes: 4096,
    };

    fn folder(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("hitode-unpack-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("out")).unwrap();
        root
    }

    // spec: HOST-LIB-17
    #[test]
    fn unpacks_long_names_folders_and_files_with_their_digests() {
        let root = folder("good");
        let out = root.join("out");
        let long = format!("top/{}/{}", "d".repeat(90), "f".repeat(90));
        let gnu = format!("top/{}\0", "g".repeat(120));
        let mut prefixed = member("name", b'0', b"prefixed", "");
        prefixed[345..354].copy_from_slice(b"top/split");
        seal(&mut prefixed);
        let archive = pack(&[
            member("./", b'5', b"", ""),
            member("top/empty/", b'5', b"", ""),
            member("PaxHeaders/x", b'x', &pax(&[("path", &long)]), ""),
            member("short", b'0', b"pax", ""),
            member("././@LongLink", b'L', gnu.as_bytes(), ""),
            member("short", b'0', &[7; 1000], ""),
            prefixed,
        ]);
        let files = unpack(&archive[..], &out, LIMITS, |p| p.starts_with("top/")).unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files[&long], (3, Sha256::digest(b"pax").into()));
        assert_eq!(
            fs::read(out.join(gnu.trim_end_matches('\0'))).unwrap(),
            [7; 1000]
        );
        assert_eq!(fs::read(out.join("top/split/name")).unwrap(), b"prefixed");
        assert!(out.join("top/empty").is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    // spec: HOST-LIB-17
    #[test]
    fn members_that_only_describe_others_count_toward_the_limits() {
        let root = folder("meta");
        let note = |i: usize| pax(&[("comment", &"n".repeat(i))]);
        let last = member("top/file", b'0', b"data", "");
        let run = |label: &str, archive: Vec<u8>| {
            let out = root.join(label);
            fs::create_dir(&out).unwrap();
            unpack(&archive[..], &out, LIMITS, |p| p.starts_with("top")).map_err(|e| e.to_string())
        };
        for kind in *b"gxL" {
            let label = char::from(kind);
            let data = |size: usize| match kind {
                b'L' => [b"top/", &vec![b'n'; size - 4][..]].concat(),
                _ => note(size - 14),
            };
            // Seven headers and the file reach the limit of entries.
            let many = |count| {
                let mut members = vec![member("meta", kind, &data(100), ""); count];
                members.push(member(
                    "PaxHeaders/x",
                    b'x',
                    &pax(&[("path", "top/file")]),
                    "",
                ));
                members.push(last.clone());
                pack(&members)
            };
            assert_eq!(run(&format!("{label}-few"), many(6)).unwrap().len(), 1);
            let error = run(&format!("{label}-many"), many(7)).unwrap_err();
            assert!(error.contains("too many files"), "{error}");
            let large = pack(&[
                member("meta", kind, &data(900), ""),
                member("meta", kind, &data(900), ""),
                member("top/file", b'0', &[1; 2400], ""),
            ]);
            let error = run(&format!("{label}-large"), large).unwrap_err();
            assert!(error.contains("more than expected"), "{error}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    // spec: HOST-LIB-17
    #[test]
    fn folders_and_the_end_of_an_archive_hold_no_contents() {
        let root = folder("empty");
        let file = member("top/file", b'0', b"data", "");
        let endless = |name: &str| {
            let size = pax(&[("size", &u64::MAX.to_string())]);
            pack(&[
                member("PaxHeaders/x", b'x', &size, ""),
                member(name, b'5', b"", ""),
            ])
        };
        let mut noise = vec![0; 4 * BLOCK];
        noise[3 * BLOCK] = 1;
        for (label, archive) in [
            ("folder", pack(&[member("top/", b'5', &[1; 512], "")])),
            ("root", pack(&[member("./", b'5', &[1; 512], "")])),
            ("endless-folder", endless("top/")),
            ("endless-root", endless("./")),
            (
                "long-end",
                pack_with(
                    std::slice::from_ref(&file),
                    &vec![0; MAX_TRAILER_BYTES as usize + 2 * BLOCK],
                ),
            ),
            ("noisy-end", pack_with(std::slice::from_ref(&file), &noise)),
        ] {
            let out = root.join(label);
            fs::create_dir(&out).unwrap();
            let result = unpack(&archive[..], &out, LIMITS, |p| p.starts_with("top"));
            assert_eq!(
                result.unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{label}"
            );
        }
        // A full tape record of zeros is what tar writes.
        let whole = pack_with(&[file], &[0; 10240]);
        assert!(unpack(&whole[..], &root.join("out"), LIMITS, |_| true).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    // spec: HOST-LIB-17
    #[test]
    fn refuses_unsafe_oversized_and_damaged_archives() {
        let root = folder("bad");
        let file = |name: &str| member(name, b'0', b"data", "");
        let mut damaged = file("top/file");
        damaged[0] = b'x';
        let mut cases = vec![
            ("parent", pack(&[file("top/../../escape")])),
            ("absolute", pack(&[file("/tmp/hitode-escape")])),
            ("backslash", pack(&[file("top\\..\\escape")])),
            ("drive", pack(&[file("C:escape")])),
            ("symlink", pack(&[member("top/link", b'2', b"", "/etc")])),
            (
                "hard link",
                pack(&[member("top/link", b'1', b"", "top/file")]),
            ),
            ("device", pack(&[member("top/dev", b'3', b"", "")])),
            ("twice", pack(&[file("top/file"), file("top/file")])),
            ("foreign", pack(&[file("other/file")])),
            ("checksum", pack(&[damaged])),
            ("bytes", pack(&[member("top/big", b'0', &[0; 4097], "")])),
            (
                "entries",
                pack(
                    &(0..9)
                        .map(|i| file(&format!("top/{i}")))
                        .collect::<Vec<_>>(),
                ),
            ),
        ];
        let whole = pack(&[file("top/file")]);
        cases.push(("truncated", whole[..whole.len() / 2].to_vec()));
        cases.push(("not xz", b"plain text".to_vec()));
        // The xz checksum covers the contents.
        let mut flipped = pack(&[member("top/file", b'0', &[1; 600], "")]);
        let middle = flipped.len() / 2;
        flipped[middle] ^= 0x55;
        cases.push(("flipped", flipped));
        for (label, archive) in cases {
            let out = root.join(label);
            fs::create_dir(&out).unwrap();
            let result = unpack(&archive[..], &out, LIMITS, |p| p.starts_with("top"));
            assert!(result.is_err(), "{label}");
        }
        assert!(!root.join("escape").exists());
        assert!(!Path::new("/tmp/hitode-escape").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
