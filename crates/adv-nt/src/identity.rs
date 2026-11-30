//! Code identity of the pinned Wine modules.
//!
//! `tools/wine/identity.py` writes a table for every module of the Wine
//! distribution to `share/hitode/identity/<module>.tsv`: a hash of the
//! image's headers, then each function's RVA, size, a hash of its bytes
//! with relocations masked, and its name. The RVA and name of each data
//! symbol with a unique name follow, so native code finds Wine's data by
//! name instead of pinning addresses. A mapped image whose
//! headers hash to the table's is that build, so its addresses name
//! functions and its functions and data can be found by name. Tables load on
//! first use and are shared by every process.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use adv_cpu::backend::Guest;
use adv_machine::Ext;

#[derive(Debug)]
pub struct Function {
    pub rva: u32,
    pub size: u32,
    /// The low half of the FNV-1a 64 hash of the bytes, with every dword a
    /// relocation patches zeroed.
    pub hash: u32,
    pub name: Box<str>,
}

#[derive(Debug)]
pub struct Table {
    pub header: u64,
    /// By RVA.
    pub functions: Vec<Function>,
    /// Data symbol RVAs, by name.
    pub variables: HashMap<Box<str>, u32>,
}

impl Table {
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        let header = u64::from_str_radix(lines.next()?, 16).ok()?;
        let (mut functions, mut variables) = (Vec::new(), HashMap::new());
        for line in lines {
            let fields: Vec<_> = line.splitn(4, '\t').collect();
            let hex = |field: &str| u32::from_str_radix(field, 16).ok();
            match fields[..] {
                [rva, size, hash, name] => functions.push(Function {
                    rva: hex(rva)?,
                    size: hex(size)?,
                    hash: hex(hash)?,
                    name: name.into(),
                }),
                [rva, name] => {
                    variables.insert(name.into(), hex(rva)?);
                }
                _ => return None,
            }
        }
        Some(Self {
            header,
            functions,
            variables,
        })
    }

    /// The function containing `rva`.
    pub fn at(&self, rva: u32) -> Option<&Function> {
        let index = self.functions.partition_point(|f| f.rva <= rva);
        let function = &self.functions[index.checked_sub(1)?];
        (rva - function.rva < function.size).then_some(function)
    }

    pub fn named(&self, name: &str) -> Option<&Function> {
        self.functions.iter().find(|f| &*f.name == name)
    }

    /// The RVA of the data symbol `name`.
    pub fn variable(&self, name: &str) -> Option<u32> {
        self.variables.get(name).copied()
    }
}

/// The table of each table file, once read, or `None` if it is unreadable.
static TABLES: LazyLock<Mutex<HashMap<PathBuf, Option<Arc<Table>>>>> =
    LazyLock::new(Default::default);

fn load(path: &Path) -> Option<Arc<Table>> {
    adv_machine::text_audit_lock!();
    let mut tables = TABLES.lock().unwrap_or_else(|p| p.into_inner());
    tables
        .entry(path.to_owned())
        .or_insert_with(|| {
            let text = std::fs::read_to_string(path).ok()?;
            Table::parse(&text).map(Arc::new)
        })
        .clone()
}

/// A mapped image and its optional distribution identity.
#[derive(Clone, Debug)]
pub struct Module {
    pub base: u32,
    pub size: u32,
    pub instance: u64,
    /// The image file's name, lowercase.
    pub name: String,
    header: u64,
    pub path: Option<PathBuf>,
    table: Option<PathBuf>,
}

impl Module {
    /// A build hint for local candidates. Every proposed dependency is checked again.
    pub fn candidate_key(&self) -> u64 {
        let filename = self.path.as_deref().and_then(Path::file_name);
        let name = filename.map_or(0, |name| fnv1a64(name.as_encoded_bytes()));
        self.header.rotate_left(17) ^ name
    }

    /// Whether its source path belongs to a distribution module.
    pub fn is_distribution(&self) -> bool {
        self.table.is_some()
    }

