//! Sparse AMD64 shared objects. The caller maps each PT_LOAD independently,
//! zeroes its memory tail, then applies the relocation writes before DT_INIT.
//! Virtual addresses in the file are relative to the caller's load bias.

use crate::elf64::{self, Error, Object, extent, u16_at, u32_at, u64_at};

const DT_PLTRELSZ: i64 = 2;
const DT_HASH: i64 = 4;
const DT_SYMTAB: i64 = 6;
const DT_RELA: i64 = 7;
const DT_RELASZ: i64 = 8;
const DT_RELAENT: i64 = 9;
const DT_SYMENT: i64 = 11;
const DT_INIT: i64 = 12;
const DT_PLTREL: i64 = 20;
const DT_JMPREL: i64 = 23;
const DT_INIT_ARRAY: i64 = 25;
const DT_INIT_ARRAYSZ: i64 = 27;
const DT_RELRSZ: i64 = 35;
const DT_RELR: i64 = 36;
const DT_RELRENT: i64 = 37;
const DT_SYMTABSZ: i64 = 39;
const DT_GNU_HASH: i64 = 0x6fff_fef5;
const SHT_NULL: u32 = 0;
const SHT_DYNSYM: u32 = 11;
const SECTION_SIZE: usize = 64;
const ENTRY: usize = 24; // Elf64_Sym and Elf64_Rela

pub const R_X86_64_NONE: u32 = 0;
pub const R_X86_64_64: u32 = 1;
pub const R_X86_64_PC32: u32 = 2;
pub const R_X86_64_GLOB_DAT: u32 = 6;
pub const R_X86_64_JUMP_SLOT: u32 = 7;
pub const R_X86_64_RELATIVE: u32 = 8;
pub const R_X86_64_DTPMOD64: u32 = 16;
pub const R_X86_64_DTPOFF64: u32 = 17;
pub const R_X86_64_TPOFF64: u32 = 18;

const SHN_UNDEF: u16 = 0;
const SHN_ABS: u16 = 0xfff1;
const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;
const STT_TLS: u8 = 6;
const STT_GNU_IFUNC: u8 = 10;
const STV_DEFAULT: u8 = 0;
const STV_PROTECTED: u8 = 3;

#[derive(Clone, Copy, Debug)]
pub struct Symbol<'a> {
    pub name: &'a [u8],
    pub binding: u8,
    pub kind: u8,
    pub visibility: u8,
    pub section: u16,
    pub value: u64,
    pub size: u64,
}

