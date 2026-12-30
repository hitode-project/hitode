use crate::{
    CoffHeader, DataDir, Export, ExportTarget, Import, ImportModule, ImportName, PeError, Result,
    Section, add, dir, file_flags, le16, le32, parse_dirs, reserve, scn,
};

/// AMD64 PE32+ headers. Image addresses and allocation sizes are 64-bit; all
/// relative virtual addresses, section sizes, and directory entries remain 32-bit.
#[derive(Clone, Debug)]
pub struct Pe64Headers {
    pub characteristics: u16,
    pub timestamp: u32,
    pub image_base: u64,
    pub entry_rva: u32,
    pub size_of_image: u32,
    pub size_of_headers: u32,
    pub section_alignment: u32,
    pub file_alignment: u32,
    pub subsystem: u16,
    pub dll_characteristics: u16,
    pub stack_reserve: u64,
    pub stack_commit: u64,
    pub heap_reserve: u64,
    pub heap_commit: u64,
    /// Offset (and RVA) of the PE signature.
    pub nt_headers: u32,
    pub dirs: [DataDir; 16],
    pub sections: Vec<Section>,
    section_table_end: usize,
}

impl Pe64Headers {
    /// Read metadata without allocating a mapped image or interpreting directory payloads.
    pub fn parse(file: &[u8]) -> Result<Self> {
        const FIXED_SIZE: usize = 112;
        let header = CoffHeader::parse(file)?;
        if header.machine != 0x8664 {
            return Err(PeError::NotAmd64(header.machine));
        }
        let opt_end = header.optional_end()?;
        let oh = file
            .get(header.optional_start..opt_end)
            .filter(|oh| oh.len() >= FIXED_SIZE)
            .ok_or_else(|| PeError::Malformed("PE32+ optional header truncated".into()))?;
        if le16(oh, 0)? != 0x20b {
            return Err(PeError::Malformed("optional header is not PE32+".into()));
        }
        let image_base = le64(oh, 24)?;
        let size_of_image = le32(oh, 56)?;
        if size_of_image == 0 || image_base.checked_add(u64::from(size_of_image)).is_none() {
            return Err(PeError::Malformed("invalid PE32+ image range".into()));
        }
        Ok(Self {
            characteristics: header.characteristics,
            timestamp: header.timestamp,
            image_base,
            entry_rva: le32(oh, 16)?,
            size_of_image,
            size_of_headers: le32(oh, 60)?,
            section_alignment: le32(oh, 32)?,
            file_alignment: le32(oh, 36)?,
            subsystem: le16(oh, 68)?,
            dll_characteristics: le16(oh, 70)?,
            stack_reserve: le64(oh, 72)?,
            stack_commit: le64(oh, 80)?,
            heap_reserve: le64(oh, 88)?,
            heap_commit: le64(oh, 96)?,
            nt_headers: header.nt_headers,
            dirs: parse_dirs(&oh[FIXED_SIZE..], le32(oh, 108)?)?,
            sections: header.sections(file, opt_end)?,
            section_table_end: header.section_table_end(opt_end)?,
        })
    }
}

fn le64(bytes: &[u8], off: usize) -> Result<u64> {
    bytes
        .get(off..)
        .and_then(<[u8]>::first_chunk::<8>)
        .map(|word| u64::from_le_bytes(*word))
        .ok_or(PeError::OutOfImage {
            rva: off as u32,
            len: 8,
        })
}

const PAGE: u32 = 0x1000;
const DIR64: u16 = 10;
const ORDINAL64: u64 = 1 << 63;

fn round_page(size: u32) -> Result<u32> {
    size.checked_next_multiple_of(PAGE)
        .ok_or_else(|| PeError::Malformed("PE32+ page extent overflows".into()))
}

/// One nonoverlapping virtual range. Copy the initialized data to its start and
/// zero the remaining bytes. Guest mapping and protection belong to the loader.
#[derive(Clone, Copy, Debug)]
pub struct Pe64Region<'a> {
    pub rva: u32,
    pub virtual_size: u32,
    pub characteristics: u32,
    pub data: &'a [u8],
}

