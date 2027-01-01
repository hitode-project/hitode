use super::*;
use adv_machine::amd64::Placement;

// spec: GFX-VK-1
#[test]
fn mapped_suballocations_copy_at_submit_and_signal_the_fence() {
    use Api::*;
    let mut vm = Vm64::new(SparseMemory::new(1024));
    let base = vm.allocate(Placement::TopDown, 4096).unwrap().0;
    let mut ext = Ext::default();
    ext.insert(Windows {
        client: |_, hwnd| (hwnd == 42).then_some([800, 600]),
        front_frame: |_, _, _| {},
    });
    let mut loader = Loader::default();
    loader.install(&mut vm).unwrap();
    let out = base + 512;
    let mut invoke = |vm: &mut Vm64, api, args: &[u64]| {
        let name = ENTRIES.iter().find(|e| e.2 == api).unwrap().0;
        let entry = loader.export(name).unwrap().0;
        let mut state = Amd64State::new(entry);
        let rsp = base + 0x800;
        state.regs[4] = rsp;
        put(&mut vm.memory, rsp, base).unwrap();
        for (i, &arg) in args.iter().enumerate() {
            if i < 4 {
                state.regs[[1, 2, 8, 9][i]] = arg;
            } else {
                put(&mut vm.memory, rsp + 8 + i as u64 * 8, arg).unwrap();
            }
        }
        while loader.dispatch(entry, &mut state, vm, &mut ext).unwrap() {}
        assert_eq!(state.rip, base);
        state.regs[0]
    };
    put(&mut vm.memory, base + 32, 42u64).unwrap();
    invoke(&mut vm, CreateWin32SurfaceKHR, &[1, base, 0, out]);
    let surface = wide(&vm.memory, out).unwrap();
    invoke(
        &mut vm,
        GetPhysicalDeviceSurfaceCapabilitiesKHR,
        &[1, surface, out],
    );
    assert_eq!(word(&vm.memory, out + 8).unwrap(), 800);
    assert_eq!(word(&vm.memory, out + 12).unwrap(), 600);
    put(&mut vm.memory, base + 16, 4096u64).unwrap();
    put(&mut vm.memory, base + 24, 1u32).unwrap();
    invoke(&mut vm, AllocateMemory, &[1, base, 0, out]);
    let memory = wide(&vm.memory, out).unwrap();
    invoke(&mut vm, MapMemory, &[1, memory, 0, u64::MAX, 0, out]);
    let mapped = wide(&vm.memory, out).unwrap();
    assert!(mapped > u64::from(u32::MAX));
    put(&mut vm.memory, base + 24, 256u64).unwrap();
    let [src, dst] = [0, 256].map(|offset| {
        invoke(&mut vm, CreateBuffer, &[1, base, 0, out]);
        let b = wide(&vm.memory, out).unwrap();
        invoke(&mut vm, BindBufferMemory, &[1, b, memory, offset]);
        b
    });
    put(&mut vm.memory, base + 28, 1u32).unwrap();
    invoke(&mut vm, AllocateCommandBuffers, &[1, base, out]);
    let cb = wide(&vm.memory, out).unwrap();
    put(&mut vm.memory, base + 24, 1u32).unwrap();
    invoke(&mut vm, AllocateCommandBuffers, &[1, base, out + 16]);
    let secondary = wide(&vm.memory, out + 16).unwrap();
    invoke(&mut vm, BeginCommandBuffer, &[secondary, base]);
    put(&mut vm.memory, base, [4u64, 8, 4]).unwrap();
    invoke(&mut vm, CmdCopyBuffer, &[secondary, src, dst, 1, base]);
    invoke(&mut vm, EndCommandBuffer, &[secondary]);
    invoke(&mut vm, BeginCommandBuffer, &[cb, base]);
    invoke(&mut vm, CmdExecuteCommands, &[cb, 1, out + 16]);
    invoke(&mut vm, EndCommandBuffer, &[cb]);
    put(&mut vm.memory, mapped + 4, 0x0123_4567u32).unwrap();
    invoke(&mut vm, CreateFence, &[1, base, 0, out + 8]);
    let fence = wide(&vm.memory, out + 8).unwrap();
    assert_eq!(invoke(&mut vm, GetFenceStatus, &[1, fence]), 1);
    put(&mut vm.memory, base + 16, 0u64).unwrap();
    put(&mut vm.memory, base + 40, 1u32).unwrap();
    put(&mut vm.memory, base + 48, out).unwrap();
    invoke(&mut vm, QueueSubmit, &[2, 1, base, fence]);
    assert_eq!(
        invoke(&mut vm, WaitForFences, &[1, 1, out + 8, 1, 5_000_000_000]),
        0
    );
    assert_eq!(word(&vm.memory, mapped + 264).unwrap(), 0x0123_4567);
    invoke(&mut vm, UnmapMemory, &[1, memory]);
    assert!(word(&vm.memory, mapped).is_err());
}

