//! AMD64 ELF64 metadata for Wine's Unix components. Sparse load extents borrow
//! bytes from the file; dynamic tags are decoded without mapping or loading a library.

use thiserror::Error;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_TLS: u32 = 7;
const DT_NULL: i64 = 0;
const DT_NEEDED: i64 = 1;
const DT_STRTAB: i64 = 5;
const DT_STRSZ: i64 = 10;
const DT_SONAME: i64 = 14;
const PROGRAM_SIZE: usize = 56;
const DYNAMIC_SIZE: usize = 16;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    #[error("not an AMD64 ELF64 shared object")]
    Format,
    #[error("ELF64 extent out of bounds at {0:#x} (+{1:#x})")]
    Extent(u64, u64),
    #[error("invalid ELF64 {0}")]
    Invalid(&'static str),
}

#[derive(Clone, Copy, Debug)]
pub struct LoadSegment<'a> {
    pub virtual_address: u64,
    pub memory_size: u64,
    pub flags: u32,
    pub alignment: u64,
    pub data: &'a [u8],
    pub file_offset: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DynamicEntry {
    pub tag: i64,
    pub value: u64,
}

#[derive(Debug)]
pub struct Object<'a> {
    pub segments: Vec<LoadSegment<'a>>,
    /// Per-thread initialization template and zero fill, independent of PT_LOAD.
    pub tls: Option<LoadSegment<'a>>,
    dynamic: &'a [[u8; DYNAMIC_SIZE]],
    strings: &'a [u8],
}

pub fn parse(file: &[u8]) -> Result<Object<'_>, Error> {
    let header = extent(file, 0, 64)?;
    if header[..7] != *b"\x7fELF\x02\x01\x01"
        || u16_at(header, 16) != 3 // ET_DYN
        || u16_at(header, 18) != 62 // EM_X86_64
        || u32_at(header, 20) != 1
        || u16_at(header, 52) != 64
    {
        return Err(Error::Format);
    }
    let table = u64_at(header, 32);
    let count = u16_at(header, 56);
    if table < 64 || u16_at(header, 54) as usize != PROGRAM_SIZE || count == 0 || count == u16::MAX
    {
        return Err(Error::Invalid("program header table"));
    }
    let program = extent(file, table, u64::from(count) * PROGRAM_SIZE as u64)?;
    let mut segments = Vec::new();
    segments
        .try_reserve(usize::from(count))
        .map_err(|_| Error::Invalid("program table allocation"))?;
    let mut dynamic_segment = None;
    let mut tls = None;
    for ph in program.as_chunks::<PROGRAM_SIZE>().0 {
        let kind = u32_at(ph, 0);
        if !matches!(kind, PT_LOAD | PT_DYNAMIC | PT_TLS) {
            continue;
        }
        let offset = u64_at(ph, 8);
        let address = u64_at(ph, 16);
        let file_size = u64_at(ph, 32);
        let memory_size = u64_at(ph, 40);
        if file_size > memory_size || address.checked_add(memory_size).is_none() {
            return Err(Error::Extent(address, memory_size));
        }
        let data = if file_size == 0 {
            &[][..]
        } else {
            extent(file, offset, file_size)?
        };
        if kind == PT_DYNAMIC {
            if dynamic_segment.replace((address, offset, data)).is_some() {
                return Err(Error::Invalid("duplicate dynamic segment"));
            }
            continue;
        }
        let alignment = u64_at(ph, 48);
        if alignment > 1
            && (!alignment.is_power_of_two() || offset % alignment != address % alignment)
        {
            return Err(Error::Invalid("load segment alignment"));
        }
        let segment = LoadSegment {
            virtual_address: address,
            memory_size,
            flags: u32_at(ph, 4),
            alignment,
            data,
            file_offset: offset,
        };
        if kind == PT_TLS {
            if tls.replace(segment).is_some() {
                return Err(Error::Invalid("duplicate TLS segment"));
            }
        } else if memory_size != 0 {
            segments.push(segment);
        }
    }
    segments.sort_unstable_by_key(|segment| segment.virtual_address);
    if segments.is_empty()
        || segments
            .windows(2)
            .any(|pair| pair[1].virtual_address - pair[0].virtual_address < pair[0].memory_size)
    {
        return Err(Error::Invalid("missing or overlapping load segments"));
    }

    let dynamic = if let Some((address, offset, data)) = dynamic_segment {
        let (load, at) = load_at(&segments, address)?;
        if load.file_offset.checked_add(at) != Some(offset) {
            return Err(Error::Invalid("dynamic segment file mapping"));
        }
        extent(load.data, at, data.len() as u64)?;
        let (entries, tail) = data.as_chunks::<DYNAMIC_SIZE>();
        let end = entries
            .iter()
            .position(|entry| decode(entry).tag == DT_NULL)
            .ok_or(Error::Invalid("unterminated dynamic table"))?;
        if !tail.is_empty() {
            return Err(Error::Invalid("partial dynamic entry"));
        }
        &entries[..end]
    } else {
        &[][..]
    };

    let (mut string_address, mut string_size, mut soname) = (None, None, None);
    let mut needed = false;
    for entry in dynamic.iter().map(decode) {
        let previous = match entry.tag {
            DT_STRTAB => string_address.replace(entry.value),
            DT_STRSZ => string_size.replace(entry.value),
            DT_SONAME => soname.replace(entry.value),
            DT_NEEDED => {
                needed = true;
                None
            }
            _ => None,
        };
        if previous.is_some() {
            return Err(Error::Invalid("duplicate dynamic string metadata"));
        }
    }
    let strings = match (string_address, string_size) {
        (Some(address), Some(size)) => {
            let (load, at) = load_at(&segments, address)?;
            extent(load.data, at, size)?
        }
        (None, None) if !needed && soname.is_none() => &[][..],
        _ => return Err(Error::Invalid("missing dynamic string table")),
    };

    Ok(Object {
        segments,
        tls,
        dynamic,
        strings,
    })
}