/// Static TLS metadata from an AMD64 image at its preferred base.
/// Raw template end is exclusive. All address fields are guest VAs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pe64Tls {
    pub raw_start_va: u64,
    pub raw_end_va: u64,
    pub index_va: u64,
    pub callbacks_va: u64,
    pub zero_fill: u32,
    pub characteristics: u32,
}

/// AMD64 function-table record. The end RVA is exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pe64RuntimeFunction {
    pub begin_rva: u32,
    pub end_rva: u32,
    /// Unwind data as stored; this reader does not interpret or follow it.
    pub unwind_data: u32,
}

/// One 64-bit write for a rebased image, relative to the mapped base.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pe64Fixup {
    pub rva: u32,
    pub value: u64,
}

/// A checked, sparse AMD64 image layout. The only owned allocations are metadata;
/// section data borrows the input, and neither BSS nor gaps allocate host buffers.
#[derive(Debug)]
pub struct Pe64Image<'a> {
    headers: Pe64Headers,
    mapped_size: u32,
    regions: Vec<Pe64Region<'a>>,
}

impl<'a> Pe64Image<'a> {
    /// Build the preferred-base layout, without applying fixups or resolving imports.
    pub fn parse(file: &'a [u8]) -> Result<Self> {
        let headers = Pe64Headers::parse(file)?;
        let mapped_size = round_page(headers.size_of_image)?;
        headers
            .image_base
            .checked_add(u64::from(mapped_size))
            .ok_or_else(|| PeError::Malformed("PE32+ mapped address range overflows".into()))?;
        let page_sections = headers.section_alignment >= PAGE;
        let extent = |size| {
            if page_sections {
                round_page(size)
            } else {
                Ok(size)
            }
        };

        let header_len = headers.size_of_headers as usize;
        let header_data = file
            .get(..header_len)
            .filter(|bytes| bytes.len() >= headers.section_table_end)
            .ok_or_else(|| PeError::Malformed("PE32+ mapped headers are truncated".into()))?;
        let mut regions = Vec::new();
        reserve(&mut regions, headers.sections.len() + 1)?;
        regions.push(Pe64Region {
            rva: 0,
            virtual_size: extent(headers.size_of_headers)?,
            characteristics: scn::MEM_READ,
            data: header_data,
        });
        for s in &headers.sections {
            let virtual_size = extent(s.mem_size())?;
            if virtual_size == 0 {
                continue;
            }
            if page_sections && !s.virtual_address.is_multiple_of(PAGE) {
                return Err(PeError::Malformed(format!(
                    "section {} is not page-aligned",
                    s.name
                )));
            }
            let data = if s.raw_size == 0 {
                &[][..]
            } else {
                let start = s.raw_offset as usize;
                let data = start
                    .checked_add(s.raw_size as usize)
                    .and_then(|end| file.get(start..end))
                    .ok_or_else(|| {
                        PeError::Malformed(format!("section {} raw data truncated", s.name))
                    })?;
                // Like PE32, retain raw padding in the final virtual page
                // without allowing excess raw pages to overwrite another section.
                &data[..data.len().min(virtual_size as usize)]
            };
            regions.push(Pe64Region {
                rva: s.virtual_address,
                virtual_size,
                characteristics: s.characteristics,
                data,
            });
        }

        regions.sort_unstable_by_key(|region| region.rva);
        let mut previous_end = 0;
        for region in &regions {
            let end = region
                .rva
                .checked_add(region.virtual_size)
                .filter(|&end| end <= mapped_size && region.rva >= previous_end)
                .ok_or_else(|| {
                    PeError::Malformed("overlapping or out-of-image PE32+ region".into())
                })?;
            previous_end = end;
        }
        Ok(Self {
            headers,
            mapped_size,
            regions,
        })
    }

    pub fn headers(&self) -> &Pe64Headers {
        &self.headers
    }

    pub fn mapped_size(&self) -> u32 {
        self.mapped_size
    }

    pub fn regions(&self) -> &[Pe64Region<'a>] {
        &self.regions
    }

    pub fn is_dll(&self) -> bool {
        self.headers.characteristics & file_flags::DLL != 0
    }