    /// The image's table, if it describes this build.
    pub fn table(&self) -> Option<Arc<Table>> {
        load(self.table.as_ref()?).filter(|table| table.header == self.header)
    }
}

/// The process's mapped images, by base.
#[derive(Default)]
pub struct Images(pub BTreeMap<u32, Module>, u64);

/// An owner decision that must run after mapping, before the guest can continue.
pub struct ImageOwnerBoundary(pub fn(&Ext, &Module) -> bool);

pub(crate) fn return_for_image(env: &adv_machine::Env<'_>, base: u32) {
    adv_machine::text_audit_entry!("image mapping");
    if !env.ext.text_learning() {
        return;
    }
    if let Some(boundary) = env.ext.try_get::<ImageOwnerBoundary>()
        && let Some(image) = env.ext.get::<Images>().0.get(&base)
        && (boundary.0)(env.ext, image)
        && let Some(wake) = &env.sys.poll_wake
    {
        wake.signal();
    }
}

impl Images {
    pub fn revision(&self) -> u64 {
        self.1
    }

    pub fn containing(&self, address: u32) -> Option<&Module> {
        let (_, module) = self.0.range(..=address).next_back()?;
        (address - module.base < module.size).then_some(module)
    }
}

/// `<install>/share/hitode/identity/<name>.tsv` for
/// `<install>/lib/wine/i386-windows/<name>` or its Unix counterpart.
fn table_of(dll: &Path) -> Option<(String, PathBuf)> {
    let directory = dll.parent()?;
    if !matches!(
        directory.file_name()?.to_str()?,
        "i386-windows" | "i386-unix"
    ) {
        return None;
    }
    let install = directory.parent()?.parent()?.parent()?;
    let name = dll.file_name()?.to_str()?.to_ascii_lowercase();
    let table = install.join(format!("share/hitode/identity/{name}.tsv"));
    Some((name, table))
}

/// Records the mapped source and, for distribution modules, its code identity.
pub(crate) fn note_image(ext: &mut Ext, base: u32, size: u32, dll: Option<&Path>, headers: &[u8]) {
    let images = ext.get_or_default::<Images>();
    let distribution = dll.and_then(table_of);
    let header = fnv1a64(headers);
    let (name, table) = distribution.map_or_else(
        || (String::new(), None),
        |(name, table)| (name, Some(table)),
    );
    images.1 += 1;
    images.0.insert(
        base,
        Module {
            base,
            size,
            instance: images.1,
            name,
            header,
            table,
            path: dll.map(Path::to_owned),
        },
    );
}

/// Records ntdll.dll, which a process maps from `image`, read from `dll`,
/// at its preferred base when it starts, and binds its native bodies.
pub fn note_ntdll<B: adv_cpu::backend::Backend>(
    machine: &mut adv_machine::Machine<B>,
    dll: &Path,
    image: &[u8],
) {
    if let Ok(pe) = adv_pe::Pe::parse(image) {
        let headers = &image[..(pe.size_of_headers as usize).min(image.len())];
        let base = pe.image_base;
        note_image(&mut machine.ext, base, pe.size_of_image, Some(dll), headers);
        let (cpu, sys, ext) = (&mut machine.cpu, &mut machine.sys, &mut machine.ext);
        crate::native::bind(cpu, sys, ext, base, &pe);
    }
}

/// Records and binds an i386 Unix image after relocation, using sorted RVAs.
pub fn note_unix(
    env: &mut adv_machine::Env<'_>,
    path: &Path,
    base: u32,
    image: &[u8],
    relocations: &[u32],
) {
    let phoff = u32::from_le_bytes(image[28..32].try_into().unwrap()) as usize;
    let phsize = u16::from_le_bytes(image[42..44].try_into().unwrap()) as usize;
    let phnum = u16::from_le_bytes(image[44..46].try_into().unwrap()) as usize;
    note_image(
        env.ext,
        base,
        image.len() as u32,
        Some(path),
        &image[..52.max(phoff + phsize * phnum)],
    );
    crate::native::bind_relocated(env.cpu, env.sys, env.ext, base, relocations);
    return_for_image(env, base);
}

