//! TLS, FLS, critical section, event, mutex, semaphore, wait and thread thunks
//! for Win64 kernel32. TLS and FLS values are per thread; waits reuse the
//! existing event, mutex and semaphore objects.

use super::*;

impl Kernel32Host {
    fn tls_values(&mut self) -> &mut [u64; 64] {
        self.thread_tls
            .entry(self.current_thread_id)
            .or_insert([0; 64])
    }

    fn fls_values(&mut self) -> &mut [u64; 128] {
        self.thread_fls
            .entry(self.current_thread_id)
            .or_insert([0; 128])
    }

    pub(super) fn tls_alloc(&mut self, memory: &mut GuestAddressSpace) -> io::Result<u64> {
        for (i, allocated) in self.tls_allocated.iter_mut().enumerate() {
            if !*allocated {
                *allocated = true;
                for values in self.thread_tls.values_mut() {
                    values[i] = 0;
                }
                return Ok(i as u64);
            }
        }
        write_u32(memory, self.teb_base + 0x68, ERROR_NO_MORE_ITEMS)?;
        Ok(u64::from(u32::MAX))
    }

    pub(super) fn tls_get(
        &mut self,
        memory: &mut GuestAddressSpace,
        index: u32,
    ) -> io::Result<u64> {
        if self.tls_allocated.get(index as usize) == Some(&true) {
            write_u32(memory, self.teb_base + 0x68, 0)?;
            Ok(self.tls_values()[index as usize])
        } else {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            Ok(0)
        }
    }

    pub(super) fn tls_set(
        &mut self,
        memory: &mut GuestAddressSpace,
        index: u32,
        value: u64,
    ) -> io::Result<u64> {
        if self.tls_allocated.get(index as usize) == Some(&true) {
            self.tls_values()[index as usize] = value;
            Ok(1)
        } else {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            Ok(0)
        }
    }

    pub(super) fn tls_free(
        &mut self,
        memory: &mut GuestAddressSpace,
        index: u32,
    ) -> io::Result<u64> {
        if let Some(allocated) = self.tls_allocated.get_mut(index as usize)
            && *allocated
        {
            *allocated = false;
            for values in self.thread_tls.values_mut() {
                values[index as usize] = 0;
            }
            Ok(1)
        } else {
            write_u32(memory, self.teb_base + 0x68, ERROR_INVALID_PARAMETER)?;
            Ok(0)
        }
    }