struct Harness {
    vm: Vm64,
    ext: Ext,
    loader: Loader,
    base: u64,
}

impl Harness {
    fn new() -> Self {
        let mut vm = Vm64::new(SparseMemory::new(1024));
        let base = vm.allocate(Placement::TopDown, 65536).unwrap().0;
        let mut ext = Ext::default();
        ext.insert(Windows {
            client: |_, hwnd| (hwnd == 42).then_some([800, 600]),
            front_frame: |_, _, _| {},
        });
        let mut loader = Loader::default();
        loader.install(&mut vm).unwrap();
        Self {
            vm,
            ext,
            loader,
            base,
        }
    }

    fn invoke(&mut self, api: Api, args: &[u64]) -> u64 {
        let name = ENTRIES.iter().find(|e| e.2 == api).unwrap().0;
        let entry = self.loader.export(name).unwrap().0;
        let mut state = Amd64State::new(entry);
        let rsp = self.base + 0xf000;
        state.regs[4] = rsp;
        put(&mut self.vm.memory, rsp, self.base).unwrap();
        for (i, &arg) in args.iter().enumerate() {
            if i < 4 {
                state.regs[[1, 2, 8, 9][i]] = arg;
            } else {
                put(&mut self.vm.memory, rsp + 8 + i as u64 * 8, arg).unwrap();
            }
        }
        while self
            .loader
            .dispatch(entry, &mut state, &mut self.vm, &mut self.ext)
            .unwrap()
        {}
        assert_eq!(state.rip, self.base);
        state.regs[0]
    }

    fn alloc_host_memory(&mut self, size: u64) -> (u64, u64) {
        let info = self.base + 0x100;
        let out = self.base + 0x180;
        put(&mut self.vm.memory, info + 16, size).unwrap();
        put(&mut self.vm.memory, info + 24, 1u32).unwrap();
        assert_eq!(self.invoke(Api::AllocateMemory, &[1, info, 0, out]), 0);
        let mem = wide(&self.vm.memory, out).unwrap();
        assert_eq!(
            self.invoke(Api::MapMemory, &[1, mem, 0, u64::MAX, 0, out]),
            0
        );
        (mem, wide(&self.vm.memory, out).unwrap())
    }

    fn create_buffer(&mut self, mem: u64, offset: u64, size: u64) -> u64 {
        let info = self.base + 0x200;
        let out = self.base + 0x280;
        put(&mut self.vm.memory, info + 24, size).unwrap();
        assert_eq!(self.invoke(Api::CreateBuffer, &[1, info, 0, out]), 0);
        let buf = wide(&self.vm.memory, out).unwrap();
        assert_eq!(
            self.invoke(Api::BindBufferMemory, &[1, buf, mem, offset]),
            0
        );
        buf
    }

    fn create_image_2d(
        &mut self,
        width: u32,
        height: u32,
        mips: u32,
        layers: u32,
        usage: u32,
    ) -> u64 {
        let info = self.base + 0x300;
        let out = self.base + 0x380;
        self.vm.memory.write(info, &[0; 64]).unwrap();
        put(&mut self.vm.memory, info + 20, 1u32).unwrap(); // VK_IMAGE_TYPE_2D
        put(&mut self.vm.memory, info + 24, 37u32).unwrap(); // VK_FORMAT_R8G8B8A8_UNORM
        put(&mut self.vm.memory, info + 28, [width, height, 1u32]).unwrap();
        put(&mut self.vm.memory, info + 40, mips).unwrap();
        put(&mut self.vm.memory, info + 44, layers).unwrap();
        put(&mut self.vm.memory, info + 48, 1u32).unwrap(); // samples = 1
        put(&mut self.vm.memory, info + 52, 0u32).unwrap(); // tiling = OPTIMAL
        put(&mut self.vm.memory, info + 56, usage).unwrap();
        assert_eq!(self.invoke(Api::CreateImage, &[1, info, 0, out]), 0);
        wide(&self.vm.memory, out).unwrap()
    }

