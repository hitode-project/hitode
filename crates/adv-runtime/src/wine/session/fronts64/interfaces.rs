//! The DirectX services own 32-bit identities. Each published identity has
//! its own native header, independent of the layout of the service's arena.
use super::*;
use adv_cpu::amd64::Access;
use adv_machine::amd64::{MemoryError, Vm64};
use adv_machine::layout::{THUNK_BASE, THUNK_STRIDE};

const INVALID: u32 = 0x80070057;
const NO_MEMORY: u32 = 0x8007000e;

#[derive(Default)]
pub(super) struct Objects {
    headers: BTreeMap<u32, Header>,
    keys: BTreeMap<u64, u32>,
    next: u64,
    samples: BTreeMap<u64, Piece>,
}

struct Header {
    pointer: GuestVa,
    table: GuestVa,
    // QueryInterface can publish several keys with independent public counts.
    faces: Rc<[u32]>,
}

struct Piece {
    buffer: u32,
    address: u32,
    length: u32,
}

impl Objects {
    pub fn publish(
        &mut self,
        vm: &mut Vm64,
        key: u32,
        table: GuestVa,
        live: impl Fn(u32) -> bool,
    ) -> Result<GuestVa, MemoryError> {
        if let Some(header) = self.headers.get(&key) {
            if header.table == table {
                return Ok(header.pointer);
            }
            // Service allocation reused after an internal final Release.
            self.forget(key, live);
        }
        if self.next.is_multiple_of(GRANULE) {
            self.next = vm.allocate(Placement::TopDown, GRANULE)?.0;
        }
        let pointer = GuestVa(self.next);
        // A null counter selects the service's shared lifetime implementation.
        vm.memory
            .write(pointer.0, [table.0, 0].map(u64::to_le_bytes).as_flattened())?;
        self.headers.insert(
            key,
            Header {
                pointer,
                table,
                faces: Rc::from([key]),
            },
        );
        self.keys.insert(pointer.0, key);
        self.next += 16;
        Ok(pointer)
    }

    // The service has already committed both pieces of a wrapping Lock.
    // Retain the original service addresses until all native mappings exist.
    fn map_samples(
        &mut self,
        m: &mut Machine64,
        locked: &[(u32, u64, u64)],
        mut read: impl FnMut(u32, &mut [u8]) -> Result<(), u32>,
        mut write: impl FnMut(&mut Machine64, u64, &[u8]) -> Result<(), u32>,
    ) -> Result<(), (u32, [u32; 2])> {
        let mut addresses = [0; 2];
        let mut staged = Vec::new();
        let result = (|| {
            for (i, &(_, dst, _)) in locked.iter().enumerate() {
                addresses[i] =
                    u32::try_from(u64::from_le_bytes(load(m, dst)?)).map_err(|_| INVALID)?;
            }
            for (&address, &(buffer, dst, len)) in addresses.iter().zip(locked) {
                let length = u32::from_le_bytes(load(m, len)?);
                if address == 0 || length == 0 {
                    continue;
                }
                let mut bytes = vec![0; length as usize];
                read(address, &mut bytes)?;
                let base =
                    m.vm.allocate(Placement::TopDown, length.into())
                        .map_err(|_| NO_MEMORY)?;
                staged.push((
                    base,
                    dst,
                    Piece {
                        buffer,
                        address,
                        length,
                    },
                ));
                m.vm.memory.write(base.0, &bytes).map_err(|_| INVALID)?;
            }
            for (base, dst, _) in &staged {
                write(m, *dst, &base.0.to_le_bytes())?;
            }
            Ok(())
        })();
        if let Err(code) = result {
            for (base, _, _) in staged {
                let _ = m.vm.unmap(base);
            }
            for &(_, dst, len) in locked {
                let _ = write(m, dst, &[0; 8]);
                let _ = write(m, len, &[0; 4]);
            }
            return Err((code, addresses));
        }
        for (base, _, piece) in staged {
            self.samples.insert(base.0, piece);
        }
        Ok(())
    }

    fn key(&self, pointer: u64) -> u32 {
        if pointer == 0 {
            0
        } else {
            self.keys.get(&pointer).copied().unwrap_or(u32::MAX)
        }
    }

    fn associate(&mut self, key: u32, alias: u32) {
        let (Some(source), Some(face)) = (self.headers.get(&key), self.headers.get(&alias)) else {
            return;
        };
        if Rc::ptr_eq(&source.faces, &face.faces) {
            return;
        }
        let group: Rc<[u32]> = source
            .faces
            .iter()
            .chain(face.faces.iter())
            .copied()
            .collect();
        self.set_faces(group);
    }

