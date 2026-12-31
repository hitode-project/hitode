//! AMD64 PE32+ DLL writing. Addresses supplied by callers are RVAs; only
//! DIR64 relocation targets contain preferred-base virtual addresses.

use crate::write::{Layout, OPTIONAL, PAGE, put16, put32, put64, size};
use crate::{Export, ImportModule, Pe64RuntimeFunction, PeError, Result, dir, scn};

const AMD64: u16 = 0x8664;
/// EXECUTABLE_IMAGE, LARGE_ADDRESS_AWARE and DLL.
const CHARACTERISTICS: u16 = 0x2022;
/// HIGH_ENTROPY_VA, DYNAMIC_BASE and NX_COMPAT.
const DLL_CHARACTERISTICS: u16 = 0x160;
const OPTIONAL_SIZE: usize = 240;
const DIR64: u16 = 10;

/// The PE32+ counterpart of [`crate::write::DllWriter`]: page-aligned sections
/// and 512-byte file alignment. Directories are added after the sections whose
/// RVAs they reference.
pub struct DllWriter64 {
    base: u64,
    relocated: bool,
    layout: Layout,
}

impl DllWriter64 {
    pub fn new(name: &str, image_base: u64) -> Self {
        Self {
            base: image_base,
            relocated: false,
            layout: Layout::new(name),
        }
    }

    /// RVA the next section will receive.
    pub fn next_rva(&self) -> u32 {
        self.layout.next
    }

    /// Zero means no DllMain, as for a DLL containing only exports.
    pub fn set_entry(&mut self, rva: u32) {
        self.layout.entry = rva;
    }

    /// Append a section; `virtual_size` includes any zero-filled tail.
    pub fn section(
        &mut self,
        name: &str,
        bytes: Vec<u8>,
        virtual_size: u32,
        flags: u32,
    ) -> Result<u32> {
        self.layout.section(name, bytes, virtual_size, flags)
    }

    /// Write a sorted name table and a possibly sparse ordinal table.
    /// Forwarders name `module.symbol` or `module.#ordinal`.
    pub fn exports(&mut self, exports: &[Export]) -> Result<()> {
        self.layout.exports(exports)
    }

    /// Write descriptors, name thunks and writable IATs of 8-byte slots. Input
    /// IAT RVAs are ignored; the returned modules contain the assigned slots.
    pub fn imports(&mut self, modules: &[ImportModule]) -> Result<Vec<ImportModule>> {
        self.layout.imports(modules, 8)
    }

    /// Write DIR64 records for preferred-base 64-bit VAs in the image. Without
    /// a call, [`Self::finish`] writes a table that relocates nothing.
    pub fn relocations(&mut self, rvas: &[u32]) -> Result<()> {
        if rvas.is_empty() {
            return Ok(());
        }
        self.relocated = true;
        self.layout.relocations(rvas, DIR64)
    }

    /// Write the exception table of functions that move RSP or save registers.
    /// `unwind_data` is the RVA of an UNWIND_INFO in an earlier section. A leaf
    /// function needs no record.
    pub fn runtime_functions(&mut self, functions: &[Pe64RuntimeFunction]) -> Result<()> {
        if functions.is_empty() {
            return Ok(());
        }
        let mut functions = functions.to_vec();
        functions.sort_unstable_by_key(|function| function.begin_rva);
        if functions.iter().any(|f| f.end_rva <= f.begin_rva)
            || functions.windows(2).any(|w| w[1].begin_rva < w[0].end_rva)
        {
            return Err(PeError::Malformed(
                "empty or overlapping DLL runtime function".into(),
            ));
        }
        let mut bytes = Vec::with_capacity(functions.len() * 12);
        for function in functions {
            for word in [function.begin_rva, function.end_rva, function.unwind_data] {
                bytes.extend_from_slice(&word.to_le_bytes());
            }
        }
        self.layout
            .directory(dir::EXCEPTION, ".pdata", bytes, scn::MEM_READ)
    }

    pub fn finish(mut self) -> Result<Vec<u8>> {
        if !self.base.is_multiple_of(0x1_0000) {
            return Err(PeError::Malformed("unaligned DLL image base".into()));
        }
        if !self.relocated {
            // A loader may only move an image that carries a relocation table.
            // One block of two padding records keeps RIP-relative code movable.
            let mut bytes = vec![0; 12];
            let len = size(bytes.len())?;
            put32(&mut bytes, 0, PAGE);
            put32(&mut bytes, 4, len);
            self.layout
                .directory(dir::BASERELOC, ".reloc", bytes, scn::MEM_READ | 0x0200_0000)?;
        }
        self.base
            .checked_add(self.layout.next.into())
            .ok_or_else(|| PeError::Malformed("DLL address range overflows".into()))?;
        let mut bytes = self.layout.finish(AMD64, CHARACTERISTICS, OPTIONAL_SIZE)?;
        put16(&mut bytes, OPTIONAL, 0x20b);
        put16(&mut bytes, OPTIONAL + 70, DLL_CHARACTERISTICS);
        for (at, value) in [
            (24, self.base),
            (72, 0x10_0000),
            (80, PAGE.into()),
            (88, 0x10_0000),
            (96, PAGE.into()),
        ] {
            put64(&mut bytes, OPTIONAL + at, value);
        }
        put32(&mut bytes, OPTIONAL + 108, 16);
        Ok(bytes)
    }
}