    fn create_image_view(
        &mut self,
        image: u64,
        base_mip: u32,
        mips: u32,
        base_layer: u32,
        layers: u32,
    ) -> u64 {
        let info = self.base + 0x400;
        let out = self.base + 0x480;
        self.vm.memory.write(info, &[0; 80]).unwrap();
        put(&mut self.vm.memory, info + 24, image).unwrap();
        put(&mut self.vm.memory, info + 36, 37u32).unwrap(); // VK_FORMAT_R8G8B8A8_UNORM
        put(&mut self.vm.memory, info + 56, 1u32).unwrap(); // COLOR aspect
        put(
            &mut self.vm.memory,
            info + 60,
            [base_mip, mips, base_layer, layers],
        )
        .unwrap();
        assert_eq!(self.invoke(Api::CreateImageView, &[1, info, 0, out]), 0);
        wide(&self.vm.memory, out).unwrap()
    }

    fn alloc_cb(&mut self) -> u64 {
        let info = self.base + 0x500;
        let out = self.base + 0x580;
        self.vm.memory.write(info, &[0; 32]).unwrap();
        put(&mut self.vm.memory, info + 28, 1u32).unwrap();
        assert_eq!(self.invoke(Api::AllocateCommandBuffers, &[1, info, out]), 0);
        wide(&self.vm.memory, out).unwrap()
    }

    fn submit_and_wait(&mut self, cb: u64) {
        let submit = self.base + 0x600;
        let cb_slot = self.base + 0x680;
        let fence_info = self.base + 0x690;
        let fence_slot = self.base + 0x6b0;
        self.vm.memory.write(submit, &[0; 72]).unwrap();
        self.vm.memory.write(fence_info, &[0; 24]).unwrap();
        put(&mut self.vm.memory, cb_slot, cb).unwrap();
        put(&mut self.vm.memory, submit + 40, 1u32).unwrap();
        put(&mut self.vm.memory, submit + 48, cb_slot).unwrap();
        assert_eq!(
            self.invoke(Api::CreateFence, &[1, fence_info, 0, fence_slot]),
            0
        );
        let fence = wide(&self.vm.memory, fence_slot).unwrap();
        assert_eq!(self.invoke(Api::QueueSubmit, &[2, 1, submit, fence]), 0);
        assert_eq!(
            self.invoke(Api::WaitForFences, &[1, 1, fence_slot, 1, 5_000_000_000]),
            0
        );
    }

    fn insert_wgsl_shader(&mut self, source: &str) -> u64 {
        // Ensure loader state is initialized.
        let out = self.base + 0x700;
        assert_eq!(self.invoke(Api::CreateInstance, &[out, 0, out + 8]), 0);
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let shader =
            pipeline::lower_module(module, xxhash_rust::xxh3::xxh3_64(source.as_bytes())).unwrap();
        let state = self.loader.state.as_mut().unwrap();
        let id = state.id();
        state.shaders.insert(id, shader);
        id
    }
}