impl Symbol<'_> {
    fn external(self) -> bool {
        !self.name.is_empty()
            && matches!(self.binding, STB_GLOBAL | STB_WEAK)
            && matches!(self.kind, 0..=2 | STT_TLS) // NOTYPE, OBJECT, FUNC, TLS
    }

    pub fn exported(self) -> bool {
        self.section != SHN_UNDEF
            && self.external()
            && matches!(self.visibility, STV_DEFAULT | STV_PROTECTED)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Rela {
    pub offset: u64,
    pub kind: u32,
    pub symbol: u32,
    pub addend: i64,
}

impl Rela {
    fn is_tls(self) -> bool {
        matches!(
            self.kind,
            R_X86_64_DTPMOD64 | R_X86_64_DTPOFF64 | R_X86_64_TPOFF64
        )
    }

    fn resolve<'a>(
        self,
        symbols: &[Symbol<'a>],
        bias: u64,
        tls: Option<TlsLayout>,
        lookup: &mut impl FnMut(Symbol<'a>) -> Option<Definition>,
    ) -> Result<Definition, Error> {
        let local = |offset| {
            if self.is_tls() {
                Ok(Definition::Tls {
                    layout: tls.ok_or(Error::Invalid("missing TLS layout"))?,
                    offset,
                })
            } else {
                Ok(Definition::Address(offset))
            }
        };
        if self.symbol == 0 {
            return local(0);
        }
        let symbol = symbols[self.symbol as usize];
        if symbol.visibility == STV_DEFAULT
            && symbol.external()
            && let Some(def) = lookup(symbol)
        {
            return Ok(def);
        }
        if symbol.section == SHN_UNDEF {
            if symbol.binding != STB_WEAK {
                return Err(Error::Invalid("undefined symbol"));
            }
            return Ok(if self.is_tls() {
                Definition::UndefinedWeakTls
            } else {
                Definition::Address(0)
            });
        }
        if self.is_tls() || symbol.section == SHN_ABS {
            return local(symbol.value);
        }
        let address = bias
            .checked_add(symbol.value)
            .ok_or(Error::Invalid("symbol address"))?;
        Ok(Definition::Address(address))
    }
}

/// ELF module number and (for static TLS) the signed displacement from FS
/// to the beginning of this module's block. STT_TLS values are block offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TlsLayout {
    pub module_id: u64,
    pub tp_offset: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Definition {
    Address(u64),
    Tls { layout: TlsLayout, offset: u64 },
    UndefinedWeakTls,
}

#[derive(Debug)]
pub struct Image<'a> {
    pub object: Object<'a>,
    pub symbols: Vec<Symbol<'a>>,
    pub relocations: Vec<Rela>,
    pub init: Option<u64>,
    /// Guest virtual address and byte length of the relocated pointer array.
    pub init_array: Option<(u64, u64)>,
}

fn tag(obj: &Object<'_>, tag: i64) -> Result<Option<u64>, Error> {
    let mut values = obj.dynamic().filter(|entry| entry.tag == tag);
    let value = values.next().map(|entry| entry.value);
    if values.next().is_some() {
        return Err(Error::Invalid("duplicate dynamic tag"));
    }
    Ok(value)
}

fn table(obj: &Object<'_>, start: i64, size: i64) -> Result<Option<(u64, u64)>, Error> {
    match (tag(obj, start)?, tag(obj, size)?) {
        (Some(address), Some(size)) => Ok(Some((address, size))),
        (None, None) => Ok(None),
        _ => Err(Error::Invalid("incomplete dynamic table descriptor")),
    }
}

// With no hashed exports, an ELF section can still bound the unhashed
// imports. It must describe the very same file bytes as DT_SYMTAB.
fn dynsym_section_count(obj: &Object<'_>, file: &[u8]) -> Result<Option<u64>, Error> {
    let offset = u64_at(file, 40);
    let mut count = usize::from(u16_at(file, 60));
    if offset == 0 && count == 0 {
        return Ok(None);
    }
    if offset < 64 || usize::from(u16_at(file, 58)) != SECTION_SIZE {
        return Err(Error::Invalid("section header table"));
    }
    let section_zero = extent(file, offset, SECTION_SIZE as u64)?;
    if u32_at(section_zero, 4) != SHT_NULL {
        return Err(Error::Invalid("reserved section header"));
    }
    if count == 0 {
        // Extended numbering stores the section count in section zero's sh_size.
        count = usize::try_from(u64_at(section_zero, 32))
            .map_err(|_| Error::Invalid("section count"))?;
    }
    let size = count
        .checked_mul(SECTION_SIZE)
        .ok_or(Error::Invalid("section header table"))?;
    let table = extent(file, offset, size as u64)?;
    let address = tag(obj, DT_SYMTAB)?.ok_or(Error::Invalid("missing symbol table"))?;
    let (load, at) = elf64::load_at(&obj.segments, address)?;
    let mut entries = None;
    for sh in table.as_chunks::<SECTION_SIZE>().0.iter().skip(1) {
        if u32_at(sh, 4) != SHT_DYNSYM || u64_at(sh, 16) != address {
            continue;
        }
        let size = u64_at(sh, 32);
        if entries.is_some()
            || u64_at(sh, 56) != ENTRY as u64
            || !size.is_multiple_of(ENTRY as u64)
            || load.file_offset.checked_add(at) != Some(u64_at(sh, 24))
        {
            return Err(Error::Invalid("dynamic symbol section"));
        }
        extent(load.data, at, size)?;
        entries = Some(size / ENTRY as u64);
    }
    Ok(entries)
}

// The GNU hash buckets point into a sorted suffix. Only the last nonempty
// bucket needs a chain walk. All arithmetic starts from bounded u32 fields.
fn gnu_count(obj: &Object<'_>, file: &[u8], hash: u64, known: Option<u64>) -> Result<u64, Error> {
    let data = obj.file_tail(hash)?;
    let header = extent(data, 0, 16)?;
    let buckets = u64::from(u32_at(header, 0));
    let first = u64::from(u32_at(header, 4));
    let bloom = u64::from(u32_at(header, 8));
    if buckets == 0 || !bloom.is_power_of_two() {
        return Err(Error::Invalid("GNU hash header"));
    }
    let start = 16 + bloom * 8;
    let mut last = 0;
    for entry in extent(data, start, buckets * 4)?.as_chunks::<4>().0 {
        let index = u64::from(u32_at(entry, 0));
        if index != 0 && index < first {
            return Err(Error::Invalid("GNU hash bucket"));
        }
        last = last.max(index);
    }
    if last == 0 {
        let count = match known {
            Some(count) => count,
            None => dynsym_section_count(obj, file)?.unwrap_or(first),
        };
        if count < first {
            return Err(Error::Invalid("inconsistent symbol count"));
        }
        return Ok(count);
    }
    let mut at = start + buckets * 4 + (last - first) * 4;
    loop {
        let word = u32_at(extent(data, at, 4)?, 0);
        last += 1;
        if word & 1 != 0 {
            return Ok(last);
        }
        at += 4;
    }
}

fn symbols<'a>(obj: &Object<'a>, file: &[u8]) -> Result<Vec<Symbol<'a>>, Error> {
    let mut count = None;
    if let Some(size) = tag(obj, DT_SYMTABSZ)? {
        if !size.is_multiple_of(ENTRY as u64) {
            return Err(Error::Invalid("partial symbol entry"));
        }
        count = Some(size / ENTRY as u64);
    }
    if let Some(hash) = tag(obj, DT_HASH)? {
        let data = obj.file_tail(hash)?;
        let header = extent(data, 0, 8)?;
        let buckets = u64::from(u32_at(header, 0));
        let chains = u64::from(u32_at(header, 4));
        extent(data, 8, (buckets + chains) * 4)?;
        if count.replace(chains).is_some_and(|size| size != chains) {
            return Err(Error::Invalid("inconsistent symbol count"));
        }
    }
    if let Some(hash) = tag(obj, DT_GNU_HASH)? {
        let entries = gnu_count(obj, file, hash, count)?;
        if count.replace(entries).is_some_and(|size| size != entries) {
            return Err(Error::Invalid("inconsistent symbol count"));
        }
    }
    let Some(start) = tag(obj, DT_SYMTAB)? else {
        if count.is_some() || tag(obj, DT_SYMENT)?.is_some() {
            return Err(Error::Invalid("missing symbol table"));
        }
        return Ok(Vec::new());
    };
    let count = count.ok_or(Error::Invalid("missing symbol count"))?;
    if tag(obj, DT_SYMENT)? != Some(ENTRY as u64) {
        return Err(Error::Invalid("symbol entry size"));
    }
    let size = count
        .checked_mul(ENTRY as u64)
        .ok_or(Error::Invalid("symbol count"))?;
    let data = extent(obj.file_tail(start)?, 0, size)?;
    data.as_chunks::<ENTRY>()
        .0
        .iter()
        .map(|entry| {
            let name = u32_at(entry, 0);
            Ok(Symbol {
                name: if name == 0 {
                    &[]
                } else {
                    obj.string(u64::from(name))?
                },
                binding: entry[4] >> 4,
                kind: entry[4] & 15,
                visibility: entry[5] & 3,
                section: u16_at(entry, 6),
                value: u64_at(entry, 8),
                size: u64_at(entry, 16),
            })
        })
        .collect()
}

