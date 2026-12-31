use std::{cell::RefCell, rc::Rc};

use adv_abi::{
    dll::Forwarder,
    dll64::{Export64, ModuleImage64},
    guest::ms_x64::{Callee, Class, Invocation, Outgoing, ReturnValue},
};
use adv_cpu::{GuestVa, amd64::Permissions};
use adv_machine::amd64::{Machine64, Placement, Stack64, Stop64};
use adv_pe::{ExportTarget, Import, ImportModule, ImportName, Pe64Image, scn};

const PAGE: u64 = 0x1000;
const RW: Permissions = Permissions {
    read: true,
    write: true,
    execute: false,
};

/// Map the image as a loader does: rebased, and with its sections' protection.
fn load(machine: &mut Machine64, image: &ModuleImage64, base: GuestVa) {
    let pe = Pe64Image::parse(image.bytes()).unwrap();
    let size = u64::from(pe.mapped_size());
    machine.vm.reserve(Placement::Fixed(base), size).unwrap();
    machine.vm.commit(base, size, RW).unwrap();
    for region in pe.regions() {
        let at = base.0 + u64::from(region.rva);
        machine.vm.memory.write(at, region.data).unwrap();
    }
    for fixup in pe.relocations_for(base.0).unwrap() {
        let at = base.0 + u64::from(fixup.rva);
        machine
            .vm
            .memory
            .write(at, &fixup.value.to_le_bytes())
            .unwrap();
    }
    for region in pe.regions() {
        let flags = region.characteristics;
        let permissions = Permissions {
            read: true,
            write: flags & scn::MEM_WRITE != 0,
            execute: flags & scn::MEM_EXECUTE != 0,
        };
        let at = GuestVa(base.0 + u64::from(region.rva));
        let size = u64::from(region.virtual_size).next_multiple_of(PAGE);
        machine.vm.protect(at, size, permissions).unwrap();
    }
}

// spec: WINE-DLL-1
#[test]
fn entries_reach_their_host_calls_at_any_base_above_four_gib() {
    for base in [0x2_0000_0000, 0x7ff6_5000_0000].map(GuestVa) {
        let mut machine = Machine64::new(256);
        let calls = Rc::new(RefCell::new(Vec::new()));
        let log = calls.clone();
        let sum = machine
            .register_host_thunk(70, move |state, space| {
                let call = Invocation { state, space };
                let mut args = call.arguments(Callee::Function, Some(Class::Integer));
                let mut values = [0u64; 5];
                for value in &mut values {
                    *value = args.next().map_err(|e| format!("{e:?}"))?;
                }
                log.borrow_mut().push(values);
                let sum = values.iter().fold(0, |sum: u64, v| sum.wrapping_add(*v));
                call.finish(Some(ReturnValue::Rax(sum)))
                    .map_err(|e| format!("{e:?}"))
            })
            .unwrap();
        // A block of traps the caller dispatches by ID, two bytes apart.
        let block = machine.vm.install_thunks(&[80, 81]).unwrap();
        let image = ModuleImage64::build(
            "Fixture.DRV",
            Some(GuestVa(block.0 + 2)),
            &[
                Export64 {
                    name: "Sum",
                    ordinal: 1,
                    thunk: sum,
                },
                Export64 {
                    name: "Trap",
                    ordinal: 2,
                    thunk: block,
                },
                Export64 {
                    name: "SumAgain",
                    ordinal: 3,
                    thunk: sum,
                },
            ],
            &[Forwarder {
                name: "Moved",
                ordinal: 4,
                target: "other.Target",
            }],
            &[],
        )
        .unwrap();
        assert_eq!(image.name(), "fixture.drv");
        load(&mut machine, &image, base);
        let pe = Pe64Image::parse(image.bytes()).unwrap();
        let exports = pe.exports().unwrap();
        let entry = |name: &str| {
            let export = exports.iter().find(|e| e.name.as_deref() == Some(name));
            match &export.unwrap().target {
                ExportTarget::Rva(rva) => base.0 + u64::from(*rva),
                ExportTarget::Forwarder(target) => panic!("{target}"),
            }
        };
        assert_eq!(entry("Sum"), entry("SumAgain"));
        assert_eq!(
            exports[0].target,
            ExportTarget::Forwarder("other.Target".into())
        );
        let main = base.0 + u64::from(pe.headers().entry_rva);

        let done = machine.vm.install_thunks(&[99]).unwrap();
        let stack = Stack64::new(&mut machine.vm, 0x1_0000, PAGE).unwrap();
        let wide = [1u64 << 40, 2, 3 << 33, 4, u64::MAX];
        for (target, id) in [(entry("Sum"), 70), (entry("Trap"), 80), (main, 81)] {
            machine.state.regs[4] = stack.top.0;
            let mut call = Outgoing::new(false);
            for value in wide {
                call.push(value);
            }
            let Machine64 { vm, state, .. } = &mut machine;
            call.enter(state, &mut vm.memory, target, done.0).unwrap();
            assert_eq!(machine.run(10), Stop64::HostCall(id));
            assert_eq!(machine.dispatch_host_call(id), Ok(id == 70));
            // An unhandled trap returns through its own RET.
            assert_eq!(machine.run(10), Stop64::HostCall(99));
        }
        assert_eq!(*calls.borrow(), [wide]);
    }
}

// spec: WINE-DLL-2
#[test]
fn imports_read_the_live_slot_of_the_mapped_image() {
    let mut machine = Machine64::new(64);
    let import = |name| Import { name, iat_rva: 0 };
    let image = ModuleImage64::build(
        "fixture.dll",
        None,
        &[],
        &[],
        &[ImportModule {
            dll: "user32.dll".into(),
            imports: vec![
                import(ImportName::Name {
                    hint: 0,
                    name: "SendMessageW".into(),
                }),
                import(ImportName::Ordinal(9)),
            ],
        }],
    )
    .unwrap();
    let base = GuestVa(0x3_0000_0000);
    load(&mut machine, &image, base);
    assert!(image.import(base, "user32.dll", "sendmessagew").is_none());
    let slot = image.import(base, "USER32.dll", "#9").unwrap();
    assert_ne!(Some(slot), image.import(base, "user32.dll", "SendMessageW"));
    let pe = Pe64Image::parse(image.bytes()).unwrap();
    let iat = base.0 + u64::from(pe.imports().unwrap()[0].imports[1].iat_rva);
    for target in [0x7ff8_0000_1234u64, 0x5_0000_0000] {
        machine.vm.memory.write(iat, &target.to_le_bytes()).unwrap();
        assert_eq!(slot.target(&machine.vm.memory), Ok(GuestVa(target)));
    }
}

#[test]
fn host_modules_need_a_plain_dll_name() {
    for name in [
        "fixture",
        "fixture.exe",
        "dir\\fixture.dll",
        "c:fixture.drv",
    ] {
        assert!(ModuleImage64::build(name, None, &[], &[], &[]).is_err());
    }
}