// spec: GFX-VK-1
#[test]
fn push_constants_and_32_bit_args_ignore_upper_bits() {
    use Api::*;
    const JUNK: u64 = 0xdead_beef_0000_0000;
    let mut h = Harness::new();
    let (mem, mapped) = h.alloc_host_memory(4096);
    let out_buf = h.create_buffer(mem, 0, 256);

    let shader = h.insert_wgsl_shader(
        "
        struct Push { value: u32, extra: u32 }
        var<immediate> pc: Push;
        @group(0) @binding(0) var<storage, read_write> dst: array<u32>;
        @compute @workgroup_size(1) fn cs() {
            dst[0] = pc.value;
            dst[1] = pc.extra;
        }
        ",
    );

    let name_ptr = h.base + 0x1000;
    h.vm.memory.write(name_ptr, b"cs\0").unwrap();
    let pipe_info = h.base + 0x1100;
    let pipe_out = h.base + 0x1200;
    h.vm.memory.write(pipe_info, &[0; 96]).unwrap();
    put(&mut h.vm.memory, pipe_info + 24 + 24, shader).unwrap();
    put(&mut h.vm.memory, pipe_info + 24 + 32, name_ptr).unwrap();
    assert_eq!(
        h.invoke(CreateComputePipelines, &[1, 0, 1, pipe_info, 0, pipe_out]),
        0
    );
    let compute_pipe = wide(&h.vm.memory, pipe_out).unwrap();

    // Allocate and update descriptor set pointing binding 0 at out_buf.
    let ds_alloc = h.base + 0x1300;
    let ds_out = h.base + 0x1380;
    h.vm.memory.write(ds_alloc, &[0; 32]).unwrap();
    put(&mut h.vm.memory, ds_alloc + 24, 1u32).unwrap();
    assert_eq!(h.invoke(AllocateDescriptorSets, &[1, ds_alloc, ds_out]), 0);
    let set = wide(&h.vm.memory, ds_out).unwrap();

    let buf_info = h.base + 0x1400;
    put(&mut h.vm.memory, buf_info, [out_buf, 0, 256]).unwrap();
    let write_ds = h.base + 0x1440;
    h.vm.memory.write(write_ds, &[0; 64]).unwrap();
    put(&mut h.vm.memory, write_ds + 16, set).unwrap();
    put(&mut h.vm.memory, write_ds + 24, 0u32).unwrap(); // binding 0
    put(&mut h.vm.memory, write_ds + 32, 1u32).unwrap(); // descriptorCount
    put(&mut h.vm.memory, write_ds + 36, 7u32).unwrap(); // STORAGE_BUFFER
    put(&mut h.vm.memory, write_ds + 48, buf_info).unwrap();
    assert_eq!(h.invoke(UpdateDescriptorSets, &[1, 1, write_ds, 0, 0]), 0);

    let cb = h.alloc_cb();
    let pc_data = h.base + 0x1500;
    put(&mut h.vm.memory, pc_data, [0x1122_3344u32, 0x5566_7788]).unwrap();
    assert_eq!(h.invoke(BeginCommandBuffer, &[cb, h.base + 0x1540]), 0);
    assert_eq!(h.invoke(CmdBindPipeline, &[cb, JUNK | 1, compute_pipe]), 0);
    assert_eq!(
        h.invoke(
            CmdBindDescriptorSets,
            &[cb, JUNK | 1, 0, JUNK, JUNK | 1, ds_out, JUNK, 0]
        ),
        0
    );
    // Offset (arg 3) and size (arg 4, on the stack!) carry junk upper 32 bits.
    assert_eq!(
        h.invoke(
            CmdPushConstants,
            &[cb, 0, JUNK | 0x20, JUNK, JUNK | 8, pc_data]
        ),
        0
    );
    assert_eq!(h.invoke(CmdBindIndexBuffer, &[cb, out_buf, 0, JUNK]), 0);
    assert_eq!(
        h.invoke(CmdDispatch, &[cb, JUNK | 1, JUNK | 1, JUNK | 1]),
        0
    );
    assert_eq!(h.invoke(EndCommandBuffer, &[cb]), 0);
    h.submit_and_wait(cb);
    assert_eq!(word(&h.vm.memory, mapped).unwrap(), 0x1122_3344);
    assert_eq!(word(&h.vm.memory, mapped + 4).unwrap(), 0x5566_7788);

    // WaitForFences with waitAll=0 and junk upper 32 bits succeeds when one of two fences is signaled.
    let f_info = h.base + 0x1600;
    let fences = h.base + 0x1640;
    h.vm.memory.write(f_info, &[0; 24]).unwrap();
    assert_eq!(h.invoke(CreateFence, &[1, f_info, 0, fences]), 0); // unsignaled
    put(&mut h.vm.memory, f_info + 16, 1u32).unwrap();
    assert_eq!(h.invoke(CreateFence, &[1, f_info, 0, fences + 8]), 0); // signaled
    assert_eq!(h.invoke(WaitForFences, &[1, JUNK | 2, fences, JUNK, 0]), 0);

    // ResetQueryPool with junk upper 32 bits on firstQuery and queryCount.
    let qp_info = h.base + 0x1700;
    let qp_out = h.base + 0x1740;
    h.vm.memory.write(qp_info, &[0; 32]).unwrap();
    put(&mut h.vm.memory, qp_info + 20, 2u32).unwrap(); // TIMESTAMP
    put(&mut h.vm.memory, qp_info + 24, 4u32).unwrap();
    if h.invoke(CreateQueryPool, &[1, qp_info, 0, qp_out]) == 0 {
        let qp = wide(&h.vm.memory, qp_out).unwrap();
        assert_eq!(h.invoke(ResetQueryPool, &[1, qp, JUNK | 1, JUNK | 2]), 0);
    }
}