    fn set_faces(&mut self, group: Rc<[u32]>) {
        for id in group.iter() {
            self.headers.get_mut(id).unwrap().faces = group.clone();
        }
    }

    fn forget(&mut self, key: u32, live: impl Fn(u32) -> bool) {
        let Some(faces) = self.headers.get(&key).map(|h| h.faces.clone()) else {
            return;
        };
        let mut retained = Vec::new();
        for &id in faces.iter() {
            if id != key && live(id) {
                retained.push(id);
            } else {
                let header = self.headers.remove(&id).unwrap();
                self.keys.remove(&header.pointer.0);
            }
        }
        if !retained.is_empty() {
            self.set_faces(retained.into());
        }
    }
}

fn outputs(module: &str, method: &str) -> &'static [usize] {
    match method {
        "DirectSoundCreate8"
        | "DirectSoundCreate"
        | "#1"
        | "CreateDXGIFactory"
        | "CreateDXGIFactory1"
        | "Direct3DCreate9Ex"
        | "GetImmediateContext"
        | "GetImmediateContext1"
        | "GetImmediateContext2"
        | "GetContainingOutput"
        | "GetRestrictToOutput" => &[1],
        "D3D11CreateDevice" => &[7, 9],
        "D3D11CreateDeviceAndSwapChain" => &[8, 9, 11],
        "Direct3DCreate9" => &[usize::MAX],
        "CreateDevice" | "CreateSwapChainForHwnd" => &[6],
        "CreateDeviceEx" => &[7],
        "CreateSwapChainForCoreWindow" | "CreateInputLayout" => &[5],
        "CreateSwapChainForComposition"
        | "CreateVertexShader"
        | "CreateGeometryShader"
        | "CreatePixelShader"
        | "CreateHullShader"
        | "CreateDomainShader"
        | "CreateComputeShader" => &[4],
        "CreateGeometryShaderWithStreamOutput" => &[9],
        "GetDevice" if module == "d3d11.dll" => &[1],
        "QueryInterface"
        | "CreateSoundBuffer"
        | "DuplicateSoundBuffer"
        | "GetParent"
        | "GetDevice"
        | "GetFullscreenState"
        | "GetCoreWindow"
        | "CreateBlendState"
        | "CreateBlendState1"
        | "CreateDepthStencilState"
        | "CreateRasterizerState"
        | "CreateRasterizerState1"
        | "CreateSamplerState"
        | "CreateQuery"
        | "CreatePredicate" => &[2],
        "CreateSwapChain"
        | "GetBuffer"
        | "CreateBuffer"
        | "CreateTexture1D"
        | "CreateTexture2D"
        | "CreateTexture3D"
        | "CreateShaderResourceView"
        | "CreateUnorderedAccessView"
        | "CreateRenderTargetView"
        | "CreateDepthStencilView" => &[3],
        _ => &[],
    }
}

fn inputs(method: &str) -> &'static [usize] {
    match method {
        "DuplicateSoundBuffer"
        | "CreateSwapChain"
        | "CreateShaderResourceView"
        | "CreateUnorderedAccessView"
        | "CreateRenderTargetView"
        | "CreateDepthStencilView"
        | "SetVertexShader"
        | "SetPixelShader"
        | "SetVertexDeclaration"
        | "SetIndices"
        | "SetDepthStencilSurface"
        | "IASetInputLayout"
        | "IASetIndexBuffer"
        | "SetPredication"
        | "OMSetBlendState"
        | "OMSetDepthStencilState"
        | "RSSetState"
        | "SetResourceMinLOD" => &[1],
        "SetTexture" | "SetStreamSource" | "SetRenderTarget" | "SetFullscreenState" => &[2],
        "CreateSwapChainForHwnd" => &[1, 5],
        "CreateSwapChainForCoreWindow" => &[1, 2, 4],
        "CreateSwapChainForComposition" => &[1, 3],
        "CreateGeometryShaderWithStreamOutput" => &[8],
        "OMSetRenderTargets" | "OMSetRenderTargetsAndUnorderedAccessViews" => &[3],
        m if m.starts_with("Create") && m.ends_with("Shader") => &[3],
        m if m.ends_with("SetShader") => &[1],
        _ => &[],
    }
}

