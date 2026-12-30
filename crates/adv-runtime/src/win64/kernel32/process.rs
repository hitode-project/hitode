//! Remaining Win64 console process thunks: query, module handles, vectored
//! handlers, condition variables, SRW locks and one-time initialization.

use super::*;

const GET_MODULE_HANDLE_EX_FLAG_PIN: u32 = 0x1;
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x2;
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x4;
const MEM_COMMIT: u32 = 0x1000;
const MEM_FREE: u32 = 0x10000;
const MEM_PRIVATE: u32 = 0x20000;
const MEM_MAPPED: u32 = 0x40000;
const MEM_IMAGE: u32 = 0x100_0000;
const PAGE_NOACCESS: u32 = 0x01;
const PAGE_READONLY: u32 = 0x02;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_EXECUTE: u32 = 0x10;
const PAGE_EXECUTE_READ: u32 = 0x20;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;
const MBI_SIZE: u64 = 48;
const USER_LIMIT: u64 = 1 << 47;

impl Kernel32Host {
    pub(super) fn virtual_query(
        &mut self,
        memory: &mut GuestAddressSpace,
        address: u64,
        buffer: u64,
        length: u64,
    ) -> io::Result<u64> {
        if buffer == 0 || length < MBI_SIZE || address >= USER_LIMIT {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let page = address & !(PAGE - 1);
        let mut info = [0u8; 48];
        if let Some(perms) = memory.page_permissions(page) {
            let (base, size) = same_region(memory, page, perms);
            let allocation = self.allocation_base(base);
            let protect = win_protect(perms);
            info[0..8].copy_from_slice(&base.to_le_bytes());
            info[8..16].copy_from_slice(&allocation.to_le_bytes());
            info[16..20].copy_from_slice(&protect.to_le_bytes());
            info[24..32].copy_from_slice(&size.to_le_bytes());
            info[32..36].copy_from_slice(&MEM_COMMIT.to_le_bytes());
            info[36..40].copy_from_slice(&protect.to_le_bytes());
            info[40..44].copy_from_slice(&self.region_type(base).to_le_bytes());
        } else {
            let next = memory
                .next_mapped_page(page.saturating_add(PAGE))
                .unwrap_or(USER_LIMIT)
                .min(USER_LIMIT);
            let size = next.saturating_sub(page);
            info[0..8].copy_from_slice(&page.to_le_bytes());
            info[24..32].copy_from_slice(&size.to_le_bytes());
            info[32..36].copy_from_slice(&MEM_FREE.to_le_bytes());
            info[36..40].copy_from_slice(&PAGE_NOACCESS.to_le_bytes());
        }
        memory.write(buffer, &info).map_err(runtime_error)?;
        Ok(MBI_SIZE)
    }

    fn allocation_base(&self, address: u64) -> u64 {
        self.occupied
            .iter()
            .find(|range| range.contains(&address))
            .map(|range| range.start)
            .unwrap_or(address)
    }

    fn region_type(&self, address: u64) -> u32 {
        if address >= self.exe_base && address < self.exe_base.saturating_add(self.exe_size) {
            return MEM_IMAGE;
        }
        if self.modules.iter().any(|module| {
            address >= module.base && address < module.base.saturating_add(module.size)
        }) {
            return MEM_IMAGE;
        }
        if self.mapped_views.keys().any(|&base| {
            self.occupied
                .iter()
                .any(|range| range.start == base && range.contains(&address))
        }) {
            return MEM_MAPPED;
        }
        MEM_PRIVATE
    }

    pub(super) fn get_module_handle_ex_w(
        &mut self,
        memory: &mut GuestAddressSpace,
        flags: u32,
        name_or_addr: u64,
        out_ptr: u64,
    ) -> io::Result<u64> {
        if out_ptr == 0
            || flags
                & !(GET_MODULE_HANDLE_EX_FLAG_PIN
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT
                    | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS)
                != 0
        {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let handle = if flags & GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS != 0 {
            self.module_from_address(name_or_addr)
        } else if name_or_addr == 0 {
            Some(self.exe_base)
        } else {
            let name = read_utf16_z(memory, name_or_addr, 260)?;
            let query = name.to_ascii_lowercase();
            let with_dll = if query.ends_with(".dll") {
                query.clone()
            } else {
                format!("{query}.dll")
            };
            self.modules
                .iter()
                .find(|module| module.name == query || module.name == with_dll)
                .map(|module| module.base)
                .or_else(|| builtin_module_handle(&with_dll))
        };
        let Some(handle) = handle else {
            write_u64(memory, out_ptr, 0)?;
            self.set_last_error(memory, ERROR_MOD_NOT_FOUND)?;
            return Ok(0);
        };
        if let Some(module) = self.modules.iter_mut().find(|module| module.base == handle) {
            if flags & GET_MODULE_HANDLE_EX_FLAG_PIN != 0 {
                module.pinned = true;
            }
            if flags & GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT == 0 {
                module.ref_count = module.ref_count.saturating_add(1);
            }
        }
        write_u64(memory, out_ptr, handle)?;
        Ok(1)
    }

    fn module_from_address(&self, address: u64) -> Option<u64> {
        if address >= self.exe_base && address < self.exe_base.saturating_add(self.exe_size) {
            return Some(self.exe_base);
        }
        if let Some(module) = self.modules.iter().find(|module| {
            address >= module.base && address < module.base.saturating_add(module.size)
        }) {
            return Some(module.base);
        }
        if self.thunk_base != 0 && address >= self.thunk_base && address < self.thunk_base + PAGE {
            return Some(KERNEL32_HANDLE);
        }
        None
    }

    pub(super) fn disable_thread_library_calls(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
    ) -> io::Result<u64> {
        if handle == self.exe_base {
            return Ok(1);
        }
        if let Some(module) = self.modules.iter_mut().find(|module| module.base == handle) {
            module.thread_calls = false;
            return Ok(1);
        }
        self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
        Ok(0)
    }

    pub(in super::super) fn thread_calls_enabled(&self, base: u64) -> bool {
        self.modules
            .iter()
            .find(|module| module.base == base)
            .is_none_or(|module| module.thread_calls)
    }

    pub(super) fn add_vectored_handler(&mut self, first: bool, func: u64, cont: bool) -> u64 {
        if func == 0 {
            return 0;
        }
        let handle = self.next_veh_handle;
        self.next_veh_handle += 1;
        let entry = VectoredHandler {
            handle,
            func,
            continue_handler: cont,
        };
        if first {
            self.veh.insert(0, entry);
        } else {
            self.veh.push(entry);
        }
        handle
    }

    pub(super) fn remove_vectored_handler(&mut self, handle: u64, cont: bool) -> u32 {
        let before = self.veh.len();
        self.veh
            .retain(|entry| !(entry.handle == handle && entry.continue_handler == cont));
        u32::from(self.veh.len() != before)
    }

    pub(in super::super) fn vectored_handlers(&self, cont: bool) -> Vec<u64> {
        self.veh
            .iter()
            .filter(|entry| entry.continue_handler == cont)
            .map(|entry| entry.func)
            .collect()
    }

    pub(super) fn init_sync_object(
        &mut self,
        memory: &mut GuestAddressSpace,
        ptr: u64,
    ) -> io::Result<u64> {
        if ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        write_u64(memory, ptr, 0)?;
        Ok(0)
    }

    pub(in super::super) fn try_acquire_srw(&mut self, lock: u64, exclusive: bool) -> bool {
        if lock == 0 {
            return false;
        }
        let state = self.srw.entry(lock).or_default();
        if exclusive {
            if state.exclusive == 0 && state.shared == 0 {
                state.exclusive = self.current_thread_id;
                true
            } else {
                false
            }
        } else if state.exclusive == 0 {
            state.shared = state.shared.saturating_add(1);
            true
        } else {
            false
        }
    }

    pub(in super::super) fn release_srw(&mut self, lock: u64, exclusive: bool) -> u64 {
        let Some(state) = self.srw.get_mut(&lock) else {
            return 0;
        };
        if exclusive {
            if state.exclusive == self.current_thread_id {
                state.exclusive = 0;
            }
        } else {
            state.shared = state.shared.saturating_sub(1);
        }
        0
    }

    pub(in super::super) fn once_done(&self, once: u64) -> Option<u64> {
        match self.once.get(&once) {
            Some(OnceState::Done(context)) => Some(*context),
            _ => None,
        }
    }

    pub(in super::super) fn once_running(&self, once: u64) -> Option<u32> {
        match self.once.get(&once) {
            Some(OnceState::Running(owner)) => Some(*owner),
            _ => None,
        }
    }

    pub(in super::super) fn once_begin(&mut self, once: u64) {
        self.once
            .insert(once, OnceState::Running(self.current_thread_id));
    }

    pub(in super::super) fn once_finish(&mut self, once: u64, ok: bool, context: u64) {
        if ok {
            self.once.insert(once, OnceState::Done(context));
        } else {
            self.once.remove(&once);
        }
    }
}

fn same_region(memory: &GuestAddressSpace, page: u64, perms: Permissions) -> (u64, u64) {
    let mut base = page;
    while base >= PAGE {
        let previous = base - PAGE;
        if memory.page_permissions(previous) != Some(perms) {
            break;
        }
        base = previous;
    }
    let mut end = page + PAGE;
    while end < USER_LIMIT && memory.page_permissions(end) == Some(perms) {
        end += PAGE;
    }
    (base, end - base)
}

fn win_protect(perms: Permissions) -> u32 {
    match (perms.read, perms.write, perms.execute) {
        (false, false, false) => PAGE_NOACCESS,
        (true, false, false) => PAGE_READONLY,
        (true, true, false) => PAGE_READWRITE,
        (false, false, true) | (true, false, true) => {
            if perms.execute && !perms.read {
                PAGE_EXECUTE
            } else {
                PAGE_EXECUTE_READ
            }
        }
        (_, true, true) => PAGE_EXECUTE_READWRITE,
        _ => PAGE_READONLY,
    }
}