// spec: GFX-VK-1
#[test]
fn graphics_and_compute_bindings_stay_independent() {
    use Api::*;
    let mut h = Harness::new();
    let (mem, mapped) = h.alloc_host_memory(4096);
    // Graphics descriptor buffer at offset 0: green color (0, 1, 0, 1)
    let gfx_buf = h.create_buffer(mem, 0, 256);
    put(
        &mut h.vm.memory,
        mapped,
        [0.0f32, 1.0, 0.0, 1.0].map(f32::to_bits),
    )
    .unwrap();
    // Compute input buffer at offset 256: sentinel 0x1234_5678
    let cmp_in = h.create_buffer(mem, 256, 256);
    put(&mut h.vm.memory, mapped + 256, 0x1234_5678u32).unwrap();
    // Compute output buffer at offset 512
    let cmp_out = h.create_buffer(mem, 512, 256);
    // Readback buffer for color attachment at offset 768
    let readback = h.create_buffer(mem, 768, 256);

    let target = h.create_image_2d(4, 4, 1, 1, 1 | 2 | 16);
    let target_view = h.create_image_view(target, 0, 1, 0, 1);

    let gfx_shader = h.insert_wgsl_shader(
        "
        @group(0) @binding(0) var<storage, read> color: vec4<f32>;
        @vertex fn vs(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
            var pos = array<vec2<f32>, 3>(
                vec2<f32>(-1.0, -1.0),
                vec2<f32>(3.0, -1.0),
                vec2<f32>(-1.0, 3.0)
            );
            return vec4<f32>(pos[idx], 0.0, 1.0);
        }
        @fragment fn fs() -> @location(0) vec4<f32> {
            return color;
        }
        ",
    );
    let cmp_shader = h.insert_wgsl_shader(
        "
        @group(0) @binding(0) var<storage, read> src: array<u32>;
        @group(0) @binding(1) var<storage, read_write> dst: array<u32>;
        @compute @workgroup_size(1) fn cs() {
            dst[0] = src[0];
        }
        ",
    );

    // Create graphics pipeline.
    let vs_name = h.base + 0x2000;
    let fs_name = h.base + 0x2010;
    let cs_name = h.base + 0x2020;
    h.vm.memory.write(vs_name, b"vs\0").unwrap();
    h.vm.memory.write(fs_name, b"fs\0").unwrap();
    h.vm.memory.write(cs_name, b"cs\0").unwrap();

    let stages = h.base + 0x2100;
    h.vm.memory.write(stages, &[0; 96]).unwrap();
    put(&mut h.vm.memory, stages + 20, 1u32).unwrap(); // VERTEX
    put(&mut h.vm.memory, stages + 24, gfx_shader).unwrap();
    put(&mut h.vm.memory, stages + 32, vs_name).unwrap();
    put(&mut h.vm.memory, stages + 48 + 20, 16u32).unwrap(); // FRAGMENT
    put(&mut h.vm.memory, stages + 48 + 24, gfx_shader).unwrap();
    put(&mut h.vm.memory, stages + 48 + 32, fs_name).unwrap();

    let ia = h.base + 0x2200;
    h.vm.memory.write(ia, &[0; 32]).unwrap();
    put(&mut h.vm.memory, ia + 20, 3u32).unwrap(); // TRIANGLE_LIST

    let vp_data = h.base + 0x2240;
    put(
        &mut h.vm.memory,
        vp_data,
        [0.0f32, 0.0, 4.0, 4.0, 0.0, 1.0].map(f32::to_bits),
    )
    .unwrap();
    let sc_data = h.base + 0x2260;
    put(&mut h.vm.memory, sc_data, [0u32, 0, 4, 4]).unwrap();
    let vp_state = h.base + 0x2280;
    h.vm.memory.write(vp_state, &[0; 48]).unwrap();
    put(&mut h.vm.memory, vp_state + 20, 1u32).unwrap();
    put(&mut h.vm.memory, vp_state + 24, vp_data).unwrap();
    put(&mut h.vm.memory, vp_state + 32, 1u32).unwrap();
    put(&mut h.vm.memory, vp_state + 40, sc_data).unwrap();

    let raster = h.base + 0x22c0;
    h.vm.memory.write(raster, &[0; 64]).unwrap();

    let blend_att = h.base + 0x2300;
    h.vm.memory.write(blend_att, &[0; 32]).unwrap();
    put(&mut h.vm.memory, blend_att + 28, 0xfu32).unwrap();
    let blend_state = h.base + 0x2340;
    h.vm.memory.write(blend_state, &[0; 48]).unwrap();
    put(&mut h.vm.memory, blend_state + 28, 1u32).unwrap();
    put(&mut h.vm.memory, blend_state + 32, blend_att).unwrap();

    let gfx_info = h.base + 0x2400;
    let gfx_out = h.base + 0x2500;
    h.vm.memory.write(gfx_info, &[0; 144]).unwrap();
    put(&mut h.vm.memory, gfx_info + 20, 2u32).unwrap();
    put(&mut h.vm.memory, gfx_info + 24, stages).unwrap();
    put(&mut h.vm.memory, gfx_info + 40, ia).unwrap();
    put(&mut h.vm.memory, gfx_info + 56, vp_state).unwrap();
    put(&mut h.vm.memory, gfx_info + 64, raster).unwrap();
    put(&mut h.vm.memory, gfx_info + 88, blend_state).unwrap();
    assert_eq!(
        h.invoke(CreateGraphicsPipelines, &[1, 0, 1, gfx_info, 0, gfx_out]),
        0
    );
    let gfx_pipe = wide(&h.vm.memory, gfx_out).unwrap();

    // Create compute pipeline.
    let cmp_info = h.base + 0x2600;
    let cmp_out_slot = h.base + 0x2700;
    h.vm.memory.write(cmp_info, &[0; 96]).unwrap();
    put(&mut h.vm.memory, cmp_info + 24 + 24, cmp_shader).unwrap();
    put(&mut h.vm.memory, cmp_info + 24 + 32, cs_name).unwrap();
    assert_eq!(
        h.invoke(
            CreateComputePipelines,
            &[1, 0, 1, cmp_info, 0, cmp_out_slot]
        ),
        0
    );
    let cmp_pipe = wide(&h.vm.memory, cmp_out_slot).unwrap();

    // Allocate 2 descriptor sets: one for graphics, one for compute (both use set 0 binding 0).
    let ds_alloc = h.base + 0x2800;
    let ds_slots = h.base + 0x2840;
    h.vm.memory.write(ds_alloc, &[0; 32]).unwrap();
    put(&mut h.vm.memory, ds_alloc + 24, 2u32).unwrap();
    assert_eq!(
        h.invoke(AllocateDescriptorSets, &[1, ds_alloc, ds_slots]),
        0
    );
    let gfx_set = wide(&h.vm.memory, ds_slots).unwrap();
    let cmp_set = wide(&h.vm.memory, ds_slots + 8).unwrap();

    let buf_infos = h.base + 0x2900;
    put(&mut h.vm.memory, buf_infos, [gfx_buf, 0, 256]).unwrap();
    put(&mut h.vm.memory, buf_infos + 24, [cmp_in, 0, 256]).unwrap();
    put(&mut h.vm.memory, buf_infos + 48, [cmp_out, 0, 256]).unwrap();
    let writes = h.base + 0x2a00;
    h.vm.memory.write(writes, &[0; 192]).unwrap();
    for (idx, (set, binding, info)) in [
        (gfx_set, 0u32, buf_infos),
        (cmp_set, 0u32, buf_infos + 24),
        (cmp_set, 1u32, buf_infos + 48),
    ]
    .into_iter()
    .enumerate()
    {
        let at = writes + 64 * idx as u64;
        put(&mut h.vm.memory, at + 16, set).unwrap();
        put(&mut h.vm.memory, at + 24, binding).unwrap();
        put(&mut h.vm.memory, at + 32, 1u32).unwrap();
        put(&mut h.vm.memory, at + 36, 7u32).unwrap(); // STORAGE_BUFFER
        put(&mut h.vm.memory, at + 48, info).unwrap();
    }
    assert_eq!(h.invoke(UpdateDescriptorSets, &[1, 3, writes, 0, 0]), 0);

    // Record: bind graphics pipeline & descriptors -> bind compute pipeline & descriptors ->
    // dispatch compute -> draw graphics WITHOUT rebinding graphics pipeline or descriptors!
    let cb = h.alloc_cb();
    let rend_att = h.base + 0x2c00;
    h.vm.memory.write(rend_att, &[0; 72]).unwrap();
    put(&mut h.vm.memory, rend_att + 16, target_view).unwrap();
    put(&mut h.vm.memory, rend_att + 44, 1u32).unwrap(); // CLEAR
    let rend_info = h.base + 0x2c80;
    h.vm.memory.write(rend_info, &[0; 64]).unwrap();
    put(&mut h.vm.memory, rend_info + 20, [0u32, 0, 4, 4]).unwrap();
    put(&mut h.vm.memory, rend_info + 44, 1u32).unwrap();
    put(&mut h.vm.memory, rend_info + 48, rend_att).unwrap();

    let copy_reg = h.base + 0x2d00;
    h.vm.memory.write(copy_reg, &[0; 56]).unwrap();
    put(&mut h.vm.memory, copy_reg + 16, [1u32, 0, 0, 1]).unwrap();
    put(&mut h.vm.memory, copy_reg + 44, [4u32, 4, 1]).unwrap();

    assert_eq!(h.invoke(BeginCommandBuffer, &[cb, h.base + 0x2e00]), 0);
    assert_eq!(h.invoke(CmdBindPipeline, &[cb, 0, gfx_pipe]), 0);
    assert_eq!(
        h.invoke(CmdBindDescriptorSets, &[cb, 0, 0, 0, 1, ds_slots, 0, 0]),
        0
    );
    assert_eq!(h.invoke(CmdBindPipeline, &[cb, 1, cmp_pipe]), 0);
    assert_eq!(
        h.invoke(CmdBindDescriptorSets, &[cb, 1, 0, 0, 1, ds_slots + 8, 0, 0]),
        0
    );
    assert_eq!(h.invoke(CmdDispatch, &[cb, 1, 1, 1]), 0);
    assert_eq!(h.invoke(CmdBeginRenderingKHR, &[cb, rend_info]), 0);
    assert_eq!(h.invoke(CmdDraw, &[cb, 3, 1, 0, 0]), 0);
    assert_eq!(h.invoke(CmdEndRenderingKHR, &[cb]), 0);
    assert_eq!(
        h.invoke(
            CmdCopyImageToBuffer,
            &[cb, target, 0, readback, 1, copy_reg]
        ),
        0
    );
    assert_eq!(h.invoke(EndCommandBuffer, &[cb]), 0);

    h.submit_and_wait(cb);
    assert_eq!(word(&h.vm.memory, mapped + 512).unwrap(), 0x1234_5678);
    let mut pixel = [0u8; 4];
    h.vm.memory.read(mapped + 768, &mut pixel).unwrap();
    assert_eq!(pixel, [0, 255, 0, 255]);
}