fn arrays(method: &str) -> &'static [(usize, usize)] {
    match method {
        "OMSetRenderTargets" | "SOSetTargets" => &[(1, 2)],
        "OMSetRenderTargetsAndUnorderedAccessViews" => &[(1, 2), (5, 6)],
        m if m.ends_with("SetShader") => &[(3, 2)],
        "IASetVertexBuffers" | "CSSetUnorderedAccessViews" => &[(2, 3)],
        m if [
            "SetConstantBuffers",
            "SetConstantBuffers1",
            "SetShaderResources",
            "SetSamplers",
        ]
        .iter()
        .any(|s| m.ends_with(s)) =>
        {
            &[(2, 3)]
        }
        _ => &[],
    }
}

fn load<const N: usize>(m: &Machine64, at: u64) -> Result<[u8; N], u32> {
    let mut bytes = [0; N];
    m.vm.memory.read(at, &mut bytes).map_err(|_| INVALID)?;
    Ok(bytes)
}

fn argument(m: &Machine64, index: usize) -> Result<u64, u32> {
    m.argument(index).map_err(|_| INVALID)
}

#[derive(Default)]
pub(in crate::wine::session) struct Pending {
    scratch: Option<GuestVa>,
    stack: Vec<(u64, u64)>,
    outputs: Vec<Option<(u64, u64)>>,
    query: Option<u32>,
    release: Option<u32>,
    locked: Vec<(u32, u64, u64)>,
    unlock: Vec<u64>,
}

impl Pending {
    fn replace(&mut self, m: &mut Machine64, index: usize, value: u64) -> Result<(), u32> {
        if let Some(&reg) = [1, 2, 8, 9].get(index) {
            m.state.regs[reg] = value;
        } else {
            let old = argument(m, index)?;
            let at = m.state.regs[4] + 8 + index as u64 * 8;
            m.vm.memory
                .write(at, &value.to_le_bytes())
                .map_err(|_| INVALID)?;
            self.stack.push((at, old));
        }
        Ok(())
    }

    pub(super) fn restore_stack(&mut self, m: &mut Machine64) {
        for (at, old) in self.stack.drain(..) {
            let _ = m.vm.memory.write(at, &old.to_le_bytes());
        }
    }

    fn scratch(&mut self, m: &mut Machine64) -> Result<u64, u32> {
        if let Some(p) = self.scratch {
            return Ok(p.0);
        }
        let p =
            m.vm.allocate(Placement::TopDown, 8192)
                .map_err(|_| NO_MEMORY)?;
        self.scratch = Some(p);
        Ok(p.0)
    }

    fn prepare(
        &mut self,
        m: &mut Machine64,
        objects: &Objects,
        module: &str,
        name: &str,
    ) -> Result<(), u32> {
        let method = name.rsplit("::").next().unwrap();
        let this = objects.key(m.state.regs[1]);
        if name.contains("::") || name.starts_with("D3D11Create") {
            self.replace(m, 0, this.into())?;
        }
        for &index in inputs(method) {
            let key = objects.key(argument(m, index)?);
            self.replace(m, index, key.into())?;
        }
        for (i, &(size, index)) in arrays(method).iter().enumerate() {
            let count = argument(m, size)? as u32;
            let src = argument(m, index)?;
            // Keep the service's original handling of null, over-limit and
            // KEEP_* ranges, which it checks before accessing the array.
            if src == 0 || count == 0 || count > 256 {
                continue;
            }
            let dst = self.scratch(m)? + 128 + i as u64 * 2048;
            for j in 0..u64::from(count) {
                let ptr = u64::from_le_bytes(load(m, src.checked_add(j * 8).ok_or(INVALID)?)?);
                let value = u64::from(objects.key(ptr));
                m.vm.memory
                    .write(dst + j * 8, &value.to_le_bytes())
                    .map_err(|_| INVALID)?;
            }
            self.replace(m, index, dst)?;
        }
        for (i, &index) in outputs(module, method).iter().enumerate() {
            if index == usize::MAX {
                self.outputs.push(None);
                continue;
            }
            let dst = argument(m, index)?;
            if dst == 0 || m.vm.memory.check(dst, 8, Access::Write).is_err() {
                continue;
            }
            let slot = self.scratch(m)? + i as u64 * 8;
            m.vm.memory
                .write(slot, &u64::MAX.to_le_bytes())
                .map_err(|_| INVALID)?;
            self.replace(m, index, slot)?;
            self.outputs.push(Some((dst, slot)));
        }
        if method == "QueryInterface" {
            self.query = Some(this);
        }
        if method == "Release" {
            self.release = Some(this);
        }
        if module == "dsound.dll" && method == "Lock" {
            for i in [3, 5] {
                let dst = argument(m, i)?;
                if dst == 0 {
                    continue;
                }
                let mut len = argument(m, i + 1)?;
                if i == 5 && len == 0 {
                    len = self.scratch(m)? + 64;
                    self.replace(m, i + 1, len)?;
                }
                self.locked.push((this, dst, len));
            }
        }
        Ok(())
    }
}

