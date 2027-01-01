//! Modules and stacks at the edge of what is mapped.
use super::*;

/// An image exporting `names`, mapped by a loader.
fn exporter(world: &mut World, names: &[&'static str]) -> (u64, u64) {
    let exports: Vec<_> = (1..)
        .zip(names)
        .map(|(ordinal, name)| Export64 {
            name,
            ordinal,
            thunk: world.returned,
        })
        .collect();
    let image = ModuleImage64::build("edge.dll", None, &exports, &[], &[]).unwrap();
    let size = Pe64Image::parse(image.bytes()).unwrap().mapped_size();
    (world.map(image.bytes()), size.into())
}

/// The export directory of the image at `base`.
fn directory(world: &World, base: u64) -> u64 {
    let nt = base + u64::from(world.u32(base + 0x3c));
    base + u64::from(world.u32(nt + 0x88))
}

// spec: WINE-DLL-1
#[test]
fn an_image_without_exports_has_none() {
    let mut world = World::new();
    let image = world.drivers.user.bytes().to_vec();
    let base = world.map(&image);
    assert_eq!(directory(&world, base), base);
    // Read as a directory, these headers would export a function.
    assert!(world.u32(base + 0x3c) >= 0x54);
    world.write_words(base + 0x14, &[1, 1, 0x40, 0x44, 0x48]);
    world.write_words(base + 0x40, &[0x1000, 0x4c, 0]);
    world.write(base + 0x4c, b"Stub\0");
    let memory = &world.guest.vm.memory;
    assert_eq!(module_export(memory, base, "Stub"), None);
}

// spec: WINE-DLL-1
#[test]
fn a_short_export_name_can_end_where_the_image_does() {
    let mut world = World::new();
    let (base, size) = exporter(&mut world, &["Aa", "Mm", "ZzLongestOfAll"]);
    let memory = &world.guest.vm.memory;
    assert!(memory.read(base + size, &mut [0]).is_err());
    let found = module_export(memory, base, "Mm");
    assert!(found.is_some());

    // The search for any name compares it with the middle one first.
    let directory = directory(&world, base);
    let names = base + u64::from(world.u32(directory + 0x20));
    world.write(base + size - 3, b"Mm\0");
    world.write_words(names + 4, &[(size - 3) as u32]);
    let memory = &world.guest.vm.memory;
    assert_eq!(module_export(memory, base, "Mm"), found);
    assert!(module_export(memory, base, "ZzLongestOfAll").is_some());
    assert!(module_export(memory, base, "Aa").is_some());
    for missing in ["M", "MmLongerThanThat", "ZzLongest"] {
        assert_eq!(module_export(memory, base, missing), None, "{missing}");
    }

    // An ordinal past the function table names nothing.
    world.write_words(directory + 0x14, &[1]);
    let memory = &world.guest.vm.memory;
    assert_eq!(module_export(memory, base, "Mm"), None);
    assert!(module_export(memory, base, "Aa").is_some());
}

// spec: WINE-DLL-1
#[test]
fn an_unreadable_module_name_hides_no_later_module() {
    let mut world = World::new();
    let peb = world.u64(world.guest.state.gs_base + 0x60);
    let base = |world: &World, name: &str| module_base(&world.guest.vm.memory, peb, name);
    let expected = base(&world, "USER32.dll").unwrap();
    // The program's own user32.dll comes first in the list.
    let first = modules(&world.guest.vm.memory, peb).next().unwrap();
    assert_ne!(world.u64(first + 0x30), expected);
    for text in [0, u64::MAX - 1] {
        world.write_u64(first + 0x60, text);
        assert_eq!(base(&world, "user32.dll"), Some(expected));
        assert!(base(&world, "ntdll.dll").is_some());
    }
    assert_eq!(base(&world, "missing.dll"), None);
}

// spec: WINE-DLL-2
#[test]
fn a_call_needs_room_on_the_guest_stack() {
    let mut world = World::new();
    let mut caller = world.guest.state.clone();
    for (rsp, abi) in [(8, Abi::Unix), (24, Abi::Windows)] {
        caller.regs[RSP] = rsp;
        let call = GuestCall {
            target: world.returned,
            abi,
            args: vec![1],
        };
        let entered = enter(&mut world.guest, &caller, &call, world.returned);
        assert!(entered.unwrap_err().contains("stack is exhausted"));
    }
}
