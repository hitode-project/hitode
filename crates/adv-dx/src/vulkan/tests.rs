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