impl Session64 {
    pub(super) fn prepare_front(&mut self, module: &str, name: &str) -> Result<Pending, u32> {
        let mut call = Pending::default();
        let result = call
            .prepare(&mut self.machine, &self.fronts.com, module, name)
            .and_then(|_| {
                if module == "dsound.dll"
                    && (name.ends_with("::Unlock") || name.ends_with("::Release"))
                {
                    self.sync_samples(&mut call)?;
                }
                Ok(())
            });
        if let Err(code) = result {
            call.restore_stack(&mut self.machine);
            if let Some(p) = call.scratch {
                let _ = self.machine.vm.unmap(p);
            }
            return Err(code);
        }
        Ok(call)
    }

    fn sync_samples(&mut self, call: &mut Pending) -> Result<(), u32> {
        let m = &mut self.machine;
        let key = m.state.regs[1] as u32;
        let mut owner = self.services.borrow_mut();
        if call.release.is_none() {
            for index in [1, 3] {
                let ptr = argument(m, index)?;
                if ptr != 0
                    && !self
                        .fronts
                        .com
                        .samples
                        .get(&ptr)
                        .is_some_and(|piece| piece.buffer == key)
                {
                    return Err(INVALID);
                }
            }
        }
        for (&ptr, piece) in &self.fronts.com.samples {
            if piece.buffer != key {
                continue;
            }
            let len = if call.release.is_some() {
                piece.length
            } else {
                let index = if argument(m, 1)? == ptr {
                    1
                } else if argument(m, 3)? == ptr {
                    3
                } else {
                    continue;
                };
                let len = argument(m, index + 1)? as u32;
                if len > piece.length {
                    return Err(INVALID);
                }
                call.replace(m, index, u64::from(piece.address))?;
                len
            };
            let mut data = vec![0; len as usize];
            m.vm.memory.read(ptr, &mut data).map_err(|_| INVALID)?;
            owner.cpu.write(piece.address, &data).map_err(|_| INVALID)?;
            call.unlock.push(ptr);
        }
        Ok(())
    }

    fn service_method(&mut self, slot: u32, name: &str, args: Vec<u32>) -> Option<u32> {
        let mut owner = self.services.borrow_mut();
        let table = owner.cpu.read_u32(args[0]).ok()?;
        let entry = owner.cpu.read_u32(table.wrapping_add(slot * 4)).ok()?;
        let offset = entry.checked_sub(THUNK_BASE)?;
        let id = offset / THUNK_STRIDE;
        if id >= owner.sys.thunks.len() || !owner.sys.thunks.get(id).name.ends_with(name) {
            return None;
        }
        let mut env = service_env(&mut owner, self.current as u32);
        let result = env.invoke_host_u32(id, args, |_, r| adv_machine::Outcome::Return(r.value()));
        match thunks::service_result(&mut env, result) {
            adv_machine::Outcome::Return(value) => Some(value),
            _ => None,
        }
    }

    fn released(&mut self, key: u32) {
        // A zero count can belong to just one face. The DirectX services
        // free all interface allocations together when the object dies.
        let owner = self.services.borrow();
        let heaps = owner.ext.get::<adv_os::Heaps>();
        self.fronts
            .com
            .forget(key, |id| heaps.owner(&owner.cpu, id).is_some());
    }

    fn rollback(&mut self, key: u32) {
        if self.service_method(2, "::Release", vec![key]) == Some(0) {
            self.released(key);
        }
    }

    pub(in crate::wine::session) fn cancel_front(&mut self, call: Pending) {
        for (_, slot) in call.outputs.into_iter().flatten() {
            if let Ok(bytes) = load(&self.machine, slot)
                && let Ok(key) = u32::try_from(u64::from_le_bytes(bytes))
                && key != 0
            {
                self.rollback(key);
            }
        }
        if let Some(p) = call.scratch {
            let _ = self.machine.vm.unmap(p);
        }
    }

