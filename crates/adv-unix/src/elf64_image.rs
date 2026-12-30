//! Loadable AMD64 ELF image for Wine Unix libraries.
//!
//! The metadata parser stays separate. This view records symbols, RELA
//! relocations and initializers so a Win64 session can map the library.

use crate::elf64::{self, Error};
use std::collections::HashMap;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const DT_NULL: i64 = 0;
const DT_NEEDED: i64 = 1;
const DT_STRTAB: i64 = 5;
const DT_SYMTAB: i64 = 6;
const DT_RELA: i64 = 7;
const DT_RELASZ: i64 = 8;
const DT_INIT: i64 = 12;
const DT_INIT_ARRAY: i64 = 25;
const DT_INIT_ARRAYSZ: i64 = 27;
const DT_JMPREL: i64 = 23;
const DT_PLTRELSZ: i64 = 2;
const DT_PLTREL: i64 = 20;
const DT_GNU_HASH: i64 = 0x6fff_fef5;
const DT_HASH: i64 = 4;
const SHN_UNDEF: u16 = 0;
const STB_WEAK: u8 = 2;
const PAGE: u64 = 4096;

pub const R_X86_64_64: u32 = 1;
pub const R_X86_64_PC32: u32 = 2;
pub const R_X86_64_GLOB_DAT: u32 = 6;
pub const R_X86_64_JUMP_SLOT: u32 = 7;
pub const R_X86_64_RELATIVE: u32 = 8;
pub const R_X86_64_DTPMOD64: u32 = 16;
pub const R_X86_64_DTPOFF64: u32 = 17;
pub const R_X86_64_TPOFF64: u32 = 18;