pub fn load(file: &[u8]) -> Result<Image<'_>, Error> {
    let object = elf64::parse(file)?;
    for name in object.needed() {
        name?;
    }
    object.soname()?;
    if object
        .dynamic()
        .any(|entry| matches!(entry.tag, DT_RELR | DT_RELRSZ | DT_RELRENT))
    {
        return Err(Error::Invalid("unsupported RELR table"));
    }
    let symbols = symbols(&object, file)?;
    let rela = table(&object, DT_RELA, DT_RELASZ)?;
    let plt = table(&object, DT_JMPREL, DT_PLTRELSZ)?;
    let entry = tag(&object, DT_RELAENT)?;
    if (rela.is_some() || entry.is_some()) && entry != Some(ENTRY as u64) {
        return Err(Error::Invalid("RELA entry size"));
    }
    if tag(&object, DT_PLTREL)? != plt.map(|_| DT_RELA as u64) {
        return Err(Error::Invalid("PLT relocation kind"));
    }
    let mut relocations = Vec::new();
    for (address, size) in [rela, plt].into_iter().flatten() {
        if !size.is_multiple_of(ENTRY as u64) {
            return Err(Error::Invalid("partial RELA entry"));
        }
        if size == 0 {
            continue;
        }
        let data = extent(object.file_tail(address)?, 0, size)?;
        for row in data.as_chunks::<ENTRY>().0 {
            let offset = u64_at(row, 0);
            let kind = u32_at(row, 8);
            let symbol = u32_at(row, 12);
            let width = match kind {
                R_X86_64_NONE => continue,
                R_X86_64_PC32 => 4,
                R_X86_64_RELATIVE if symbol == 0 => 8,
                R_X86_64_64 | R_X86_64_GLOB_DAT | R_X86_64_JUMP_SLOT | R_X86_64_DTPMOD64
                | R_X86_64_DTPOFF64 | R_X86_64_TPOFF64 => 8,
                _ => return Err(Error::Invalid("AMD64 relocation")),
            };
            object.mapped(offset, width)?;
            let rela = Rela {
                offset,
                kind,
                symbol,
                addend: u64_at(row, 16) as i64,
            };
            if symbol != 0 {
                let target = symbols
                    .get(symbol as usize)
                    .ok_or(Error::Invalid("relocation symbol index"))?;
                if target.kind == STT_GNU_IFUNC && target.section != SHN_UNDEF {
                    return Err(Error::Invalid("unsupported GNU IFUNC relocation"));
                }
                if rela.is_tls() != (target.kind == STT_TLS) {
                    return Err(Error::Invalid("relocation symbol type"));
                }
            }
            relocations.push(rela);
        }
    }
    let init = tag(&object, DT_INIT)?.filter(|&address| address != 0);
    if let Some(address) = init {
        object.mapped(address, 1)?;
    }
    let init_array = table(&object, DT_INIT_ARRAY, DT_INIT_ARRAYSZ)?;
    if let Some((address, size)) = init_array {
        if !size.is_multiple_of(8) {
            return Err(Error::Invalid("initializer array"));
        }
        if size != 0 {
            object.mapped(address, size)?;
        }
    }
    Ok(Image {
        object,
        symbols,
        relocations,
        init,
        init_array,
    })
}