    /// Decode normal AMD64 imports without loading modules or changing the IAT.
    pub fn imports(&self) -> Result<Vec<ImportModule>> {
        let directory = self.headers.dirs[dir::IMPORT];
        if directory.rva == 0 {
            return if directory.size == 0 {
                Ok(Vec::new())
            } else {
                Err(PeError::Malformed(
                    "PE32+ import directory has no RVA".into(),
                ))
            };
        }

        // Bounds on actual mapped records and the zero descriptor determine
        // the table extent, not the optional header's advisory directory size.
        let mut budget = 16 * 1024 * 1024;
        let mut rva = directory.rva;
        let mut modules = Vec::new();
        loop {
            let mut desc = [0; 20];
            charge_metadata(&mut budget, desc.len())?;
            self.read(rva, &mut desc)?;
            if desc == [0; 20] {
                return Ok(modules);
            }
            let (lookup, name, iat) = (le32(&desc, 0)?, le32(&desc, 12)?, le32(&desc, 16)?);
            if name == 0 || iat == 0 {
                return Err(PeError::Malformed(
                    "PE32+ import descriptor omits its name or IAT".into(),
                ));
            }
            let dll = self.symbol_string(name, &mut budget)?;
            let imports =
                self.import_thunks(if lookup == 0 { iat } else { lookup }, iat, &mut budget)?;
            reserve(&mut modules, 1)?;
            modules.push(ImportModule { dll, imports });
            rva = add(rva, desc.len() as u32)?;
        }
    }

    fn import_thunks(
        &self,
        mut lookup: u32,
        mut iat: u32,
        budget: &mut usize,
    ) -> Result<Vec<Import>> {
        let mut imports = Vec::new();
        loop {
            let mut bytes = [0; 8];
            charge_metadata(budget, bytes.len())?;
            self.read(lookup, &mut bytes)?;
            let value = u64::from_le_bytes(bytes);
            if value == 0 {
                return Ok(imports);
            }
            self.locate(iat, bytes.len() as u32)?;
            let name = if value & ORDINAL64 != 0 {
                if value & !(ORDINAL64 | u64::from(u16::MAX)) != 0 {
                    return Err(PeError::Malformed("invalid PE32+ ordinal thunk".into()));
                }
                ImportName::Ordinal(value as u16)
            } else {
                // A name thunk is a 31-bit RVA, never a truncated guest VA.
                let rva = u32::try_from(value)
                    .ok()
                    .filter(|&rva| rva < 1 << 31)
                    .ok_or_else(|| PeError::Malformed("invalid PE32+ name thunk RVA".into()))?;
                let mut hint = [0; 2];
                self.read(rva, &mut hint)?;
                ImportName::Name {
                    hint: u16::from_le_bytes(hint),
                    name: self.symbol_string(add(rva, 2)?, budget)?,
                }
            };
            reserve(&mut imports, 1)?;
            imports.push(Import { name, iat_rva: iat });
            lookup = add(lookup, bytes.len() as u32)?;
            iat = add(iat, bytes.len() as u32)?;
        }
    }

    fn symbol_string(&self, rva: u32, budget: &mut usize) -> Result<String> {
        let (region, offset) = self.locate(rva, 1)?;
        let data = region.data.get(offset..).unwrap_or_default();
        let search = &data[..data.len().min(*budget)];
        let end = if let Some(end) = search.iter().position(|&byte| byte == 0) {
            end
        } else if search.len() == data.len() && region.data.len() < region.virtual_size as usize {
            // A string ending in the raw bytes may use the first zero-filled byte.
            data.len()
        } else {
            return Err(PeError::Malformed(
                "unterminated or oversized PE32+ symbol name".into(),
            ));
        };
        if end == 0 {
            return Err(PeError::Malformed("empty PE32+ symbol name".into()));
        }
        charge_metadata(budget, end + 1)?;
        Ok(String::from_utf8_lossy(&data[..end]).into_owned())
    }