    pub(super) fn fls_alloc(
        &mut self,
        memory: &mut GuestAddressSpace,
        callback: u64,
    ) -> io::Result<u64> {
        for (i, slot) in self.fls_callbacks.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = Some(callback);
                for values in self.thread_fls.values_mut() {
                    values[i] = 0;
                }
                return Ok(i as u64);
            }
        }
        self.set_last_error(memory, ERROR_NO_MORE_ITEMS)?;
        Ok(u64::from(u32::MAX))
    }

    pub(super) fn fls_get(
        &mut self,
        memory: &mut GuestAddressSpace,
        index: u32,
    ) -> io::Result<u64> {
        if self
            .fls_callbacks
            .get(index as usize)
            .is_some_and(Option::is_some)
        {
            self.set_last_error(memory, 0)?;
            Ok(self.fls_values()[index as usize])
        } else {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            Ok(0)
        }
    }

    pub(super) fn fls_set(
        &mut self,
        memory: &mut GuestAddressSpace,
        index: u32,
        value: u64,
    ) -> io::Result<u64> {
        if self
            .fls_callbacks
            .get(index as usize)
            .is_some_and(Option::is_some)
        {
            self.fls_values()[index as usize] = value;
            Ok(1)
        } else {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            Ok(0)
        }
    }

    pub(super) fn fls_free(
        &mut self,
        memory: &mut GuestAddressSpace,
        index: u32,
    ) -> io::Result<Option<(u64, u64)>> {
        let Some(slot) = self.fls_callbacks.get_mut(index as usize) else {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(None);
        };
        let Some(callback) = slot.take() else {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(None);
        };
        let value = self
            .thread_fls
            .get(&self.current_thread_id)
            .map(|values| values[index as usize])
            .unwrap_or(0);
        for values in self.thread_fls.values_mut() {
            values[index as usize] = 0;
        }
        Ok(Some((callback, value)))
    }

    pub(super) fn init_critical_section(
        &self,
        memory: &mut GuestAddressSpace,
        cs_ptr: u64,
        spin_count: u32,
    ) -> io::Result<u64> {
        if cs_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let mut cs = [0u8; 40];
        cs[0x08..0x0c].copy_from_slice(&(-1i32).to_le_bytes());
        cs[0x20..0x28].copy_from_slice(&u64::from(spin_count & 0x00ff_ffff).to_le_bytes());
        memory.write(cs_ptr, &cs).map_err(runtime_error)?;
        Ok(1)
    }

    fn critical_section_owner(&self, memory: &GuestAddressSpace, cs_ptr: u64) -> io::Result<u64> {
        read_u64(memory, cs_ptr + 0x10)
    }

    pub(super) fn try_enter_critical_section(
        &mut self,
        memory: &mut GuestAddressSpace,
        cs_ptr: u64,
    ) -> io::Result<u64> {
        if cs_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let owner = self.critical_section_owner(memory, cs_ptr)?;
        let current = u64::from(self.current_thread_id);
        if owner != 0 && owner != current {
            return Ok(0);
        }
        self.enter_critical_section(memory, cs_ptr)?;
        Ok(1)
    }

    pub(in super::super) fn critical_section_busy(
        &self,
        memory: &GuestAddressSpace,
        cs_ptr: u64,
    ) -> io::Result<bool> {
        if cs_ptr == 0 {
            return Ok(false);
        }
        let owner = self.critical_section_owner(memory, cs_ptr)?;
        let current = u64::from(self.current_thread_id);
        Ok(owner != 0 && owner != current)
    }

    pub(in super::super) fn enter_critical_section(
        &self,
        memory: &mut GuestAddressSpace,
        cs_ptr: u64,
    ) -> io::Result<u64> {
        if cs_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let lock_count = (read_u32(memory, cs_ptr + 0x08)? as i32).wrapping_add(1);
        let rec_count = (read_u32(memory, cs_ptr + 0x0c)? as i32).wrapping_add(1);
        write_u32(memory, cs_ptr + 0x08, lock_count as u32)?;
        write_u32(memory, cs_ptr + 0x0c, rec_count as u32)?;
        write_u64(memory, cs_ptr + 0x10, u64::from(self.current_thread_id))?;
        Ok(1)
    }

    pub(in super::super) fn leave_critical_section(
        &self,
        memory: &mut GuestAddressSpace,
        cs_ptr: u64,
    ) -> io::Result<()> {
        if cs_ptr == 0 {
            return Ok(());
        }
        let lock_count = (read_u32(memory, cs_ptr + 0x08)? as i32).wrapping_sub(1);
        let rec_count = (read_u32(memory, cs_ptr + 0x0c)? as i32)
            .saturating_sub(1)
            .max(0);
        write_u32(memory, cs_ptr + 0x08, lock_count as u32)?;
        write_u32(memory, cs_ptr + 0x0c, rec_count as u32)?;
        if rec_count == 0 {
            write_u64(memory, cs_ptr + 0x10, 0)?;
        }
        Ok(())
    }

    pub(super) fn delete_critical_section(
        &self,
        memory: &mut GuestAddressSpace,
        cs_ptr: u64,
    ) -> io::Result<()> {
        if cs_ptr != 0 {
            memory.write(cs_ptr, &[0u8; 40]).map_err(runtime_error)?;
        }
        Ok(())
    }

    pub(super) fn create_event(
        &mut self,
        memory: &mut GuestAddressSpace,
        manual_reset: bool,
        initial_state: bool,
        name_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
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
            && let Some((&existing, _)) = self.events.iter().find(|(_, ev)| {
                ev.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(target))
            })
        {
            self.set_last_error(memory, ERROR_ALREADY_EXISTS)?;
            return Ok(existing);
        }
        let handle = self.next_event_handle;
        self.next_event_handle = self.next_event_handle.wrapping_add(4);
        self.events.insert(
            handle,
            EventState {
                manual_reset,
                signaled: initial_state,
                name,
            },
        );
        self.set_last_error(memory, 0)?;
        Ok(handle)
    }

    pub(super) fn set_event(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        signaled: bool,
    ) -> io::Result<u64> {
        let Some(ev) = self.events.get_mut(&handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        ev.signaled = signaled;
        Ok(1)
    }

    pub(super) fn is_waitable_handle(&self, handle: u64) -> bool {
        self.events.contains_key(&handle)
            || self.mutexes.contains_key(&handle)
            || self.semaphores.contains_key(&handle)
            || self.files.contains_key(&handle)
            || self.thread_by_handle(handle).is_some()
            || matches!(handle, HANDLE_STDIN | HANDLE_STDOUT | HANDLE_STDERR)
    }

    pub(super) fn is_handle_signaled(&self, handle: u64) -> bool {
        if let Some(ev) = self.events.get(&handle) {
            return ev.signaled;
        }
        if let Some(mtx) = self.mutexes.get(&handle) {
            return mtx.lock_count == 0 || mtx.owner == self.current_thread_id;
        }
        if let Some(sem) = self.semaphores.get(&handle) {
            return sem.count > 0;
        }
        if let Some(thread) = self.thread_by_handle(handle) {
            return thread.exited;
        }
        self.files.contains_key(&handle)
            || matches!(handle, HANDLE_STDIN | HANDLE_STDOUT | HANDLE_STDERR)
    }

    pub(super) fn consume_wait_handle(&mut self, handle: u64) {
        if let Some(ev) = self.events.get_mut(&handle) {
            if !ev.manual_reset {
                ev.signaled = false;
            }
        } else if let Some(mtx) = self.mutexes.get_mut(&handle) {
            mtx.lock_count = mtx.lock_count.saturating_add(1);
            mtx.owner = self.current_thread_id;
        } else if let Some(sem) = self.semaphores.get_mut(&handle) {
            sem.count -= 1;
        }
    }

    pub(in super::super) fn try_wait_handles(
        &mut self,
        handles: &[u64],
        wait_all: bool,
    ) -> Option<u64> {
        if wait_all {
            if handles.iter().all(|&h| self.is_handle_signaled(h)) {
                for &h in handles {
                    self.consume_wait_handle(h);
                }
                Some(WAIT_OBJECT_0)
            } else {
                None
            }
        } else {
            for (i, &h) in handles.iter().enumerate() {
                if self.is_handle_signaled(h) {
                    self.consume_wait_handle(h);
                    return Some(WAIT_OBJECT_0 + i as u64);
                }
            }
            None
        }
    }

    pub(super) fn collect_wait_handles(
        &mut self,
        memory: &mut GuestAddressSpace,
        count: u32,
        handles_ptr: u64,
    ) -> io::Result<Option<Vec<u64>>> {
        if count == 0 || count > 64 || handles_ptr == 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(None);
        }
        let mut handles = Vec::with_capacity(count as usize);
        for i in 0..u64::from(count) {
            handles.push(read_u64(memory, handles_ptr.wrapping_add(i * 8))?);
        }
        if handles.iter().any(|&h| !self.is_waitable_handle(h)) {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(None);
        }
        Ok(Some(handles))
    }

    pub(super) fn create_mutex(
        &mut self,
        memory: &mut GuestAddressSpace,
        initial_owner: bool,
        name_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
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
            && let Some((&existing, _)) = self.mutexes.iter().find(|(_, m)| {
                m.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(target))
            })
        {
            self.set_last_error(memory, ERROR_ALREADY_EXISTS)?;
            return Ok(existing);
        }
        let handle = self.next_mutex_handle;
        self.next_mutex_handle = self.next_mutex_handle.wrapping_add(4);
        self.mutexes.insert(
            handle,
            MutexState {
                lock_count: u32::from(initial_owner),
                owner: if initial_owner {
                    self.current_thread_id
                } else {
                    0
                },
                name,
            },
        );
        self.set_last_error(memory, 0)?;
        Ok(handle)
    }

    pub(super) fn release_mutex(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
    ) -> io::Result<u64> {
        let current = self.current_thread_id;
        let Some(mtx) = self.mutexes.get_mut(&handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        if mtx.lock_count == 0 || mtx.owner != current {
            self.set_last_error(memory, ERROR_NOT_OWNER)?;
            return Ok(0);
        }
        mtx.lock_count -= 1;
        if mtx.lock_count == 0 {
            mtx.owner = 0;
        }
        Ok(1)
    }

    pub(super) fn create_semaphore(
        &mut self,
        memory: &mut GuestAddressSpace,
        initial_count: i32,
        max_count: i32,
        name_ptr: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if max_count <= 0 || initial_count < 0 || initial_count > max_count {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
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
            && let Some((&existing, _)) = self.semaphores.iter().find(|(_, s)| {
                s.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(target))
            })
        {
            self.set_last_error(memory, ERROR_ALREADY_EXISTS)?;
            return Ok(existing);
        }
        let handle = self.next_semaphore_handle;
        self.next_semaphore_handle = self.next_semaphore_handle.wrapping_add(4);
        self.semaphores.insert(
            handle,
            SemaphoreState {
                count: initial_count,
                max_count,
                name,
            },
        );
        self.set_last_error(memory, 0)?;
        Ok(handle)
    }

    pub(super) fn release_semaphore(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        release_count: i32,
        prev_count_ptr: u64,
    ) -> io::Result<u64> {
        if release_count <= 0 {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            return Ok(0);
        }
        let Some(sem) = self.semaphores.get_mut(&handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        let Some(next) = sem.count.checked_add(release_count) else {
            self.set_last_error(memory, ERROR_TOO_MANY_POSTS)?;
            return Ok(0);
        };
        if next > sem.max_count {
            self.set_last_error(memory, ERROR_TOO_MANY_POSTS)?;
            return Ok(0);
        }
        let prev = sem.count as u32;
        sem.count = next;
        if prev_count_ptr != 0 {
            write_u32(memory, prev_count_ptr, prev)?;
        }
        Ok(1)
    }

    fn thread_by_handle(&self, handle: u64) -> Option<&ThreadRec> {
        self.threads.iter().find(|thread| thread.handle == handle)
    }

    fn thread_by_handle_mut(&mut self, handle: u64) -> Option<&mut ThreadRec> {
        self.threads
            .iter_mut()
            .find(|thread| thread.handle == handle)
    }

    fn thread_by_id_mut(&mut self, id: u32) -> Option<&mut ThreadRec> {
        self.threads.iter_mut().find(|thread| thread.id == id)
    }

    pub(in super::super) fn live_thread_count(&self) -> usize {
        self.threads.iter().filter(|thread| !thread.exited).count()
    }

    pub(in super::super) fn register_thread(&mut self, id: u32, handle: u64, suspend: u32) {
        self.threads.push(ThreadRec {
            id,
            handle,
            exited: false,
            exit_code: STILL_ACTIVE,
            suspend,
        });
        self.thread_tls.insert(id, [0; 64]);
        self.thread_fls.insert(id, [0; 128]);
    }

    pub(in super::super) fn alloc_thread_ids(&mut self) -> (u32, u64) {
        let id = self.next_thread_id;
        self.next_thread_id = self.next_thread_id.saturating_add(1);
        let handle = self.next_thread_handle;
        self.next_thread_handle = self.next_thread_handle.wrapping_add(4);
        (id, handle)
    }

    pub(in super::super) fn mark_thread_exited(&mut self, id: u32, code: u32) {
        if let Some(thread) = self.thread_by_id_mut(id) {
            thread.exited = true;
            thread.exit_code = code;
        }
    }

    pub(in super::super) fn thread_is_exited(&self, id: u32) -> bool {
        self.threads
            .iter()
            .find(|thread| thread.id == id)
            .is_some_and(|thread| thread.exited)
    }

    pub(in super::super) fn thread_exit_code(&self, id: u32) -> u32 {
        self.threads
            .iter()
            .find(|thread| thread.id == id)
            .map(|thread| thread.exit_code)
            .unwrap_or(0)
    }

    pub(in super::super) fn thread_suspend_count(&self, id: u32) -> u32 {
        self.threads
            .iter()
            .find(|thread| thread.id == id)
            .map(|thread| thread.suspend)
            .unwrap_or(0)
    }

    pub(in super::super) fn terminate_thread(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        code: u32,
    ) -> io::Result<u64> {
        let Some(thread) = self.thread_by_handle_mut(handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        thread.exited = true;
        thread.exit_code = code;
        Ok(1)
    }

    pub(in super::super) fn get_exit_code_thread(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
        out: u64,
    ) -> io::Result<u64> {
        let Some(thread) = self.thread_by_handle(handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(0);
        };
        if out != 0 {
            write_u32(memory, out, thread.exit_code)?;
        }
        Ok(1)
    }

    pub(in super::super) fn suspend_thread(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
    ) -> io::Result<u64> {
        let Some(thread) = self.thread_by_handle_mut(handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(u64::from(u32::MAX));
        };
        let previous = thread.suspend;
        thread.suspend = thread.suspend.saturating_add(1);
        Ok(u64::from(previous))
    }

    pub(in super::super) fn resume_thread(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
    ) -> io::Result<u64> {
        let Some(thread) = self.thread_by_handle_mut(handle) else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            return Ok(u64::from(u32::MAX));
        };
        let previous = thread.suspend;
        thread.suspend = thread.suspend.saturating_sub(1);
        Ok(u64::from(previous))
    }

    pub(in super::super) fn open_thread(
        &mut self,
        memory: &mut GuestAddressSpace,
        thread_id: u32,
    ) -> io::Result<u64> {
        if let Some(thread) = self.threads.iter().find(|thread| thread.id == thread_id) {
            Ok(thread.handle)
        } else {
            self.set_last_error(memory, ERROR_INVALID_PARAMETER)?;
            Ok(0)
        }
    }

    pub(in super::super) fn get_thread_id(
        &mut self,
        memory: &mut GuestAddressSpace,
        handle: u64,
    ) -> io::Result<u64> {
        if handle == u64::MAX - 1 {
            return Ok(u64::from(self.current_thread_id));
        }
        if let Some(thread) = self.thread_by_handle(handle) {
            Ok(u64::from(thread.id))
        } else {
            self.set_last_error(memory, ERROR_INVALID_HANDLE)?;
            Ok(0)
        }
    }

    pub(in super::super) fn add_sleep(&mut self, milliseconds: u32) {
        self.sleep_offset_ms = self.sleep_offset_ms.saturating_add(u64::from(milliseconds));
    }
}