    pub(in crate::wine::session) fn finish_front(&mut self, call: Pending) {
        let hr = self.machine.state.regs[0];
        if hr == 0 {
            if let Some(key) = call.release {
                self.released(key);
            }
            for ptr in call.unlock {
                self.fronts.com.samples.remove(&ptr);
                let _ = self.machine.vm.unmap(GuestVa(ptr));
            }
            if let Some(&(buffer, _, _)) = call.locked.first() {
                let result = self.fronts.com.map_samples(
                    &mut self.machine,
                    &call.locked,
                    |address, bytes| {
                        self.services
                            .borrow()
                            .cpu
                            .read(address, bytes)
                            .map_err(|_| INVALID)
                    },
                    |m, dst, bytes| {
                        self.process
                            .write_guest(&mut m.vm.memory, dst, bytes)
                            .map_err(|_| INVALID)
                    },
                );
                if let Err((code, [first, second])) = result {
                    // No native samples were published. End both service
                    // locks without supplying any modified sample bytes.
                    self.service_method(19, "::Unlock", vec![buffer, first, 0, second, 0]);
                    self.machine.state.regs[0] = code.into();
                }
            }
        }
        let mut acquired = Vec::new();
        let mut results = Vec::new();
        let mut failed = false;
        for output in call.outputs {
            let value = if let Some((_, slot)) = output {
                u64::from_le_bytes(load(&self.machine, slot).unwrap_or([0xff; 8]))
            } else {
                hr
            };
            if value == u64::MAX {
                continue;
            }
            let mut pointer = 0;
            if value != 0 && (output.is_none() || hr as i32 >= 0) {
                if let Ok(key) = u32::try_from(value) {
                    acquired.push(key);
                    match self.publish_interface(key) {
                        Ok(p) => {
                            if let Some(source) = call.query {
                                self.fronts.com.associate(source, key);
                            }
                            pointer = p.0;
                        }
                        Err(_) => failed = true,
                    }
                } else {
                    failed = true;
                }
            }
            let dst = output.map(|(at, _)| at);
            if let Some(at) = dst
                && self.machine.vm.memory.check(at, 8, Access::Write).is_err()
            {
                failed = true;
            }
            results.push((dst, pointer));
        }
        if failed {
            for key in acquired {
                self.rollback(key);
            }
            self.machine.state.regs[0] = NO_MEMORY.into();
        }
        for (dst, pointer) in results {
            let value = if failed { 0 } else { pointer };
            if let Some(at) = dst {
                let _ =
                    self.process
                        .write_guest(&mut self.machine.vm.memory, at, &value.to_le_bytes());
            } else {
                self.machine.state.regs[0] = value;
            }
        }
        if let Some(p) = call.scratch {
            let _ = self.machine.vm.unmap(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-SES-1, A64-CALL-6
    #[test]
    fn final_release_invalidates_every_face_and_reused_keys_check_the_table() {
        let mut m = Machine64::new(16);
        let mut objects = Objects::default();
        let texture = objects
            .publish(&mut m.vm, 1, GuestVa(16), |_| false)
            .unwrap();
        let surface = objects
            .publish(&mut m.vm, 2, GuestVa(32), |_| false)
            .unwrap();
        objects.associate(1, 2);
        objects.forget(1, |_| false);
        assert_eq!(objects.key(texture.0), u32::MAX);
        assert_eq!(objects.key(surface.0), u32::MAX);
        let buffer = objects
            .publish(&mut m.vm, 2, GuestVa(48), |_| false)
            .unwrap();
        assert_ne!(buffer, surface);
        assert_eq!(load::<8>(&m, buffer.0).unwrap(), 48u64.to_le_bytes());
        let replaced = objects
            .publish(&mut m.vm, 2, GuestVa(64), |_| false)
            .unwrap();
        assert_ne!(replaced, buffer);
        assert_eq!(objects.key(buffer.0), u32::MAX);
    }

    // spec: WINE-SES-1, A64-CALL-6
    #[test]
    fn second_lock_mapping_failure_releases_the_first_and_returns_both_service_addresses() {
        let mut m = Machine64::new(2);
        let at = m.vm.allocate(Placement::BottomUp, 32).unwrap().0;
        let locked = [(1, at, at + 8), (1, at + 16, at + 24)];
        for (address, (_, dst, len)) in [252u64, 128].into_iter().zip(locked) {
            m.vm.memory.write(dst, &address.to_le_bytes()).unwrap();
            m.vm.memory.write(len, &4u32.to_le_bytes()).unwrap();
        }
        let mut objects = Objects::default();
        let failure = objects.map_samples(
            &mut m,
            &locked,
            |_, _| Ok(()),
            |m, dst, bytes| m.vm.memory.write(dst, bytes).map_err(|_| INVALID),
        );
        assert_eq!(failure, Err((NO_MEMORY, [252, 128])));
        assert_eq!(load::<32>(&m, at).unwrap(), [0; 32]);
        assert!(objects.samples.is_empty());
        m.vm.allocate(Placement::TopDown, 4).unwrap();
    }
}