// spec: GFX-VK-1
#[test]
fn array_image_transfers_copy_all_requested_layers() {
    use Api::*;
    let mut h = Harness::new();
    let (mem, mapped) = h.alloc_host_memory(4096);
    let upload_buf = h.create_buffer(mem, 0, 256);
    let download_buf = h.create_buffer(mem, 256, 256);

    // 2x2 RGBA8, 2 layers: 16 bytes per layer -> 32 bytes total.
    let layer0 = [0xff00_00ffu32; 4]; // red (R=255, A=255)
    let layer1 = [0xffff_0000u32; 4]; // blue (B=255, A=255)
    put(&mut h.vm.memory, mapped, layer0).unwrap();
    put(&mut h.vm.memory, mapped + 16, layer1).unwrap();

    let src_img = h.create_image_2d(2, 2, 1, 2, 1 | 2);
    let dst_img = h.create_image_2d(2, 2, 1, 2, 1 | 2);

    let b2i = h.base + 0x3000;
    h.vm.memory.write(b2i, &[0; 56]).unwrap();
    put(&mut h.vm.memory, b2i + 16, [1u32, 0, 0, 2]).unwrap(); // layerCount = 2
    put(&mut h.vm.memory, b2i + 44, [2u32, 2, 1]).unwrap(); // extent = (2, 2, 1)

    let i2i = h.base + 0x3100;
    h.vm.memory.write(i2i, &[0; 68]).unwrap();
    put(&mut h.vm.memory, i2i, [1u32, 0, 0, 2]).unwrap(); // src layerCount = 2
    put(&mut h.vm.memory, i2i + 28, [1u32, 0, 0, 2]).unwrap(); // dst layerCount = 2
    put(&mut h.vm.memory, i2i + 56, [2u32, 2, 1]).unwrap(); // extent = (2, 2, 1)

    let i2b = h.base + 0x3200;
    h.vm.memory.write(i2b, &[0; 56]).unwrap();
    put(&mut h.vm.memory, i2b + 16, [1u32, 0, 0, u32::MAX]).unwrap(); // VK_REMAINING_ARRAY_LAYERS
    put(&mut h.vm.memory, i2b + 44, [2u32, 2, 1]).unwrap();

    let cb = h.alloc_cb();
    assert_eq!(h.invoke(BeginCommandBuffer, &[cb, h.base + 0x3300]), 0);
    assert_eq!(
        h.invoke(CmdCopyBufferToImage, &[cb, upload_buf, src_img, 0, 1, b2i]),
        0
    );
    assert_eq!(
        h.invoke(CmdCopyImage, &[cb, src_img, 0, dst_img, 0, 1, i2i]),
        0
    );
    assert_eq!(
        h.invoke(
            CmdCopyImageToBuffer,
            &[cb, dst_img, 0, download_buf, 1, i2b]
        ),
        0
    );
    assert_eq!(h.invoke(EndCommandBuffer, &[cb]), 0);
    h.submit_and_wait(cb);

    for i in 0..4u64 {
        assert_eq!(
            word(&h.vm.memory, mapped + 256 + i * 4).unwrap(),
            0xff00_00ff,
            "layer 0 pixel {i}"
        );
        assert_eq!(
            word(&h.vm.memory, mapped + 256 + 16 + i * 4).unwrap(),
            0xffff_0000,
            "layer 1 pixel {i}"
        );
    }
}