impl<'a> Image<'a> {
    pub fn exports(&self) -> impl Iterator<Item = Symbol<'a>> + '_ {
        self.symbols.iter().copied().filter(|s| s.exported())
    }

    /// Resolve interposable symbols in the caller's lookup scope. Local, hidden
    /// and protected definitions bind here. No host pointer enters the image.
    pub fn relocate(
        &self,
        bias: u64,
        tls: Option<TlsLayout>,
        mut lookup: impl FnMut(Symbol<'a>) -> Option<Definition>,
        mut write: impl FnMut(u64, &[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        for segment in &self.object.segments {
            bias.checked_add(segment.virtual_address)
                .and_then(|start| start.checked_add(segment.memory_size))
                .ok_or(Error::Invalid("loaded extent"))?;
        }
        for rela in &self.relocations {
            let place = bias
                .checked_add(rela.offset)
                .ok_or(Error::Invalid("relocation address"))?;
            let definition = rela.resolve(&self.symbols, bias, tls, &mut lookup)?;
            let value = match (rela.kind, definition) {
                (R_X86_64_RELATIVE, _) => bias.checked_add_signed(rela.addend),
                (R_X86_64_64, Definition::Address(s)) => s.checked_add_signed(rela.addend),
                (R_X86_64_GLOB_DAT | R_X86_64_JUMP_SLOT, Definition::Address(s)) => Some(s),
                (R_X86_64_PC32, Definition::Address(s)) => {
                    let delta = i128::from(s) + i128::from(rela.addend) - i128::from(place);
                    let displacement =
                        i32::try_from(delta).map_err(|_| Error::Invalid("PC32 displacement"))?;
                    write(place, &displacement.to_le_bytes())?;
                    continue;
                }
                // glibc's AMD64 loader leaves the TLS slots untouched if
                // there is no defining module or symbol for a weak import.
                (
                    R_X86_64_DTPMOD64 | R_X86_64_DTPOFF64 | R_X86_64_TPOFF64,
                    Definition::UndefinedWeakTls,
                ) => continue,
                (R_X86_64_DTPMOD64, Definition::Tls { layout, .. }) => Some(layout.module_id),
                (R_X86_64_DTPOFF64 | R_X86_64_TPOFF64, Definition::Tls { layout, offset }) => {
                    let base = if rela.kind == R_X86_64_TPOFF64 {
                        layout
                            .tp_offset
                            .ok_or(Error::Invalid("dynamic TLS module"))?
                    } else {
                        0
                    };
                    i64::try_from(i128::from(base) + i128::from(offset) + i128::from(rela.addend))
                        .ok()
                        .map(|v| v as u64)
                }
                _ => return Err(Error::Invalid("relocation definition")),
            }
            .ok_or(Error::Invalid("relocation overflow"))?;
            write(place, &value.to_le_bytes())?;
        }
        Ok(())
    }
}