    /// Decode named and ordinal-only exports. Forwarders are reported as strings,
    /// not resolved; an RVA may name data rather than executable instructions.
    pub fn exports(&self) -> Result<Vec<Export>> {
        let directory = self.headers.dirs[dir::EXPORT];
        if directory.rva == 0 && directory.size == 0 {
            return Ok(Vec::new());
        }
        if directory.rva == 0 || directory.size < 40 {
            return Err(PeError::Malformed("invalid PE32+ export directory".into()));
        }
        let export = self.initialized_bytes(directory.rva, directory.size)?;
        let (base, nfuncs, nnames) = (le32(export, 16)?, le32(export, 20)?, le32(export, 24)?);
        if nfuncs != 0 {
            u16::try_from(add(base, nfuncs - 1)?)
                .map_err(|_| PeError::Malformed("PE32+ export ordinal exceeds u16".into()))?;
        }
        let table = |rva, count: u32, width| {
            if count == 0 {
                return Ok(&[][..]);
            }
            if rva == 0 {
                return Err(PeError::Malformed("missing PE32+ export array RVA".into()));
            }
            let size = count
                .checked_mul(width)
                .ok_or_else(|| PeError::Malformed("PE32+ export array size overflows".into()))?;
            self.initialized_bytes(rva, size)
        };
        let funcs = table(le32(export, 28)?, nfuncs, 4)?.as_chunks::<4>().0;
        let names = table(le32(export, 32)?, nnames, 4)?.as_chunks::<4>().0;
        let ords = table(le32(export, 36)?, nnames, 2)?.as_chunks::<2>().0;
        let mut budget = 16 * 1024 * 1024;
        let target = |rva: u32, budget: &mut usize| {
            if let Some(offset) = rva
                .checked_sub(directory.rva)
                .filter(|&offset| offset < directory.size)
            {
                let data = &export[offset as usize..];
                let end = data[..data.len().min(*budget)]
                    .iter()
                    .position(|&byte| byte == 0)
                    .filter(|end| *end != 0)
                    .ok_or_else(|| {
                        PeError::Malformed("empty or unterminated PE32+ forwarder".into())
                    })?;
                charge_metadata(budget, end + 1)?;
                Ok(ExportTarget::Forwarder(
                    String::from_utf8_lossy(&data[..end]).into_owned(),
                ))
            } else {
                self.locate(rva, 1)?;
                Ok(ExportTarget::Rva(rva))
            }
        };
        let mut named = Vec::new();
        reserve(&mut named, funcs.len())?;
        named.resize(funcs.len(), false);
        let mut out: Vec<Export> = Vec::new();
        for (&name_rva, &idx) in names.iter().zip(ords) {
            charge_metadata(&mut budget, 6)?;
            let idx = usize::from(u16::from_le_bytes(idx));
            let rva = funcs
                .get(idx)
                .copied()
                .map(u32::from_le_bytes)
                .filter(|&rva| rva != 0)
                .ok_or_else(|| PeError::Malformed("PE32+ name has no export target".into()))?;
            let name = self.symbol_string(u32::from_le_bytes(name_rva), &mut budget)?;
            if out
                .last()
                .and_then(|entry| entry.name.as_ref())
                .is_some_and(|last| last >= &name)
            {
                return Err(PeError::Malformed(
                    "unsorted or duplicate PE32+ export name".into(),
                ));
            }
            reserve(&mut out, 1)?;
            out.push(Export {
                ordinal: (base + idx as u32) as u16,
                name: Some(name),
                target: target(rva, &mut budget)?,
            });
            named[idx] = true;
        }
        for (idx, (&rva, was_named)) in funcs.iter().zip(named).enumerate() {
            let rva = u32::from_le_bytes(rva);
            if rva != 0 && !was_named {
                reserve(&mut out, 1)?;
                out.push(Export {
                    ordinal: (base + idx as u32) as u16,
                    name: None,
                    target: target(rva, &mut budget)?,
                });
            }
        }
        Ok(out)
    }