pub(crate) fn forget_image(ext: &mut Ext, base: u32) {
    let images = ext.get_or_default::<Images>();
    if images.0.remove(&base).is_some() {
        images.1 += 1;
    }
}

/// `module!function+offset` for an address in a known function.
pub fn place(ext: &Ext, address: u32) -> Option<String> {
    let module = ext.try_get::<Images>()?.containing(address)?;
    let rva = address - module.base;
    let table = module.table()?;
    let function = table.at(rva)?;
    Some(format!(
        "{}!{}+{:#x}",
        module.name,
        function.name,
        rva - function.rva
    ))
}

/// Whether the function at `address` still holds the bytes the table
/// describes, with the dwords at `relocated` addresses zeroed.
pub fn intact(
    cpu: &dyn Guest,
    address: u32,
    function: &Function,
    relocated: impl Fn(u32) -> bool,
) -> bool {
    let mut code = vec![0; function.size as usize];
    if cpu.read(address, &mut code).is_err() {
        return false;
    }
    for at in address.wrapping_sub(3)..address.wrapping_add(function.size) {
        if relocated(at) {
            for byte in at.max(address)..(at + 4).min(address + function.size) {
                code[(byte - address) as usize] = 0;
            }
        }
    }
    fnv1a64(&code) as u32 == function.hash
}

/// The functions every guest file read passes through, by module.
const READ_PATH: &[(&str, &str)] = &[("kernelbase.dll", "ReadFile"), ("ntdll.dll", "NtReadFile")];
/// The bytes an inline hook rewrites: a jump at the entry, or a hot patch's
/// jump in the five bytes before it.
const HOOK_SPAN: u32 = 10;

/// The entry bytes of the read path as the loader mapped them, before any
/// guest code ran.
#[derive(Default)]
struct ReadPath(Vec<(u32, [u8; HOOK_SPAN as usize])>);

/// Standard exports commonly hooked by translation patches or virtualizers,
/// snapshotted once at module load and checked only when building a report.
const WATCHED_HOOKS: &[(&str, &str)] = &[
    ("gdi32.dll", "CreateFontA"),
    ("gdi32.dll", "CreateFontW"),
    ("gdi32.dll", "CreateFontIndirectA"),
    ("gdi32.dll", "CreateFontIndirectW"),
    ("gdi32.dll", "EnumFontFamiliesExA"),
    ("gdi32.dll", "EnumFontFamiliesExW"),
    ("gdi32.dll", "GetGlyphOutlineA"),
    ("gdi32.dll", "GetGlyphOutlineW"),
    ("gdi32.dll", "TextOutA"),
    ("gdi32.dll", "TextOutW"),
    ("gdi32.dll", "ExtTextOutA"),
    ("gdi32.dll", "ExtTextOutW"),
    ("kernel32.dll", "CreateFileA"),
    ("kernel32.dll", "CreateFileW"),
    ("kernel32.dll", "MultiByteToWideChar"),
    ("kernel32.dll", "WideCharToMultiByte"),
    ("kernelbase.dll", "CreateFileW"),
    ("kernelbase.dll", "ReadFile"),
    ("ntdll.dll", "NtReadFile"),
    ("ntdll.dll", "NtQueryDirectoryFile"),
    ("user32.dll", "CreateWindowExA"),
    ("user32.dll", "CreateWindowExW"),
    ("user32.dll", "SetWindowTextA"),
    ("user32.dll", "SetWindowTextW"),
    ("user32.dll", "MessageBoxA"),
    ("user32.dll", "MessageBoxW"),
];

/// Entry bytes of watched standard exports as the loader mapped them.
#[derive(Default)]
struct WatchedHooks(Vec<(String, u32, [u8; HOOK_SPAN as usize])>);

fn hook_form(entry: &[u8]) -> &'static str {
    match entry {
        [0xe9, ..] => "jmp_rel32",
        [0xeb, ..] => "jmp_short_hotpatch",
        [0xe8, ..] => "call_rel32",
        [0xff, 0x25, ..] => "jmp_mem",
        [0x68, _, _, _, _, 0xc3, ..] => "push_ret",
        [0xcc, ..] => "int3",
        _ => "modified",
    }
}