// spec: GFX-VK-1
#[test]
fn clear_color_image_respects_subresource_ranges() {
    use Api::*;
    const JUNK: u64 = 0xdead_beef_0000_0000;
    let mut h = Harness::new();
    let (mem, mapped) = h.alloc_host_memory(4096);
    let readback = h.create_buffer(mem, 0, 1024);

    // 4x4 RGBA8, 2 mips (4x4, 2x2), 2 array layers, TRANSFER_SRC | TRANSFER_DST only.
    let img = h.create_image_2d(4, 4, 2, 2, 1 | 2);

    let red = h.base + 0x4000;
    let green = h.base + 0x4010;
    let blue = h.base + 0x4020;
    put(
        &mut h.vm.memory,
        red,
        [1.0f32, 0.0, 0.0, 1.0].map(f32::to_bits),
    )
    .unwrap();
    put(
        &mut h.vm.memory,
        green,
        [0.0f32, 1.0, 0.0, 1.0].map(f32::to_bits),
    )
    .unwrap();
    put(
        &mut h.vm.memory,
        blue,
        [0.0f32, 0.0, 1.0, 1.0].map(f32::to_bits),
    )
    .unwrap();

    // Ranges: (mip 0, layer 0), (mip 0, layer 1), (mip 1, all remaining layers).
    let range_m0l0 = h.base + 0x4100;
    let range_m0l1 = h.base + 0x4120;
    let range_m1all = h.base + 0x4140;
    put(&mut h.vm.memory, range_m0l0, [1u32, 0, 1, 0, 1]).unwrap();
    put(&mut h.vm.memory, range_m0l1, [1u32, 0, 1, 1, 1]).unwrap();
    put(&mut h.vm.memory, range_m1all, [1u32, 1, 1, 0, u32::MAX]).unwrap();

    // Copy regions to read back all 4 subresources into distinct buffer offsets.
    let regions = h.base + 0x4200;
    h.vm.memory.write(regions, &[0; 56 * 4]).unwrap();
    for (idx, (buf_off, mip, layer, dim)) in [
        (0u64, 0u32, 0u32, 4u32),
        (256, 0, 1, 4),
        (512, 1, 0, 2),
        (768, 1, 1, 2),
    ]
    .into_iter()
    .enumerate()
    {
        let at = regions + 56 * idx as u64;
        put(&mut h.vm.memory, at, buf_off).unwrap();
        put(&mut h.vm.memory, at + 16, [1u32, mip, layer, 1]).unwrap();
        put(&mut h.vm.memory, at + 44, [dim, dim, 1]).unwrap();
    }

    let cb = h.alloc_cb();
    assert_eq!(h.invoke(BeginCommandBuffer, &[cb, h.base + 0x4400]), 0);
    assert_eq!(
        h.invoke(CmdClearColorImage, &[cb, img, 0, red, JUNK | 1, range_m0l0]),
        0
    );
    assert_eq!(
        h.invoke(CmdClearColorImage, &[cb, img, 0, green, 1, range_m0l1]),
        0
    );
    assert_eq!(
        h.invoke(CmdClearColorImage, &[cb, img, 0, blue, 1, range_m1all]),
        0
    );
    assert_eq!(
        h.invoke(CmdCopyImageToBuffer, &[cb, img, 0, readback, 4, regions]),
        0
    );
    assert_eq!(h.invoke(EndCommandBuffer, &[cb]), 0);
    h.submit_and_wait(cb);

    assert_eq!(word(&h.vm.memory, mapped).unwrap(), 0xff00_00ff); // mip 0 layer 0 = red
    assert_eq!(word(&h.vm.memory, mapped + 256).unwrap(), 0xff00_ff00); // mip 0 layer 1 = green
    assert_eq!(word(&h.vm.memory, mapped + 512).unwrap(), 0xffff_0000); // mip 1 layer 0 = blue
    assert_eq!(word(&h.vm.memory, mapped + 768).unwrap(), 0xffff_0000); // mip 1 layer 1 = blue
}