#[derive(Clone, Debug)]
pub struct Segment {
    pub virtual_address: u64,
    pub memory_size: u64,
    pub writable: bool,
    pub executable: bool,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Symbol {
    pub name: String,
    pub value: u64,
    pub defined: bool,
    pub weak: bool,
}

#[derive(Clone, Debug)]
pub struct Rela {
    pub offset: u64,
    pub kind: u32,
    pub symbol: u32,
    pub addend: i64,
}

#[derive(Clone, Debug)]
pub struct Image {
    pub segments: Vec<Segment>,
    pub needed: Vec<String>,
    pub symbols: Vec<Symbol>,
    pub relocations: Vec<Rela>,
    pub init: Option<u64>,
    pub init_array: Option<(u64, u64)>,
    pub span: u64,
}

pub fn load(file: &[u8]) -> Result<Image, Error> {
    elf64::parse(file)?;
    let header = file.get(..64).ok_or(Error::Format)?;
    let phoff = u64_at(header, 32);
    let phnum = u16_at(header, 56);
    let mut segments = Vec::new();
    let mut dynamic = None;
    for index in 0..phnum {
        let at = (phoff as usize)
            .checked_add(index as usize * 56)
            .ok_or(Error::Format)?;
        let ph = file.get(at..at + 56).ok_or(Error::Format)?;
        let kind = u32_at(ph, 0);
        let flags = u32_at(ph, 4);
        let offset = u64_at(ph, 8);
        let address = u64_at(ph, 16);
        let filesz = u64_at(ph, 32);
        let memsz = u64_at(ph, 40);
        match kind {
            PT_LOAD => {
                let start = usize::try_from(offset).map_err(|_| Error::Format)?;
                let len = usize::try_from(filesz).map_err(|_| Error::Format)?;
                let data = file
                    .get(start..start + len)
                    .ok_or(Error::Extent(offset, filesz))?
                    .to_vec();
                segments.push(Segment {
                    virtual_address: address,
                    memory_size: memsz,
                    writable: flags & 2 != 0,
                    executable: flags & 1 != 0,
                    data,
                });
            }
            PT_DYNAMIC => dynamic = Some((address, filesz)),
            _ => {}
        }
    }
    let span = segments
        .iter()
        .map(|segment| {
            segment
                .virtual_address
                .saturating_add(segment.memory_size)
                .div_ceil(PAGE)
                * PAGE
        })
        .max()
        .ok_or(Error::Format)?;
    let mut image = vec![0u8; usize::try_from(span).map_err(|_| Error::Format)?];
    for segment in &segments {
        let start = segment.virtual_address as usize;
        image[start..start + segment.data.len()].copy_from_slice(&segment.data);
    }
    let tags = dynamic_tags(&image, dynamic)?;
    let strtab = tag(&tags, DT_STRTAB).ok_or(Error::Format)? as usize;
    let symtab = tag(&tags, DT_SYMTAB).ok_or(Error::Format)? as usize;
    let string = |offset: u32| -> Result<String, Error> {
        let start = strtab.checked_add(offset as usize).ok_or(Error::Format)?;
        let rest = image.get(start..).ok_or(Error::Extent(start as u64, 1))?;
        let end = rest.iter().position(|&b| b == 0).ok_or(Error::Format)?;
        Ok(String::from_utf8_lossy(&rest[..end]).into_owned())
    };
    let needed = tags
        .get(&DT_NEEDED)
        .into_iter()
        .flatten()
        .map(|&offset| string(offset as u32))
        .collect::<Result<Vec<_>, _>>()?;
    let mut count = match (tag(&tags, DT_HASH), tag(&tags, DT_GNU_HASH)) {
        (Some(hash), _) => u32_at_image(&image, hash as usize + 4)? as usize,
        (_, Some(hash)) => gnu_hash_count(&image, hash as usize)?,
        _ => 0,
    };
    let mut relocations = Vec::new();
    for (start_tag, size_tag) in [(DT_RELA, DT_RELASZ), (DT_JMPREL, DT_PLTRELSZ)] {
        let (Some(start), Some(size)) = (tag(&tags, start_tag), tag(&tags, size_tag)) else {
            continue;
        };
        if start_tag == DT_JMPREL && tag(&tags, DT_PLTREL) != Some(DT_RELA as u64) {
            return Err(Error::Invalid("PLT relocation kind"));
        }
        let mut at = start as usize;
        let end = at + size as usize;
        while at + 24 <= end {
            let offset = u64_at_image(&image, at)?;
            let info = u64_at_image(&image, at + 8)?;
            let addend = i64_at_image(&image, at + 16)?;
            let kind = (info & 0xffff_ffff) as u32;
            let symbol = (info >> 32) as u32;
            count = count.max(symbol as usize + 1);
            relocations.push(Rela {
                offset,
                kind,
                symbol,
                addend,
            });
            at += 24;
        }
    }
    let mut symbols = Vec::with_capacity(count);
    for index in 0..count {
        let at = symtab + index * 24;
        let name = u32_at_image(&image, at)?;
        let info = *image.get(at + 4).ok_or(Error::Format)?;
        let shndx = u16_at_image(&image, at + 6)?;
        let value = u64_at_image(&image, at + 8)?;
        let defined = shndx != SHN_UNDEF;
        symbols.push(Symbol {
            name: string(name)?,
            value: if defined { value } else { 0 },
            defined,
            weak: info >> 4 == STB_WEAK,
        });
    }
    Ok(Image {
        segments,
        needed,
        symbols,
        relocations,
        init: tag(&tags, DT_INIT),
        init_array: match (tag(&tags, DT_INIT_ARRAY), tag(&tags, DT_INIT_ARRAYSZ)) {
            (Some(address), Some(size)) => Some((address, size)),
            _ => None,
        },
        span,
    })
}

impl Image {
    pub fn exports(&self) -> HashMap<&str, u64> {
        self.symbols
            .iter()
            .filter(|symbol| symbol.defined && !symbol.name.is_empty())
            .map(|symbol| (symbol.name.as_str(), symbol.value))
            .collect()
    }
}

fn dynamic_tags(
    image: &[u8],
    dynamic: Option<(u64, u64)>,
) -> Result<HashMap<i64, Vec<u64>>, Error> {
    let mut tags = HashMap::new();
    let Some((address, size)) = dynamic else {
        return Ok(tags);
    };
    let mut at = address as usize;
    let end = at + size as usize;
    while at + 16 <= end && at + 16 <= image.len() {
        let kind = i64_at_image(image, at)?;
        let value = u64_at_image(image, at + 8)?;
        if kind == DT_NULL {
            break;
        }
        tags.entry(kind).or_default().push(value);
        at += 16;
    }
    Ok(tags)
}

fn tag(tags: &HashMap<i64, Vec<u64>>, kind: i64) -> Option<u64> {
    tags.get(&kind).and_then(|values| values.first().copied())
}

fn gnu_hash_count(image: &[u8], hash: usize) -> Result<usize, Error> {
    let buckets = u32_at_image(image, hash)? as usize;
    let first = u32_at_image(image, hash + 4)? as usize;
    let bloom = u32_at_image(image, hash + 8)? as usize;
    let mut count = first;
    let table = hash + 16 + bloom * 8;
    for index in 0..buckets {
        let bucket = u32_at_image(image, table + index * 4)? as usize;
        if bucket == 0 {
            continue;
        }
        let mut symbol = bucket;
        loop {
            let chain = u32_at_image(image, table + buckets * 4 + (symbol - first) * 4)?;
            count = count.max(symbol + 1);
            if chain & 1 != 0 {
                break;
            }
            symbol += 1;
        }
    }
    Ok(count)
}

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(data[at..at + 2].try_into().unwrap())
}
fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}
fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}
fn u16_at_image(image: &[u8], at: usize) -> Result<u16, Error> {
    image
        .get(at..at + 2)
        .map(|bytes| u16::from_le_bytes(bytes.try_into().unwrap()))
        .ok_or(Error::Extent(at as u64, 2))
}
fn u32_at_image(image: &[u8], at: usize) -> Result<u32, Error> {
    image
        .get(at..at + 4)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
        .ok_or(Error::Extent(at as u64, 4))
}
fn u64_at_image(image: &[u8], at: usize) -> Result<u64, Error> {
    image
        .get(at..at + 8)
        .map(|bytes| u64::from_le_bytes(bytes.try_into().unwrap()))
        .ok_or(Error::Extent(at as u64, 8))
}
fn i64_at_image(image: &[u8], at: usize) -> Result<i64, Error> {
    image
        .get(at..at + 8)
        .map(|bytes| i64::from_le_bytes(bytes.try_into().unwrap()))
        .ok_or(Error::Extent(at as u64, 8))
}