    /// Read static TLS metadata without installing a thread slot or running callbacks.
    pub fn tls(&self) -> Result<Option<Pe64Tls>> {
        let directory = self.headers.dirs[dir::TLS];
        if directory.rva == 0 {
            return if directory.size == 0 {
                Ok(None)
            } else {
                Err(PeError::Malformed("PE32+ TLS directory has no RVA".into()))
            };
        }
        let mut raw = [0; 40];
        self.read(directory.rva, &mut raw)?;
        let tls = Pe64Tls {
            raw_start_va: le64(&raw, 0)?,
            raw_end_va: le64(&raw, 8)?,
            index_va: le64(&raw, 16)?,
            callbacks_va: le64(&raw, 24)?,
            zero_fill: le32(&raw, 32)?,
            characteristics: le32(&raw, 36)?,
        };
        match (tls.raw_start_va, tls.raw_end_va) {
            (0, 0) => (),
            (start, end) => {
                let start = self.preferred_rva(start)?;
                let end = self.preferred_rva(end)?;
                let len = end
                    .checked_sub(start)
                    .ok_or_else(|| PeError::Malformed("reversed PE32+ TLS template".into()))?;
                self.locate(start, len)?;
            }
        }
        if tls.index_va != 0 {
            self.locate(self.preferred_rva(tls.index_va)?, 4)?;
        }
        Ok(Some(tls))
    }

    /// Read the null-terminated static TLS callback addresses at the preferred base.
    pub fn tls_callbacks(&self, tls: &Pe64Tls) -> Result<Vec<u64>> {
        if tls.callbacks_va == 0 {
            return Ok(Vec::new());
        }
        let mut rva = self.preferred_rva(tls.callbacks_va)?;
        let mut callbacks = Vec::new();
        loop {
            let mut raw = [0; 8];
            self.read(rva, &mut raw)?;
            let callback = u64::from_le_bytes(raw);
            if callback == 0 {
                return Ok(callbacks);
            }
            if callbacks.len() == 65_536 {
                return Err(PeError::Malformed("too many PE32+ TLS callbacks".into()));
            }
            self.locate(self.preferred_rva(callback)?, 1)?;
            reserve(&mut callbacks, 1)?;
            callbacks.push(callback);
            rva = add(rva, raw.len() as u32)?;
        }
    }

    fn preferred_rva(&self, va: u64) -> Result<u32> {
        va.checked_sub(self.headers.image_base)
            .and_then(|rva| u32::try_from(rva).ok())
            .ok_or_else(|| PeError::Malformed(format!("VA {va:#x} outside PE32+ image")))
    }

    /// Decode the sorted AMD64 exception table, without interpreting unwind data.
    pub fn runtime_functions(&self) -> Result<Vec<Pe64RuntimeFunction>> {
        let directory = self.headers.dirs[dir::EXCEPTION];
        if directory.rva == 0 && directory.size == 0 {
            return Ok(Vec::new());
        }
        if directory.rva == 0 || directory.size == 0 || !directory.size.is_multiple_of(12) {
            return Err(PeError::Malformed(
                "invalid PE32+ exception directory".into(),
            ));
        }
        let table = self
            .initialized_bytes(directory.rva, directory.size)?
            .as_chunks::<12>()
            .0;
        let mut functions = Vec::new();
        reserve(&mut functions, table.len())?;
        let mut previous_begin = 0;
        for record in table {
            let begin_rva = le32(record, 0)?;
            let end_rva = le32(record, 4)?;
            if begin_rva < previous_begin || end_rva <= begin_rva {
                return Err(PeError::Malformed(
                    "unsorted or empty PE32+ runtime function".into(),
                ));
            }
            self.locate(begin_rva, end_rva - begin_rva)?;
            functions.push(Pe64RuntimeFunction {
                begin_rva,
                end_rva,
                unwind_data: le32(record, 8)?,
            });
            previous_begin = begin_rva;
        }
        Ok(functions)
    }

