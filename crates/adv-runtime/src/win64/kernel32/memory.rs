//! Virtual memory, process heap, and file-mapping thunks for Win64 kernel32.

use super::*;
use std::io::{Read, Seek, SeekFrom, Write};

impl Kernel32Host {
    pub(in super::super) fn alloc_pages(
        &mut self,
        memory: &mut GuestAddressSpace,
        preferred: u64,
        size: u64,
        perms: Permissions,
    ) -> io::Result<Option<u64>> {
        let Some(aligned_size) = size.max(PAGE).checked_next_multiple_of(PAGE) else {
            return Ok(None);
        };
        let Some(next_total) = self.total_mapped.checked_add(aligned_size) else {
            return Ok(None);
        };
        if next_total > IMAGE_LIMIT {
            return Ok(None);
        }
        let Ok(base) =
            allocate_module_base(preferred, aligned_size, self.module_limit, &self.occupied)
        else {
            return Ok(None);
        };
        memory
            .map_zeroed(base, aligned_size, perms)
            .map_err(runtime_error)?;
        self.occupied.push(base..base + aligned_size);
        self.total_mapped = next_total;
        Ok(Some(base))
    }

    pub(super) fn virtual_alloc(
        &mut self,
        memory: &mut GuestAddressSpace,
        addr: u64,
        size: u64,
        alloc_type: u32,
        protect: u32,
    ) -> io::Result<u64> {
        if size == 0 || (alloc_type & (MEM_COMMIT | MEM_RESERVE)) == 0 {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let Some(perms) = win_protect_to_perms(protect) else {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        };
        let Some(aligned_size) = size.checked_next_multiple_of(PAGE) else {
            write_u32(memory, self.teb_base + 0x68, ERROR_NOT_ENOUGH_MEMORY)?;
            return Ok(0);
        };
        let preferred = if addr != 0 {
            addr & !(PAGE - 1)
        } else {
            ALLOC_GRANULARITY
        };
        let Some(base) = self.alloc_pages(memory, preferred, aligned_size, perms)? else {
            write_u32(memory, self.teb_base + 0x68, ERROR_NOT_ENOUGH_MEMORY)?;
            return Ok(0);
        };
        self.virtual_allocs.insert(base, aligned_size);
        Ok(base)
    }

    pub(super) fn virtual_free(
        &mut self,
        memory: &mut GuestAddressSpace,
        addr: u64,
        size: u64,
        free_type: u32,
    ) -> io::Result<u64> {
        if free_type & MEM_RELEASE == 0 || size != 0 {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let Some(mapped_size) = self.virtual_allocs.remove(&addr) else {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        };
        memory.unmap(addr, mapped_size).map_err(runtime_error)?;
        self.occupied
            .retain(|r| !(r.start == addr && r.end == addr + mapped_size));
        self.total_mapped = self.total_mapped.saturating_sub(mapped_size);
        Ok(1)
    }

    pub(super) fn virtual_protect(
        &mut self,
        memory: &mut GuestAddressSpace,
        addr: u64,
        size: u64,
        new_protect: u32,
        old_protect_ptr: u64,
    ) -> io::Result<u64> {
        if size == 0 || old_protect_ptr == 0 {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let Some(perms) = win_protect_to_perms(new_protect) else {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        };
        let start = addr & !(PAGE - 1);
        let Some(end) = addr
            .checked_add(size)
            .and_then(|v| v.checked_next_multiple_of(PAGE))
        else {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        };
        if memory.protect(start, end - start, perms).is_err() {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        // Report PAGE_READWRITE (0x04) as previous protection.
        write_u32(memory, old_protect_ptr, 0x04)?;
        Ok(1)
    }

    pub(super) fn heap_alloc(
        &mut self,
        memory: &mut GuestAddressSpace,
        heap: u64,
        flags: u32,
        bytes: u64,
    ) -> io::Result<u64> {
        if heap != PROCESS_HEAP_HANDLE {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        }
        let Some(aligned) = bytes.max(16).checked_next_multiple_of(16) else {
            write_u32(memory, self.teb_base + 0x68, ERROR_NOT_ENOUGH_MEMORY)?;
            return Ok(0);
        };
        if self
            .heap_cursor
            .checked_add(aligned)
            .is_none_or(|end| end > self.heap_end)
        {
            let chunk = aligned.max(HEAP_CHUNK_SIZE);
            let rw = Permissions {
                read: true,
                write: true,
                execute: false,
            };
            let Some(base) = self.alloc_pages(memory, ALLOC_GRANULARITY, chunk, rw)? else {
                write_u32(memory, self.teb_base + 0x68, ERROR_NOT_ENOUGH_MEMORY)?;
                return Ok(0);
            };
            let chunk_size = chunk.next_multiple_of(PAGE);
            self.heap_cursor = base;
            self.heap_end = base + chunk_size;
        }
        let ptr = self.heap_cursor;
        self.heap_cursor += aligned;
        // Pages from alloc_pages are already zeroed, so HEAP_ZERO_MEMORY is satisfied.
        let _ = flags & HEAP_ZERO_MEMORY;
        self.heap_allocs.insert(ptr, bytes);
        Ok(ptr)
    }

    pub(super) fn heap_realloc(
        &mut self,
        memory: &mut GuestAddressSpace,
        heap: u64,
        flags: u32,
        ptr: u64,
        new_bytes: u64,
    ) -> io::Result<u64> {
        if heap != PROCESS_HEAP_HANDLE {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        }
        let Some(&old_size) = self.heap_allocs.get(&ptr) else {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        };
        let new_ptr = self.heap_alloc(memory, heap, flags, new_bytes)?;
        if new_ptr == 0 {
            return Ok(0);
        }
        let copy_len = old_size.min(new_bytes) as usize;
        if copy_len > 0 {
            let mut tmp = vec![0u8; copy_len];
            memory.read(ptr, &mut tmp).map_err(runtime_error)?;
            memory.write(new_ptr, &tmp).map_err(runtime_error)?;
        }
        self.heap_allocs.remove(&ptr);
        Ok(new_ptr)
    }

    pub(super) fn heap_free(
        &mut self,
        memory: &mut GuestAddressSpace,
        heap: u64,
        ptr: u64,
    ) -> io::Result<u64> {
        if heap != PROCESS_HEAP_HANDLE {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        }
        if ptr == 0 {
            return Ok(1);
        }
        if self.heap_allocs.remove(&ptr).is_some() {
            Ok(1)
        } else {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            Ok(0)
        }
    }

    pub(super) fn heap_size(&self, heap: u64, ptr: u64) -> u64 {
        if heap != PROCESS_HEAP_HANDLE {
            return u64::MAX;
        }
        self.heap_allocs.get(&ptr).copied().unwrap_or(u64::MAX)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_file_mapping(
        &mut self,
        memory: &mut GuestAddressSpace,
        file_handle: u64,
        protect: u32,
        max_high: u32,
        max_low: u32,
        name_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        let writable = match protect & 0xff {
            0x02 | 0x08 | 0x20 | 0x80 => false,
            0x04 | 0x40 => true,
            _ => {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(0);
            }
        };
        let name = if name_ptr != 0 {
            let raw = if wide {
                read_utf16_z(memory, name_ptr, 256)?
            } else {
                read_ascii_z(memory, name_ptr, 256)?
            };
            if raw.is_empty() { None } else { Some(raw) }
        } else {
            None
        };
        if let Some(ref target) = name
            && let Some((&existing, _)) = self.mappings.iter().find(|(_, m)| {
                m.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(target))
            })
        {
            self.set_last_error(memory, ERROR_ALREADY_EXISTS)?;
            return Ok(existing);
        }
        let requested_size = (u64::from(max_high) << 32) | u64::from(max_low);
        let (backing_file, size, anon_data) = if file_handle == INVALID_HANDLE_VALUE {
            if requested_size == 0 {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(0);
            }
            if requested_size > IMAGE_LIMIT {
                self.set_last_error(memory, ERROR_NOT_ENOUGH_MEMORY)?;
                return Ok(0);
            }
            (None, requested_size, vec![0u8; requested_size as usize])
        } else {
            let Some(open) = self.files.get_mut(&file_handle) else {
                self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                return Ok(0);
            };
            if writable && !open.writable {
                self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
                return Ok(0);
            }
            let final_size = if requested_size == 0 {
                open.size
            } else {
                if requested_size > open.size && writable {
                    if let Err(e) = open.file.set_len(requested_size) {
                        self.set_last_error(memory, io_err_to_win32(&e))?;
                        return Ok(0);
                    }
                    open.size = requested_size;
                }
                requested_size
            };
            if final_size == 0 {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(0);
            }
            (Some(file_handle), final_size, Vec::new())
        };
        let handle = self.next_mapping_handle;
        self.next_mapping_handle = self.next_mapping_handle.wrapping_add(4);
        self.mappings.insert(
            handle,
            FileMapping {
                backing_file,
                size,
                writable,
                name,
                anon_data,
            },
        );
        self.set_last_error(memory, 0)?;
        Ok(handle)
    }

    pub(super) fn map_view_of_file(
        &mut self,
        memory: &mut GuestAddressSpace,
        mapping_handle: u64,
        access: u32,
        offset_high: u32,
        offset_low: u32,
        bytes_to_map: u64,
    ) -> io::Result<u64> {
        let (backing_file, total_size, mapping_writable) = match self.mappings.get(&mapping_handle)
        {
            Some(m) => (m.backing_file, m.size, m.writable),
            None => {
                self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                return Ok(0);
            }
        };
        let offset = (u64::from(offset_high) << 32) | u64::from(offset_low);
        if offset >= total_size {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let view_size = if bytes_to_map == 0 {
            total_size - offset
        } else {
            bytes_to_map
        };
        if view_size == 0 || offset.checked_add(view_size).is_none_or(|e| e > total_size) {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let copy_on_write = (access & FILE_MAP_COPY) != 0;
        let want_write =
            (access & FILE_MAP_WRITE) != 0 || (access & FILE_MAP_ALL_ACCESS) == FILE_MAP_ALL_ACCESS;
        if want_write && !copy_on_write && !mapping_writable {
            self.set_last_error(memory, ERROR_ACCESS_DENIED)?;
            return Ok(0);
        }
        let Some(aligned_size) = view_size.checked_next_multiple_of(PAGE) else {
            self.set_last_error(memory, ERROR_NOT_ENOUGH_MEMORY)?;
            return Ok(0);
        };
        let mut initial = vec![0u8; view_size as usize];
        if let Some(fh) = backing_file {
            let Some(open) = self.files.get_mut(&fh) else {
                self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
                return Ok(0);
            };
            let saved_pos = open.pos;
            if open.file.seek(SeekFrom::Start(offset)).is_err() {
                self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
                return Ok(0);
            }
            let mut filled = 0usize;
            while filled < initial.len() {
                match open.file.read(&mut initial[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) => {
                        let _ = open.file.seek(SeekFrom::Start(saved_pos));
                        self.set_last_error(memory, io_err_to_win32(&e))?;
                        return Ok(0);
                    }
                }
            }
            let _ = open.file.seek(SeekFrom::Start(saved_pos));
        } else if let Some(m) = self.mappings.get(&mapping_handle) {
            let start = offset as usize;
            let end = start + initial.len();
            initial.copy_from_slice(&m.anon_data[start..end]);
        }
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let Some(base) = self.alloc_pages(memory, ALLOC_GRANULARITY, aligned_size, rw)? else {
            self.set_last_error(memory, ERROR_NOT_ENOUGH_MEMORY)?;
            return Ok(0);
        };
        memory.write(base, &initial).map_err(runtime_error)?;
        let final_perms = Permissions {
            read: true,
            write: want_write || copy_on_write,
            execute: false,
        };
        if !final_perms.write {
            memory
                .protect(base, aligned_size, final_perms)
                .map_err(runtime_error)?;
        }
        self.mapped_views.insert(
            base,
            MappedView {
                mapping: mapping_handle,
                backing_file,
                file_offset: offset,
                view_size,
                mapped_size: aligned_size,
                writable: want_write && !copy_on_write,
            },
        );
        Ok(base)
    }

    pub(super) fn flush_view_slice(
        &mut self,
        memory: &GuestAddressSpace,
        view: &MappedView,
        base_addr: u64,
        start_offset: u64,
        len: u64,
    ) -> io::Result<()> {
        if !view.writable || len == 0 {
            return Ok(());
        }
        let mut buf = vec![0u8; len as usize];
        memory
            .read(base_addr + start_offset, &mut buf)
            .map_err(runtime_error)?;
        if let Some(fh) = view.backing_file {
            if let Some(open) = self.files.get_mut(&fh) {
                let saved_pos = open.pos;
                let write_off = view.file_offset + start_offset;
                if open.file.seek(SeekFrom::Start(write_off)).is_ok() {
                    let _ = open.file.write_all(&buf);
                    let _ = open.file.flush();
                    let end = write_off.saturating_add(len);
                    if end > open.size {
                        open.size = end;
                    }
                }
                let _ = open.file.seek(SeekFrom::Start(saved_pos));
            }
        } else if let Some(m) = self.mappings.get_mut(&view.mapping) {
            let dst_start = (view.file_offset + start_offset) as usize;
            let dst_end = dst_start + buf.len();
            if dst_end <= m.anon_data.len() {
                m.anon_data[dst_start..dst_end].copy_from_slice(&buf);
            }
        }
        Ok(())
    }

    pub(super) fn flush_view_of_file(
        &mut self,
        memory: &mut GuestAddressSpace,
        addr: u64,
        bytes: u64,
    ) -> io::Result<u64> {
        let found = self.mapped_views.iter().find_map(|(&base, &v)| {
            if addr >= base && addr < base + v.view_size {
                Some((base, v))
            } else {
                None
            }
        });
        let Some((base, view)) = found else {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        };
        let rel = addr - base;
        let max_len = view.view_size - rel;
        let flush_len = if bytes == 0 {
            max_len
        } else {
            bytes.min(max_len)
        };
        self.flush_view_slice(memory, &view, base, rel, flush_len)?;
        Ok(1)
    }

    pub(super) fn unmap_view_of_file(
        &mut self,
        memory: &mut GuestAddressSpace,
        base_addr: u64,
    ) -> io::Result<u64> {
        let Some(view) = self.mapped_views.remove(&base_addr) else {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        };
        self.flush_view_slice(memory, &view, base_addr, 0, view.view_size)?;
        memory
            .unmap(base_addr, view.mapped_size)
            .map_err(runtime_error)?;
        self.occupied
            .retain(|r| !(r.start == base_addr && r.end == base_addr + view.mapped_size));
        self.total_mapped = self.total_mapped.saturating_sub(view.mapped_size);
        Ok(1)
    }
}

fn win_protect_to_perms(protect: u32) -> Option<Permissions> {
    Some(match protect & 0xff {
        0x01 => Permissions::default(), // PAGE_NOACCESS
        0x02 => Permissions {
            read: true,
            write: false,
            execute: false,
        }, // PAGE_READONLY
        0x04 | 0x08 => Permissions {
            read: true,
            write: true,
            execute: false,
        }, // PAGE_READWRITE / PAGE_WRITECOPY
        0x10 => Permissions {
            read: false,
            write: false,
            execute: true,
        }, // PAGE_EXECUTE
        0x20 => Permissions {
            read: true,
            write: false,
            execute: true,
        }, // PAGE_EXECUTE_READ
        0x40 | 0x80 => Permissions {
            read: true,
            write: true,
            execute: true,
        }, // PAGE_EXECUTE_READWRITE / PAGE_EXECUTE_WRITECOPY
        _ => return None,
    })
}