/// Records the read path's entries and watched hook targets in `module`, a
/// distribution image just mapped.
pub(crate) fn note_read_path(cpu: &dyn Guest, ext: &mut Ext, module: &Module) {
    let Some(table) = module.table() else {
        return;
    };
    {
        let path = ext.get_or_default::<ReadPath>();
        for &(_, name) in READ_PATH.iter().filter(|(owner, _)| *owner == module.name) {
            let Some(function) = table.named(name) else {
                continue;
            };
            let at = module.base + function.rva - 5;
            let mut bytes = [0; HOOK_SPAN as usize];
            if cpu.read(at, &mut bytes).is_ok() {
                path.0.push((at, bytes));
            }
        }
    }
    let watched = ext.get_or_default::<WatchedHooks>();
    for &(owner, name) in WATCHED_HOOKS
        .iter()
        .filter(|(owner, _)| *owner == module.name)
    {
        let Some(function) = table.named(name) else {
            continue;
        };
        let Some(at) = (module.base + function.rva).checked_sub(5) else {
            continue;
        };
        let mut bytes = [0; HOOK_SPAN as usize];
        if cpu.read(at, &mut bytes).is_ok() {
            watched.0.push((format!("{owner}!{name}"), at, bytes));
        }
    }
}

/// Returns watched system exports whose entry bytes changed after module load,
/// along with the classified trampoline form (no code bytes).
pub fn detect_hooks(cpu: &dyn Guest, ext: &Ext) -> Vec<(String, &'static str)> {
    let Some(watched) = ext.try_get::<WatchedHooks>() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (api, at, mapped) in &watched.0 {
        let mut current = [0; HOOK_SPAN as usize];
        if cpu.read(*at, &mut current).is_ok() && current != *mapped {
            let form = if current[5..] != mapped[5..] {
                hook_form(&current[5..])
            } else {
                "hotpatch_prefix"
            };
            found.push((api.clone(), form));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.dedup_by(|a, b| a.0 == b.0);
    found
}

/// Whether guest code hooked the file read path, so that file contents may
/// come from the guest (a file virtualizer) rather than the host descriptor.
pub fn reads_hooked(cpu: &dyn Guest, ext: &Ext) -> bool {
    ext.try_get::<ReadPath>().is_some_and(|path| {
        path.0.iter().any(|(at, mapped)| {
            let mut bytes = [0; HOOK_SPAN as usize];
            cpu.read(*at, &mut bytes).is_err() || bytes != *mapped
        })
    })
}

pub fn fnv1a64(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: NAT-ID-1
    #[test]
    fn the_same_address_can_hold_a_new_image_instance() {
        let mut ext = Ext::default();
        note_image(&mut ext, 0x10_0000, 4096, None, b"MZ");
        let first = ext.get::<Images>().containing(0x10_0010).unwrap().instance;
        forget_image(&mut ext, 0x10_0000);
        assert!(ext.get::<Images>().containing(0x10_0010).is_none());
        note_image(&mut ext, 0x10_0000, 4096, None, b"MZ");
        let images = ext.get::<Images>();
        assert_eq!(images.revision(), 3);
        assert_ne!(images.containing(0x10_0010).unwrap().instance, first);
    }

    // spec: NAT-ID-1
    #[test]
    fn tables_name_addresses_inside_functions() {
        let table =
            Table::parse("00000000000000ff\n1000\t20\t1\tfirst\n1040\t8\t2\tsecond\n2000\tdatum\n")
                .unwrap();
        assert_eq!(table.variable("datum"), Some(0x2000));
        assert_eq!(table.variable("first"), None);
        assert!(table.at(0x2000).is_none());
        assert_eq!(table.header, 0xff);
        assert_eq!(table.at(0x101f).map(|f| &*f.name), Some("first"));
        assert!(table.at(0x1020).is_none());
        assert!(table.at(0xfff).is_none());
        assert_eq!(table.at(0x1047).map(|f| f.hash), Some(2));
        assert_eq!(table.named("second").map(|f| f.rva), Some(0x1040));
    }

    // spec: NAT-ID-1
    #[test]
    fn functions_and_tables_match_only_their_build() {
        use adv_cpu::backend::{Guest, Prot};
        const AT: u32 = 0x40_1000;
        // push imm32 with a relocated operand; ret.
        let code = [0x68, 0x00, 0x20, 0x40, 0x00, 0xc3];
        let mut masked = code;
        masked[1..5].fill(0);
        let function = Function {
            rva: 0x1000,
            size: code.len() as u32,
            hash: fnv1a64(&masked) as u32,
            name: "f".into(),
        };
        let mut cpu = adv_cpu::Cpu::new(0x1000, false).unwrap();
        cpu.map(AT, 0x1000, Prot::RX).unwrap();
        let relocated = |address| address == AT + 1;
        cpu.write(AT, &[0x68, 0x00, 0x20, 0x80, 0x10, 0xc3])
            .unwrap();
        assert!(intact(&cpu, AT, &function, relocated));
        cpu.write(AT + 5, &[0xcc]).unwrap();
        assert!(!intact(&cpu, AT, &function, relocated));

        let directory = std::env::temp_dir().join(format!("identity-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let table = directory.join("x.dll.tsv");
        std::fs::write(&table, format!("{:016x}\n1000\t6\t0\tf\n", fnv1a64(b"MZ"))).unwrap();
        let module = |headers: &[u8]| Module {
            base: 0x40_0000,
            size: 0x2000,
            instance: 0,
            name: "x.dll".into(),
            header: fnv1a64(headers),
            path: None,
            table: Some(table.clone()),
        };
        assert!(module(b"MZ").table().is_some());
        assert!(module(b"MZ\0").table().is_none());
        std::fs::remove_dir_all(&directory).unwrap();
    }

    // spec: MEDIA-GRAPH-8
    #[test]
    fn hooks_on_the_read_path_are_seen() {
        use adv_cpu::backend::{Guest, Prot};
        const BASE: u32 = 0x7bc0_0000;
        let directory = std::env::temp_dir().join(format!("read-path-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let table = directory.join("ntdll.dll.tsv");
        std::fs::write(
            &table,
            format!("{:016x}\n1010\t10\t0\tNtReadFile\n", fnv1a64(b"MZ")),
        )
        .unwrap();
        let module = Module {
            base: BASE,
            size: 0x2000,
            instance: 0,
            name: "ntdll.dll".into(),
            header: fnv1a64(b"MZ"),
            path: None,
            table: Some(table),
        };
        let mut cpu = adv_cpu::Cpu::new(0x1000, false).unwrap();
        cpu.map(BASE, 0x2000, Prot::RWX).unwrap();
        // mov eax, 6; mov edx, imm32; call edx
        cpu.write(
            BASE + 0x1010,
            &[0xb8, 6, 0, 0, 0, 0xba, 0xc4, 0xe0, 0xc0, 0x7b, 0xff, 0xd2],
        )
        .unwrap();
        let mut ext = Ext::default();
        assert!(!reads_hooked(&cpu, &ext));
        note_read_path(&cpu, &mut ext, &module);
        assert!(!reads_hooked(&cpu, &ext));
        cpu.write(BASE + 0x1010, &[0xe9, 0x23, 0x06, 0x9b, 0x84])
            .unwrap();
        assert!(reads_hooked(&cpu, &ext));
        assert_eq!(
            detect_hooks(&cpu, &ext),
            vec![("ntdll.dll!NtReadFile".into(), "jmp_rel32")]
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    // spec: NAT-ID-1
    #[test]
    fn distribution_paths_have_tables() {
        let (name, table) = table_of(Path::new("/w/lib/wine/i386-windows/NTDLL.dll")).unwrap();
        assert_eq!(name, "ntdll.dll");
        assert_eq!(table, Path::new("/w/share/hitode/identity/ntdll.dll.tsv"));
        assert!(table_of(Path::new("/game/ntdll.dll")).is_none());
    }
}