    /// Plan the DIR64 fixups and mapped ImageBase update for a different load address.
    /// The entire plan is verified before returning any writes; this image stays unchanged.
    pub fn relocations_for(&self, base: u64) -> Result<Vec<Pe64Fixup>> {
        if base == self.headers.image_base {
            return Ok(Vec::new());
        }
        base.checked_add(u64::from(self.mapped_size))
            .ok_or_else(|| PeError::Malformed("PE32+ relocated address range overflows".into()))?;
        let directory = self.headers.dirs[dir::BASERELOC];
        if !directory.is_present()
            || self.headers.characteristics & file_flags::RELOCS_STRIPPED != 0
        {
            return Err(PeError::Malformed(
                "PE32+ image requires its preferred base".into(),
            ));
        }
        // Directory records are file-backed metadata, not synthesized zero fill.
        let mut blocks = self.initialized_bytes(directory.rva, directory.size)?;

        let delta = base.wrapping_sub(self.headers.image_base);
        let mut writes = Vec::new();
        while !blocks.is_empty() {
            if blocks.len() < 8 || le32(blocks, 4)? == 0 {
                if blocks.iter().all(|&byte| byte == 0) {
                    break;
                }
                return Err(PeError::Malformed(
                    "PE32+ relocation block is truncated".into(),
                ));
            }
            let page = le32(blocks, 0)?;
            let size = le32(blocks, 4)? as usize;
            if size < 8
                || size > blocks.len()
                || !size.is_multiple_of(2)
                || !page.is_multiple_of(PAGE)
            {
                return Err(PeError::Malformed("invalid PE32+ relocation block".into()));
            }
            let (block, remaining) = blocks.split_at(size);
            for &entry in block[8..].as_chunks::<2>().0 {
                let entry = u16::from_le_bytes(entry);
                match entry >> 12 {
                    0 => (),
                    DIR64 => {
                        let rva = add(page, u32::from(entry & 0xfff))?;
                        let mut old = [0; 8];
                        self.read(rva, &mut old)?;
                        reserve(&mut writes, 1)?;
                        writes.push(Pe64Fixup {
                            rva,
                            value: u64::from_le_bytes(old).wrapping_add(delta),
                        });
                    }
                    kind => {
                        return Err(PeError::Malformed(format!(
                            "unsupported PE32+ relocation type {kind}"
                        )));
                    }
                }
            }
            blocks = remaining;
        }
        // The mapped optional header advertises the actual base, not the preferred one.
        let rva = add(self.headers.nt_headers, 24 + 24)?;
        self.locate(rva, 8)?;
        reserve(&mut writes, 1)?;
        writes.push(Pe64Fixup { rva, value: base });
        writes.sort_unstable_by_key(|write| write.rva);
        if writes.windows(2).any(|pair| pair[1].rva - pair[0].rva < 8) {
            return Err(PeError::Malformed("overlapping PE32+ fixups".into()));
        }
        Ok(writes)
    }

    /// Read a range fully contained in one image region, including its zero-filled tail.
    /// A failed read leaves the destination unchanged.
    pub fn read(&self, rva: u32, out: &mut [u8]) -> Result<()> {
        let len =
            u32::try_from(out.len()).map_err(|_| PeError::OutOfImage { rva, len: u32::MAX })?;
        let (region, offset) = self.locate(rva, len)?;
        let data = region.data.get(offset..).unwrap_or_default();
        let initialized = out.len().min(data.len());
        out[..initialized].copy_from_slice(&data[..initialized]);
        out[initialized..].fill(0);
        Ok(())
    }

    fn initialized_bytes(&self, rva: u32, len: u32) -> Result<&[u8]> {
        let (region, offset) = self.locate(rva, len)?;
        region
            .data
            .get(offset..offset + len as usize)
            .ok_or(PeError::OutOfImage { rva, len })
    }

    fn locate(&self, rva: u32, len: u32) -> Result<(&Pe64Region<'a>, usize)> {
        let end = add(rva, len)?;
        let index = self.regions.partition_point(|region| region.rva <= rva);
        let region = index
            .checked_sub(1)
            .and_then(|index| self.regions.get(index))
            .filter(|region| end <= region.rva + region.virtual_size)
            .ok_or(PeError::OutOfImage { rva, len })?;
        Ok((region, (rva - region.rva) as usize))
    }
}

// Repeated descriptors can point at the same names and thunks. Count decoded
// bytes as well as bounding each source extent, so reuse cannot multiply work.
fn charge_metadata(budget: &mut usize, bytes: usize) -> Result<()> {
    *budget = budget
        .checked_sub(bytes)
        .ok_or_else(|| PeError::Malformed("PE32+ symbol read budget exceeded".into()))?;
    Ok(())
}