impl<'a> Object<'a> {
    /// Raw dynamic tag/value pairs, excluding the null terminator.
    pub fn dynamic(&self) -> impl Iterator<Item = DynamicEntry> + '_ {
        self.dynamic.iter().map(decode)
    }

    pub fn soname(&self) -> Result<Option<&'a [u8]>, Error> {
        self.dynamic()
            .find(|entry| entry.tag == DT_SONAME)
            .map(|entry| self.string(entry.value))
            .transpose()
    }

    pub fn needed(&self) -> impl Iterator<Item = Result<&'a [u8], Error>> + '_ {
        self.dynamic()
            .filter(|entry| entry.tag == DT_NEEDED)
            .map(|entry| self.string(entry.value))
    }

    pub(crate) fn mapped(&self, address: u64, size: u64) -> Result<(), Error> {
        let (load, at) = load_at(&self.segments, address)?;
        if size > load.memory_size - at {
            return Err(Error::Extent(address, size));
        }
        Ok(())
    }

    pub(crate) fn file_tail(&self, address: u64) -> Result<&'a [u8], Error> {
        let (load, at) = load_at(&self.segments, address)?;
        load.data
            .get(usize::try_from(at).map_err(|_| Error::Extent(address, 1))?..)
            .ok_or(Error::Extent(address, 1))
    }

    pub(crate) fn string(&self, offset: u64) -> Result<&'a [u8], Error> {
        let available = (self.strings.len() as u64)
            .checked_sub(offset)
            .ok_or(Error::Invalid("dynamic string index"))?;
        let tail = extent(self.strings, offset, available)?;
        let end = tail
            .iter()
            .position(|&byte| byte == 0)
            .filter(|end| *end != 0)
            .ok_or(Error::Invalid("empty or unterminated dynamic string"))?;
        Ok(&tail[..end])
    }
}

pub(crate) fn extent(data: &[u8], start: u64, len: u64) -> Result<&[u8], Error> {
    let end = start
        .checked_add(len)
        .and_then(|end| usize::try_from(end).ok())
        .ok_or(Error::Extent(start, len))?;
    // A representable end proves the smaller start is representable.
    data.get(start as usize..end)
        .ok_or(Error::Extent(start, len))
}

pub(crate) fn load_at<'a>(
    segments: &[LoadSegment<'a>],
    address: u64,
) -> Result<(LoadSegment<'a>, u64), Error> {
    let index = segments.partition_point(|segment| segment.virtual_address <= address);
    let segment = *index
        .checked_sub(1)
        .and_then(|index| segments.get(index))
        .ok_or(Error::Extent(address, 1))?;
    let offset = address - segment.virtual_address;
    if offset >= segment.memory_size {
        return Err(Error::Extent(address, 1));
    }
    Ok((segment, offset))
}

fn decode(entry: &[u8; DYNAMIC_SIZE]) -> DynamicEntry {
    DynamicEntry {
        tag: u64_at(entry, 0) as i64,
        value: u64_at(entry, 8),
    }
}

// Callers hold the complete fixed header or record before reading its fields.
pub(crate) fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(data[at..at + 2].try_into().unwrap())
}

pub(crate) fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

pub(crate) fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}
