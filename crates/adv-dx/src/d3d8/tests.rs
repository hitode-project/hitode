//! Device-level translation of the D3D8 front over a fake Direct3D 9 backing.
//!
//! The fixture creates real D3D8 wrappers in guest memory and a fake backing
//! device whose COM vtable entries are host-side traps. Every trap records the
//! translated D3D9 call, so a test observes exactly what the adapter forwards.
use super::*;
use adv_cpu::JitCpu;
use adv_cpu::backend::Guest;
use adv_machine::{Clock, Resume};
use std::cell::RefCell;
use std::rc::Rc;

/// Fake backing vtable entries; the fixture intercepts them instead of running.
const TRAP_BASE: u32 = 0x00f0_0000;
/// First handle the D3D8 shader and state-block tables allocate.
const HANDLE_BASE: u32 = 0xf000_0000;

#[derive(Clone, Default)]
struct Calls(Log);

type Log = Rc<RefCell<Vec<(&'static str, &'static str, Vec<u32>)>>>;

impl Calls {
    fn methods(&self) -> Vec<&'static str> {
        self.0
            .borrow()
            .iter()
            .map(|(_, method, _)| *method)
            .collect()
    }
    fn args(&self, method: &str) -> Vec<Vec<u32>> {
        self.0
            .borrow()
            .iter()
            .filter(|(_, name, _)| *name == method)
            .map(|(_, _, args)| args.clone())
            .collect()
    }
    fn clear(&self) {
        self.0.borrow_mut().clear();
    }
}

struct Test {
    m: Machine<JitCpu>,
    /// D3D8 device wrapper.
    device: u32,
    /// Fake D3D9 device object the wrapper forwards to.
    inner: u32,
    calls: Calls,
    traps: BTreeMap<u32, (&'static str, &'static str)>,
    traps_used: u32,
    /// Backing method that fails with D3DERR_INVALIDCALL instead of succeeding.
    failing: Option<&'static str>,
    /// Descriptor each fake surface or texture reports from GetDesc.
    descriptions: BTreeMap<u32, [u32; 8]>,
    /// Render-state values the fake device stores for GetRenderState.
    states: BTreeMap<u32, u32>,
    /// Locked-rectangle answer (bits pointer, pitch) per fake resource.
    locks: BTreeMap<u32, (u32, i32)>,
}

fn env(m: &mut Machine<JitCpu>) -> Env<'_> {
    Env {
        context: m.sys.current,
        cpu: &mut m.cpu,
        sys: &mut m.sys,
        ext: &mut m.ext,
        thunk: 0,
    }
}

fn allocator() -> crate::interop::GuestAllocator {
    crate::interop::GuestAllocator {
        allocate: |env, length| {
            let heaps = env.ext.get_mut::<adv_os::Heaps>();
            heaps.alloc(env.cpu, &mut env.sys.vm, heaps.process_heap, length, true)
        },
        free: |env, pointer| {
            let heaps = env.ext.get_mut::<adv_os::Heaps>();
            heaps.free(env.cpu, &mut env.sys.vm, heaps.process_heap, pointer);
        },
    }
}

impl Test {
    fn new() -> Self {
        let cpu = JitCpu::new(adv_machine::layout::PARK_ADDR, false).unwrap();
        let mut m = Machine::new(cpu, Registry::default(), Clock::virtual_time()).unwrap();
        crate::test_support::install(&mut m);
        let mut tables = BTreeMap::new();
        for interface in metadata::INTERFACES {
            let table = m
                .sys
                .vm
                .alloc(&mut m.cpu, interface.methods.len() as u32 * 4, Prot::RW)
                .unwrap();
            tables.insert(interface.kind, table);
        }
        let mut methods = BTreeMap::new();
        for signature in adv_abi::signature::com_signatures()
            .iter()
            .filter(|s| s.module.starts_with("IDirect3D") && s.module.ends_with('9'))
        {
            methods.insert(
                (signature.module, signature.name),
                u32::from(signature.com_slot.unwrap()),
            );
        }
        let com = Com::new(&mut m.sys.objects).unwrap();
        m.ext.insert(State {
            com,
            allocator: allocator(),
            tables,
            wrappers: BTreeMap::new(),
            methods,
            create9: 0,
            devices: BTreeMap::new(),
            surface_formats: BTreeMap::new(),
        });
        let mut test = Self {
            m,
            device: 0,
            inner: 0,
            calls: Calls::default(),
            traps: BTreeMap::new(),
            traps_used: 0,
            failing: None,
            descriptions: BTreeMap::new(),
            states: BTreeMap::new(),
            locks: BTreeMap::new(),
        };
        let inner = test.fake_object("IDirect3DDevice9");
        let device = {
            let mut e = env(&mut test.m);
            wrap(&mut e, Kind::Device, inner, 0, 0, 0).unwrap()
        };
        test.inner = inner;
        test.device = device;
        test
    }

    /// A guest object whose vtable entries the fixture records instead of running.
    fn fake_object(&mut self, interface: &'static str) -> u32 {
        let signatures: Vec<_> = adv_abi::signature::com_signatures()
            .iter()
            .filter(|s| s.module == interface)
            .collect();
        assert!(!signatures.is_empty(), "no COM metadata for {interface}");
        let slots = signatures
            .iter()
            .map(|s| usize::from(s.com_slot.unwrap()) + 1)
            .max()
            .unwrap();
        let table = self
            .m
            .sys
            .vm
            .alloc(&mut self.m.cpu, (slots * 4) as u32, Prot::RW)
            .unwrap();
        for index in 0..slots {
            self.m.cpu.write_u32(table + index as u32 * 4, 0).unwrap();
        }
        for signature in signatures {
            let trap = TRAP_BASE + self.traps_used * 4;
            self.traps_used += 1;
            self.traps.insert(trap, (interface, signature.name));
            self.m
                .cpu
                .write_u32(table + u32::from(signature.com_slot.unwrap()) * 4, trap)
                .unwrap();
        }
        let object = self.m.sys.vm.alloc(&mut self.m.cpu, 4, Prot::RW).unwrap();
        self.m.cpu.write_u32(object, table).unwrap();
        object
    }

    fn allocate(&mut self, length: u32) -> u32 {
        let mut e = env(&mut self.m);
        let allocate = e.ext.get::<State>().allocator.allocate;
        allocate(&mut e, length).unwrap()
    }

    fn write_words(&mut self, words: &[u32]) -> u32 {
        let pointer = self.allocate(words.len() as u32 * 4);
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        self.m.cpu.write(pointer, &bytes).unwrap();
        pointer
    }

    fn read_words(&mut self, pointer: u32, count: usize) -> Vec<u32> {
        (0..count)
            .map(|index| self.m.cpu.read_u32(pointer + index as u32 * 4).unwrap())
            .collect()
    }

    /// A fake backing object that reports `descriptor` from its desc getter.
    fn fake_described(&mut self, interface: &'static str, descriptor: [u32; 8]) -> u32 {
        let object = self.fake_object(interface);
        self.descriptions.insert(object, descriptor);
        object
    }

    fn fake_surface(&mut self, pool: u32, format: u32, width: u32, height: u32) -> u32 {
        self.fake_described(
            "IDirect3DSurface9",
            [format, 1, 0, pool, 0, 0, width, height],
        )
    }

    /// Invoke a D3D8 device method with the wrapper already in the guest slot.
    fn call(&mut self, method: &'static str, mut args: Vec<u32>) -> u32 {
        args.insert(0, self.device);
        let outcome = device::dispatch(&mut env(&mut self.m), self.inner, method, args);
        self.complete(outcome)
    }

    /// Invoke a D3D8 resource method on a wrapper.
    fn resource(&mut self, kind: Kind, method: &'static str, args: Vec<u32>) -> u32 {
        let outcome = resources::dispatch(&mut env(&mut self.m), kind, method, args);
        self.complete(outcome)
    }

    fn write_iid(&mut self, kind: Kind) -> u32 {
        let iid = metadata::INTERFACES
            .iter()
            .find(|interface| interface.kind == kind)
            .unwrap()
            .iid;
        let pointer = self.allocate(16);
        self.m.cpu.write(pointer, &iid).unwrap();
        pointer
    }

    /// Complete the adapter's guest thunk chain by running the backing traps.
    fn complete(&mut self, mut outcome: Outcome) -> u32 {
        loop {
            match outcome {
                Outcome::Return(value) => return value,
                Outcome::Call {
                    target, args, then, ..
                } => {
                    let (interface, method) = *self.traps.get(&target).expect("unknown trap");
                    self.calls
                        .0
                        .borrow_mut()
                        .push((interface, method, args.clone()));
                    let failure = self.failing == Some(method);
                    if !failure {
                        self.answer(interface, method, &args);
                    }
                    let value = if failure { 0x8876_086c } else { 0 };
                    outcome = then(&mut env(&mut self.m), Resume::Returned(value));
                }
                _ => panic!("unexpected outcome"),
            }
        }
    }

    /// Produce backing objects where the translated call returns one.
    fn answer(&mut self, interface: &'static str, method: &'static str, args: &[u32]) {
        if (interface, method) == ("IDirect3DDevice9", "GetDeviceCaps") {
            let zeros = [0u8; 304];
            self.m.cpu.write(args[1], &zeros).unwrap();
            return;
        }
        if (interface, method) == ("IDirect3DDevice9", "GetDepthStencilSurface") {
            let surface = self.fake_object("IDirect3DSurface9");
            self.m.cpu.write_u32(args[1], surface).unwrap();
            return;
        }
        if (interface, method) == ("IDirect3DDevice9", "SetRenderState") {
            self.states.insert(args[1], args[2]);
            return;
        }
        if (interface, method) == ("IDirect3DDevice9", "GetRenderState") {
            let value = self.states.get(&args[1]).copied().unwrap_or(0);
            self.m.cpu.write_u32(args[2], value).unwrap();
            return;
        }
        if method == "LockRect" {
            let (object, output) = match interface {
                "IDirect3DTexture9" => (args[0], args[2]),
                "IDirect3DSurface9" => (args[0], args[1]),
                _ => (0, 0),
            };
            if let Some((bits, pitch)) = self.locks.get(&object).copied() {
                self.m.cpu.write_u32(output, pitch as u32).unwrap();
                self.m.cpu.write_u32(output + 4, bits).unwrap();
            }
            return;
        }
        if interface == "IDirect3DSurface9" && method == "GetDesc" {
            let descriptor = self.descriptions[&args[0]];
            let bytes: Vec<u8> = descriptor
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect();
            self.m.cpu.write(args[1], &bytes).unwrap();
            return;
        }
        if interface == "IDirect3DTexture9" && method == "GetLevelDesc" {
            let descriptor = self.descriptions[&args[0]];
            let bytes: Vec<u8> = descriptor
                .iter()
                .flat_map(|word| word.to_le_bytes())
                .collect();
            self.m.cpu.write(args[2], &bytes).unwrap();
            return;
        }
        if interface == "IDirect3DTexture9" && method == "GetSurfaceLevel" {
            let descriptor = self.descriptions[&args[0]];
            let surface = self.fake_described("IDirect3DSurface9", descriptor);
            self.m.cpu.write_u32(args[2], surface).unwrap();
            return;
        }
        let produced = match (interface, method) {
            ("IDirect3D9", "CreateDevice") => Some(("IDirect3DDevice9", *args.last().unwrap())),
            ("IDirect3DDevice9", "CreateVertexDeclaration") => {
                Some(("IDirect3DVertexDeclaration9", *args.last().unwrap()))
            }
            ("IDirect3DDevice9", "CreateVertexShader") => {
                Some(("IDirect3DVertexShader9", *args.last().unwrap()))
            }
            ("IDirect3DDevice9", "CreatePixelShader") => {
                Some(("IDirect3DPixelShader9", *args.last().unwrap()))
            }
            ("IDirect3DDevice9", "CreateStateBlock" | "EndStateBlock") => {
                Some(("IDirect3DStateBlock9", *args.last().unwrap()))
            }
            ("IDirect3DDevice9", "CreateTexture") => Some(("IDirect3DTexture9", args[7])),
            (
                "IDirect3DDevice9",
                "CreateDepthStencilSurface" | "CreateRenderTarget" | "CreateOffscreenPlainSurface",
            ) => Some(("IDirect3DSurface9", args[args.len() - 2])),
            _ => None,
        };
        if let Some((interface, pointer)) = produced {
            let object = self.fake_object(interface);
            self.m.cpu.write_u32(pointer, object).unwrap();
        }
    }
}

// spec: GFX-D3D8-2
#[test]
fn fvf_handle_switches_to_fixed_function_before_setting_fvf() {
    let mut test = Test::new();
    assert_eq!(test.call("SetVertexShader", vec![0x112]), 0);
    assert_eq!(test.calls.methods(), ["SetVertexShader", "SetFVF"]);
    assert_eq!(test.calls.args("SetVertexShader")[0][1], 0);
    assert_eq!(test.calls.args("SetFVF")[0][1], 0x112);

    let output = test.allocate(4);
    assert_eq!(test.call("GetVertexShader", vec![output]), 0);
    assert_eq!(test.read_words(output, 1), [0x112]);
}

// spec: GFX-D3D8-2
#[test]
fn declaration_only_vertex_shader_keeps_fixed_function_processing() {
    let mut test = Test::new();
    let declaration = test.write_words(&[0x2000_0000, 0x4002_0000, u32::MAX]);
    let output = test.allocate(4);
    test.m.cpu.write_u32(output, u32::MAX).unwrap();
    assert_eq!(
        test.call("CreateVertexShader", vec![declaration, 0, output, 0]),
        0
    );

    let handle = test.read_words(output, 1)[0];
    assert!(handle >= HANDLE_BASE);
    assert_eq!(test.calls.methods(), ["CreateVertexDeclaration"]);

    let data = test.allocate(12);
    let size = test.allocate(4);
    test.m.cpu.write_u32(size, 12).unwrap();
    assert_eq!(
        test.call("GetVertexShaderDeclaration", vec![handle, data, size]),
        0
    );
    assert_eq!(
        test.read_words(data, 3),
        [0x2000_0000, 0x4002_0000, u32::MAX]
    );
}

// spec: GFX-D3D8-2
#[test]
fn programmable_vertex_shader_binds_its_declaration_and_unbinds_when_deleted() {
    let mut test = Test::new();
    let declaration = test.write_words(&[0x2000_0000, 0x4002_0000, u32::MAX]);
    let function = test.write_words(&[
        0xfffe_0101,
        0x1f,
        0x8000_0000,
        0x900f_0000,
        1,
        0xc00f_0000,
        0x90e4_0000,
        0xffff,
    ]);
    let output = test.allocate(4);
    assert_eq!(
        test.call("CreateVertexShader", vec![declaration, function, output, 0]),
        0
    );
    let handle = test.read_words(output, 1)[0];

    test.calls.clear();
    assert_eq!(test.call("SetVertexShader", vec![handle]), 0);
    let bound = test.calls.methods();
    assert_eq!(bound, ["SetVertexDeclaration", "SetVertexShader"]);
    let declaration_backing = test.calls.args("SetVertexDeclaration")[0][1];
    assert_ne!(declaration_backing, 0);

    test.calls.clear();
    assert_eq!(test.call("DeleteVertexShader", vec![handle]), 0);
    // Releasing the backing shader and its declaration precedes the unbind.
    let after_delete = test.calls.methods();
    assert!(after_delete.contains(&"Release"), "{after_delete:?}");
    assert!(
        after_delete.contains(&"SetVertexDeclaration"),
        "{after_delete:?}"
    );
    assert!(
        after_delete.contains(&"SetVertexShader"),
        "{after_delete:?}"
    );

    let output = test.allocate(4);
    assert_eq!(test.call("GetVertexShader", vec![output]), 0);
    assert_eq!(test.read_words(output, 1), [0]);
}

// spec: GFX-D3D8-2
#[test]
fn indices_base_vertex_reaches_indexed_draws() {
    let mut test = Test::new();
    let buffer = {
        let mut e = env(&mut test.m);
        wrap(&mut e, Kind::IndexBuffer, 0x1234, test.device, 0, 0).unwrap()
    };

    assert_eq!(test.call("SetIndices", vec![buffer, 7]), 0);
    assert_eq!(test.calls.args("SetIndices")[0][1], 0x1234);

    test.calls.clear();
    assert_eq!(test.call("DrawIndexedPrimitive", vec![4, 0, 3, 0, 1]), 0);
    // D3D9 adds the base vertex between the primitive type and `minIndex`.
    assert_eq!(
        test.calls.args("DrawIndexedPrimitive")[0][1..],
        [4, 7, 0, 3, 0, 1]
    );
}

// spec: GFX-D3D8-2
#[test]
fn texture_creation_appends_the_d3d9_shared_handle_arguments() {
    let mut test = Test::new();
    let output = test.allocate(4);
    assert_eq!(
        test.call("CreateTexture", vec![16, 8, 1, 0, 21, 1, output]),
        0
    );
    let calls = test.calls.args("CreateTexture");
    let call = &calls[0];
    assert_eq!(call[1..7], [16, 8, 1, 0, 21, 1]);
    // The translated call returns the backing texture out of band; the shared
    // handle slot stays null because D3D8 has no shared-handle argument.
    assert_ne!(test.read_words(call[7], 1)[0], 0);
    assert_eq!(call[8], 0);
    assert_ne!(test.read_words(output, 1)[0], 0);
}

// spec: GFX-D3D8-2
#[test]
fn state_blocks_map_their_kind_and_release_the_backing_object() {
    let mut test = Test::new();
    let output = test.allocate(4);
    assert_eq!(test.call("CreateStateBlock", vec![2, output]), 0);
    assert_eq!(test.calls.args("CreateStateBlock")[0][1], 2);
    let token = test.read_words(output, 1)[0];
    assert!(token >= HANDLE_BASE);

    test.calls.clear();
    assert_eq!(test.call("DeleteStateBlock", vec![token]), 0);
    assert_eq!(test.calls.methods(), ["Release"]);
}

// spec: GFX-D3D8-2
#[test]
fn null_color_target_only_changes_the_depth_surface() {
    let mut test = Test::new();
    assert_eq!(test.call("SetRenderTarget", vec![0, 0]), 0);
    assert_eq!(test.calls.methods(), ["SetDepthStencilSurface"]);
    assert_eq!(test.calls.args("SetDepthStencilSurface")[0][1], 0);
}

// spec: GFX-D3D8-2
#[test]
fn a_rejected_depth_target_reports_the_backing_error() {
    let mut test = Test::new();
    test.failing = Some("SetDepthStencilSurface");
    assert_eq!(test.call("SetRenderTarget", vec![0, 0]), 0x8876_086c);
    // A NULL colour target leaves the current one; only the depth call fails.
    assert_eq!(test.calls.methods(), ["SetDepthStencilSurface"]);
}

// spec: GFX-D3D8-2
#[test]
fn deleting_a_recorded_shader_unbinds_it_inside_the_state_block() {
    let mut test = Test::new();
    let declaration = test.write_words(&[0x2000_0000, 0x4002_0000, u32::MAX]);
    let function = test.write_words(&[
        0xfffe_0101,
        0x1f,
        0x8000_0000,
        0x900f_0000,
        1,
        0xc00f_0000,
        0x90e4_0000,
        0xffff,
    ]);
    let output = test.allocate(4);
    assert_eq!(
        test.call("CreateVertexShader", vec![declaration, function, output, 0]),
        0
    );
    let shader = test.read_words(output, 1)[0];
    assert_eq!(test.call("BeginStateBlock", vec![]), 0);
    assert_eq!(test.call("SetVertexShader", vec![shader]), 0);

    test.calls.clear();
    assert_eq!(test.call("DeleteVertexShader", vec![shader]), 0);
    let after_delete = test.calls.methods();
    assert!(after_delete.contains(&"Release"), "{after_delete:?}");
    assert!(
        after_delete.contains(&"SetVertexShader"),
        "{after_delete:?}"
    );

    let token = test.allocate(4);
    test.m.cpu.write_u32(token, 0).unwrap();
    assert_eq!(test.call("EndStateBlock", vec![token]), 0);
    let block = test.read_words(token, 1)[0];
    test.calls.clear();
    assert_eq!(test.call("ApplyStateBlock", vec![block]), 0);
    assert_eq!(test.calls.methods(), ["Apply"]);
    let current = test.allocate(4);
    assert_eq!(test.call("GetVertexShader", vec![current]), 0);
    assert_eq!(test.read_words(current, 1), [0]);
}

/// Calls that return a backing shader for the programmable vertex fixture.
fn create_programmable_vertex(test: &mut Test) -> u32 {
    let declaration = test.write_words(&[0x2000_0000, 0x4002_0000, u32::MAX]);
    let function = test.write_words(&[
        0xfffe_0101,
        0x1f,
        0x8000_0000,
        0x900f_0000,
        1,
        0xc00f_0000,
        0x90e4_0000,
        0xffff,
    ]);
    let output = test.allocate(4);
    assert_eq!(
        test.call("CreateVertexShader", vec![declaration, function, output, 0]),
        0
    );
    test.read_words(output, 1)[0]
}

// spec: GFX-D3D8-2
#[test]
fn resource_arguments_must_match_the_expected_interface() {
    let mut test = Test::new();
    let texture = {
        let mut e = env(&mut test.m);
        wrap(&mut e, Kind::Texture, 0x55, test.device, 0, 0).unwrap()
    };
    test.calls.clear();
    assert_eq!(test.call("SetIndices", vec![texture, 0]), 0x8876_086c);
    assert!(test.calls.methods().is_empty());
}

// spec: GFX-D3D8-2
#[test]
fn texture_wrap_maps_to_sampler_address_modes() {
    let mut test = Test::new();
    assert_eq!(test.call("SetRenderState", vec![128, 3]), 0);
    let calls = test.calls.args("SetSamplerState");
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0][1..], [0, 1, 1]);
    assert_eq!(calls[1][1..], [0, 2, 1]);
    assert_eq!(calls[2][1..], [0, 3, 3]);

    let output = test.allocate(4);
    assert_eq!(test.call("GetRenderState", vec![128, output]), 0);
    assert_eq!(test.read_words(output, 1), [3]);
}

// spec: GFX-D3D8-2
#[test]
fn edge_antialiasing_maps_to_the_d3d9_line_state() {
    let mut test = Test::new();
    assert_eq!(test.call("SetRenderState", vec![40, 1]), 0);
    assert_eq!(test.calls.methods(), ["SetRenderState"]);
    assert_eq!(test.calls.args("SetRenderState")[0][1..], [176, 1]);
}

// spec: GFX-D3D8-2
#[test]
fn caps_advertise_the_zbias_raster_capability() {
    let mut test = Test::new();
    let output = test.allocate(212);
    assert_eq!(test.call("GetDeviceCaps", vec![output]), 0);
    let caps = test.read_words(output, 53);
    // RasterCaps is the tenth DWORD of D3DCAPS9 (offset 36).
    assert_eq!(caps[9] & 0x0000_4000, 0x0000_4000);
    // The following DWORD is VolumeTextureFilterCaps and keeps its report.
    assert_eq!(caps[18], 0);
    // Caps2 is the fourth DWORD: windowed rendering and managed resources.
    assert_eq!(caps[3] & 0x0008_0000, 0x0008_0000);
    assert_eq!(caps[3] & 0x1000_0000, 0x1000_0000);
}

// spec: GFX-D3D8-2
#[test]
fn unsupported_shader_versions_are_rejected() {
    let mut test = Test::new();
    let declaration = test.write_words(&[0x2000_0000, 0x4002_0000, u32::MAX]);
    // ps_2_0 is outside D3D8's SM1 contract even though the backing may parse it.
    let pixel = test.write_words(&[0xffff_0200, 0xffff]);
    let output = test.allocate(4);
    assert_eq!(
        test.call("CreatePixelShader", vec![pixel, output]),
        0x8876_086c
    );
    assert_eq!(test.read_words(output, 1), [0]);

    let vertex = test.write_words(&[0xfffe_0200, 0xffff]);
    assert_eq!(
        test.call("CreateVertexShader", vec![declaration, vertex, output, 0]),
        0x8876_086c
    );
    assert_eq!(test.read_words(output, 1), [0]);
}

// spec: GFX-D3D8-2
#[test]
fn invalid_vertex_shader_usage_is_rejected() {
    let mut test = Test::new();
    let declaration = test.write_words(&[0x2000_0000, 0x4002_0000, u32::MAX]);
    let function = test.write_words(&[0xfffe_0101, 0xffff]);
    let output = test.allocate(4);
    assert_eq!(
        test.call("CreateVertexShader", vec![declaration, function, output, 1]),
        0x8876_086c
    );
    assert_eq!(test.read_words(output, 1), [0]);
}

// spec: GFX-D3D8-2
#[test]
fn applying_a_block_that_captured_a_deleted_shader_returns_no_handle() {
    let mut test = Test::new();
    let shader = create_programmable_vertex(&mut test);
    assert_eq!(test.call("SetVertexShader", vec![shader]), 0);
    let token = test.allocate(4);
    assert_eq!(test.call("CreateStateBlock", vec![1, token]), 0);
    let block = test.read_words(token, 1)[0];
    assert_eq!(test.call("DeleteVertexShader", vec![shader]), 0);

    assert_eq!(test.call("ApplyStateBlock", vec![block]), 0);
    let output = test.allocate(4);
    assert_eq!(test.call("GetVertexShader", vec![output]), 0);
    assert_eq!(test.read_words(output, 1), [0]);
}

// spec: GFX-D3D8-2
#[test]
fn reset_detaches_state_blocks_and_keeps_their_handles() {
    let mut test = Test::new();
    let token = test.allocate(4);
    assert_eq!(test.call("CreateStateBlock", vec![1, token]), 0);
    let block = test.read_words(token, 1)[0];

    test.calls.clear();
    let parameter = test.allocate(52);
    assert_eq!(test.call("Reset", vec![parameter]), 0);
    let methods = test.calls.methods();
    let release = methods.iter().position(|method| *method == "Release");
    let reset = methods.iter().position(|method| *method == "Reset");
    assert!(release.is_some() && reset.is_some(), "{methods:?}");
    assert!(reset < release, "{methods:?}");
    // The reset restores the D3D8 defaults, including the default FVF.
    assert!(methods.contains(&"SetFVF"), "{methods:?}");
    let current = test.allocate(4);
    assert_eq!(test.call("GetVertexShader", vec![current]), 0);
    assert_eq!(test.read_words(current, 1), [0x002]);

    // The block survives with its shadow and no backing object.
    test.calls.clear();
    assert_eq!(test.call("ApplyStateBlock", vec![block]), 0);
    assert!(
        test.calls.methods().is_empty(),
        "{:?}",
        test.calls.methods()
    );
    test.calls.clear();
    assert_eq!(test.call("DeleteStateBlock", vec![block]), 0);
    assert!(
        test.calls.methods().is_empty(),
        "{:?}",
        test.calls.methods()
    );
}

// spec: GFX-D3D8-2
#[test]
fn backing_reset_failure_keeps_state_blocks_and_recording() {
    let mut test = Test::new();
    let token = test.allocate(4);
    assert_eq!(test.call("CreateStateBlock", vec![1, token]), 0);
    let block = test.read_words(token, 1)[0];
    assert_eq!(test.call("BeginStateBlock", vec![]), 0);
    assert_eq!(test.call("SetRenderState", vec![10, 42]), 0);
    let parameter = test.allocate(52);
    test.calls.clear();
    test.failing = Some("Reset");
    assert_eq!(test.call("Reset", vec![parameter]), INVALID);
    assert_eq!(test.calls.methods(), ["Reset"]);
    test.failing = None;
    assert_eq!(test.call("EndStateBlock", vec![token]), 0);
    test.calls.clear();
    assert_eq!(test.call("ApplyStateBlock", vec![block]), 0);
    assert_eq!(test.calls.methods(), ["Apply"]);
}

// spec: GFX-D3D8-2
#[test]
fn pixel_shaders_use_the_pixel_version_token() {
    let mut test = Test::new();
    let code = test.write_words(&[0xffff_0101, 0xffff]);
    let output = test.allocate(4);
    assert_eq!(test.call("CreatePixelShader", vec![code, output]), 0);
    let handle = test.read_words(output, 1)[0];
    assert!(handle >= HANDLE_BASE);
    let calls = test.calls.args("CreatePixelShader");
    assert_eq!(calls.len(), 1);
    assert_eq!(test.call("SetPixelShader", vec![handle]), 0);

    let current = test.allocate(4);
    assert_eq!(test.call("GetPixelShader", vec![current]), 0);
    assert_eq!(test.read_words(current, 1), [handle]);
}

// spec: GFX-D3D8-2
#[test]
fn pixel_shader_one_zero_is_upgraded_for_the_backing_device() {
    let mut test = Test::new();
    let original = test.write_words(&[0xffff_0100, 0xffff]);
    let output = test.allocate(4);
    assert_eq!(test.call("CreatePixelShader", vec![original, output]), 0);
    let handle = test.read_words(output, 1)[0];

    // The backing device receives version 1.1 while GetFunction stays original.
    let backing = test.calls.args("CreatePixelShader")[0][1];
    assert_eq!(test.read_words(backing, 1), [0xffff_0101]);
    let size = test.allocate(4);
    test.m.cpu.write_u32(size, 0).unwrap();
    assert_eq!(
        test.call("GetPixelShaderFunction", vec![handle, 0, size]),
        0
    );
    assert_eq!(test.read_words(size, 1), [8]);
}

// spec: GFX-D3D8-2
#[test]
fn d3d8_only_render_states_round_trip_locally() {
    let mut test = Test::new();
    assert_eq!(test.call("SetRenderState", vec![10, 0xdead]), 0);
    assert_eq!(test.call("SetRenderState", vec![30, 1]), 0);
    assert!(test.calls.methods().is_empty());

    let output = test.allocate(4);
    assert_eq!(test.call("GetRenderState", vec![10, output]), 0);
    assert_eq!(test.read_words(output, 1), [0xdead]);
    assert_eq!(test.call("GetRenderState", vec![30, output]), 0);
    assert_eq!(test.read_words(output, 1), [1]);
    assert_eq!(test.call("GetRenderState", vec![164, output]), 0);
    assert_eq!(test.read_words(output, 1), [1.0f32.to_bits()]);
}

// spec: GFX-D3D8-2
#[test]
fn device_defaults_set_the_d3d8_point_size_minimum_and_vertex_layout() {
    let mut test = Test::new();
    let outcome = device::device_defaults(&mut env(&mut test.m), test.inner, test.device, |_| {
        Outcome::Return(0)
    });
    assert_eq!(test.complete(outcome), 0);
    let states = test.calls.args("SetRenderState");
    // 155 is D3DRS_POINTSIZE_MIN; 154 is D3DRS_POINTSIZE and must stay untouched.
    assert_eq!(states[0][1..], [155, 0f32.to_bits()]);
    // -0.0 is not 0.0 for the depth bias.
    assert_eq!(states[1][1..], [195, (-0.0f32).to_bits()]);
    assert_eq!(test.calls.args("SetFVF")[0][1..], [0x002]);

    let current = test.allocate(4);
    assert_eq!(test.call("GetVertexShader", vec![current]), 0);
    assert_eq!(test.read_words(current, 1), [0x002]);
}

// spec: GFX-D3D8-2
#[test]
fn create_device_converts_present_parameters_and_seeds_the_depth_format() {
    let mut test = Test::new();
    let backing = test.fake_object("IDirect3D9");
    let factory = {
        let mut e = env(&mut test.m);
        wrap(&mut e, Kind::Factory, backing, 0, 0, 0).unwrap()
    };
    // D3D8 present parameters: width, height, format, count, multisample,
    // swap effect, window, windowed, auto depth, depth format and flags.
    let values = [16, 8, 22, 1, 0, 1, 0x7788, 1, 1, 80, 0, 0, 0];
    let parameters = test.write_words(&values);
    let output = test.allocate(4);
    let args = vec![factory, 0, 1, 0x7788, 0x42, parameters, output];
    let outcome = device::factory(&mut env(&mut test.m), backing, "CreateDevice", args);
    assert_eq!(test.complete(outcome), 0);

    let calls = test.calls.args("CreateDevice");
    assert_eq!(calls.len(), 1);
    // The factory arguments stay, and the converted block plus the returned
    // device slot follow them.
    assert_eq!(calls[0][1..5], [0, 1, 0x7788, 0x42]);
    let temp = calls[0][5];
    assert_eq!(calls[0][6], temp + 56);
    // The normalized block goes back to the guest in the D3D8 layout.
    assert_eq!(test.read_words(parameters, 13), values);

    let device = test.read_words(output, 1)[0];
    assert_ne!(device, 0);
    let state = test.m.ext.get::<State>();
    let device = state.devices.get(&device).unwrap();
    // AutoDepthStencilFormat D3DFMT_D16, so ZBIAS scales with 16 bits.
    assert_eq!(device.auto_depth_format, 80);
    assert_eq!(device.depth_bits, 16);
}

// spec: GFX-SHADER-3
#[test]
fn state_blocks_restore_the_d3d8_only_render_states() {
    let mut test = Test::new();
    assert_eq!(test.call("SetRenderState", vec![10, 0xdead]), 0);
    let token = test.allocate(4);
    assert_eq!(test.call("CreateStateBlock", vec![1, token]), 0);
    let block = test.read_words(token, 1)[0];
    assert_eq!(test.call("SetRenderState", vec![10, 0]), 0);

    assert_eq!(test.call("ApplyStateBlock", vec![block]), 0);
    let output = test.allocate(4);
    assert_eq!(test.call("GetRenderState", vec![10, output]), 0);
    assert_eq!(test.read_words(output, 1), [0xdead]);
    // PIXELSTATE does not capture the D3D8-only states.
    assert_eq!(test.call("SetRenderState", vec![10, 0]), 0);
    assert_eq!(test.call("CreateStateBlock", vec![2, token]), 0);
    let pixel = test.read_words(token, 1)[0];
    assert_eq!(test.call("ApplyStateBlock", vec![pixel]), 0);
    assert_eq!(test.call("GetRenderState", vec![10, output]), 0);
    assert_eq!(test.read_words(output, 1), [0]);
}

// spec: GFX-SHADER-3
#[test]
fn recorded_state_blocks_leave_untouched_wrap_stages_alone() {
    let mut test = Test::new();
    assert_eq!(test.call("SetRenderState", vec![128, 1]), 0);
    assert_eq!(test.call("BeginStateBlock", vec![]), 0);
    // Only stage one is recorded while the block is open.
    assert_eq!(test.call("SetRenderState", vec![129, 2]), 0);
    let token = test.allocate(4);
    assert_eq!(test.call("EndStateBlock", vec![token]), 0);
    let block = test.read_words(token, 1)[0];
    assert_eq!(test.call("SetRenderState", vec![128, 7]), 0);

    assert_eq!(test.call("ApplyStateBlock", vec![block]), 0);
    let output = test.allocate(4);
    assert_eq!(test.call("GetRenderState", vec![128, output]), 0);
    assert_eq!(test.read_words(output, 1), [7]);
    assert_eq!(test.call("GetRenderState", vec![129, output]), 0);
    assert_eq!(test.read_words(output, 1), [2]);
}

// spec: GFX-SHADER-4
#[test]
fn recorded_legacy_state_capture_and_apply_preserve_unrecorded_values() {
    let mut test = Test::new();
    let output = test.allocate(4);
    assert_eq!(test.call("SetRenderState", vec![10, 7]), 0);
    assert_eq!(test.call("SetRenderState", vec![128, 3]), 0);
    assert_eq!(test.call("BeginStateBlock", vec![]), 0);
    assert_eq!(test.call("SetRenderState", vec![10, 42]), 0);
    assert_eq!(test.call("SetRenderState", vec![128, 1]), 0);
    assert_eq!(test.call("GetRenderState", vec![10, output]), 0);
    assert_eq!(test.read_words(output, 1), [7]);
    assert_eq!(test.call("GetRenderState", vec![128, output]), 0);
    assert_eq!(test.read_words(output, 1), [3]);
    let token = test.allocate(4);
    assert_eq!(test.call("EndStateBlock", vec![token]), 0);
    let block = test.read_words(token, 1)[0];
    for capture in [false, true] {
        assert_eq!(test.call("SetRenderState", vec![10, 11]), 0);
        assert_eq!(test.call("SetRenderState", vec![30, 1]), 0);
        if capture {
            assert_eq!(test.call("CaptureStateBlock", vec![block]), 0);
            assert_eq!(test.call("SetRenderState", vec![10, 0]), 0);
        }
        assert_eq!(test.call("SetRenderState", vec![164, 2f32.to_bits()]), 0);
        assert_eq!(test.call("ApplyStateBlock", vec![block]), 0);
        for (state, value) in [
            (10, if capture { 11 } else { 42 }),
            (30, 1),
            (164, 2f32.to_bits()),
        ] {
            assert_eq!(test.call("GetRenderState", vec![state, output]), 0);
            assert_eq!(test.read_words(output, 1), [value]);
        }
    }
}

// spec: GFX-D3D8-2
#[test]
fn releasing_a_surface_forgets_its_format() {
    let mut test = Test::new();
    let inner = test.fake_surface(0, 21, 16, 16);
    let surface = {
        let mut e = env(&mut test.m);
        wrap(&mut e, Kind::Surface, inner, test.device, 0, 0).unwrap()
    };
    test.m
        .ext
        .get_mut::<State>()
        .surface_formats
        .insert(inner, 21);
    let outcome = release(&mut env(&mut test.m), surface, 0);
    assert_eq!(test.complete(outcome), 0);
    assert!(
        !test
            .m
            .ext
            .get::<State>()
            .surface_formats
            .contains_key(&inner)
    );
}

// spec: GFX-D3D8-2
#[test]
fn get_depth_stencil_surface_records_the_automatic_format() {
    let mut test = Test::new();
    if let Some(device) = test.m.ext.get_mut::<State>().devices.get_mut(&test.device) {
        device.set_auto_depth(true, 80);
    }
    let output = test.allocate(4);
    assert_eq!(test.call("GetDepthStencilSurface", vec![output]), 0);
    let surface = test.read_words(output, 1)[0];
    assert_ne!(surface, 0);
    let inner = {
        let e = env(&mut test.m);
        object(&e, surface).unwrap().inner
    };
    assert_eq!(
        test.m
            .ext
            .get::<State>()
            .surface_formats
            .get(&inner)
            .copied(),
        Some(80)
    );
}

// spec: GFX-D3D8-2
#[test]
fn refused_reset_keeps_state_block_backings() {
    let mut test = Test::new();
    let token = test.allocate(4);
    assert_eq!(test.call("CreateStateBlock", vec![1, token]), 0);
    let block = test.read_words(token, 1)[0];

    test.calls.clear();
    // An unreadable present-parameter pointer is refused before the blocks
    // detach, so a retried reset still has them.
    assert_eq!(test.call("Reset", vec![1]), 0x8876_086c);
    assert!(
        test.calls.methods().is_empty(),
        "{:?}",
        test.calls.methods()
    );
    assert_eq!(test.call("DeleteStateBlock", vec![block]), 0);
    assert_eq!(test.calls.methods(), ["Release"]);
}

// spec: GFX-D3D8-2
#[test]
fn shader_constant_ranges_follow_the_caps() {
    let mut test = Test::new();
    let data = test.write_words(&[0; 8]);
    assert_eq!(
        test.call("SetVertexShaderConstant", vec![95, data, 2]),
        0x8876_086c
    );
    assert_eq!(test.call("SetVertexShaderConstant", vec![95, data, 1]), 0);
    assert_eq!(
        test.call("SetPixelShaderConstant", vec![7, data, 2]),
        0x8876_086c
    );
    assert_eq!(
        test.call("SetPixelShaderConstant", vec![8, data, 1]),
        0x8876_086c
    );
    assert_eq!(test.call("SetPixelShaderConstant", vec![7, data, 1]), 0);
}

// spec: GFX-D3D8-2
#[test]
fn surface_descriptor_conversion_writes_the_32_byte_layout() {
    let mut test = Test::new();
    let inner = test.fake_surface(2, 21, 16, 8);
    let surface = {
        let mut e = env(&mut test.m);
        wrap(&mut e, Kind::Surface, inner, test.device, 0, 0).unwrap()
    };
    let output = test.allocate(32);
    assert_eq!(
        test.resource(Kind::Surface, "GetDesc", vec![surface, output]),
        0
    );
    assert_eq!(
        test.read_words(output, 8),
        [21, 1, 0, 2, 16 * 8 * 4, 0, 16, 8]
    );
}

// spec: GFX-D3D8-2
#[test]
fn device_created_surfaces_container_is_the_device() {
    let mut test = Test::new();
    let inner = test.fake_surface(0, 21, 16, 16);
    let surface = {
        let mut e = env(&mut test.m);
        wrap(&mut e, Kind::Surface, inner, test.device, 0, 0).unwrap()
    };
    let iid = test.write_iid(Kind::Device);
    let output = test.allocate(4);
    assert_eq!(
        test.resource(Kind::Surface, "GetContainer", vec![surface, iid, output]),
        0
    );
    assert_eq!(test.read_words(output, 1), [test.device]);
}

// spec: GFX-D3D8-2
#[test]
fn texture_level_children_keep_their_texture_container() {
    let mut test = Test::new();
    let texture_inner = test.fake_described("IDirect3DTexture9", [21, 3, 0, 0, 0, 0, 16, 16]);
    let texture = {
        let mut e = env(&mut test.m);
        wrap(&mut e, Kind::Texture, texture_inner, test.device, 0, 0).unwrap()
    };
    let output = test.allocate(4);
    assert_eq!(
        test.resource(Kind::Texture, "GetSurfaceLevel", vec![texture, 0, output]),
        0
    );
    let surface = test.read_words(output, 1)[0];
    assert_ne!(surface, 0);

    let iid = test.write_iid(Kind::Texture);
    assert_eq!(
        test.resource(Kind::Surface, "GetContainer", vec![surface, iid, output]),
        0
    );
    assert_eq!(test.read_words(output, 1), [texture]);
}

// spec: GFX-D3D8-2
#[test]
fn copy_rects_reads_a_render_target_back_through_get_render_target_data() {
    let mut test = Test::new();
    let source_inner = test.fake_surface(0, 21, 16, 16);
    let destination_inner = test.fake_surface(2, 21, 16, 16);
    let (source, destination) = {
        let mut e = env(&mut test.m);
        (
            wrap(&mut e, Kind::Surface, source_inner, test.device, 0, 0).unwrap(),
            wrap(&mut e, Kind::Surface, destination_inner, test.device, 0, 0).unwrap(),
        )
    };
    assert_eq!(
        test.call("CopyRects", vec![source, 0, 0, destination, 0]),
        0
    );
    let methods = test.calls.methods();
    assert_eq!(
        methods,
        ["GetDesc", "GetDesc", "GetRenderTargetData"],
        "{methods:?}"
    );
    assert_eq!(
        test.calls.args("GetRenderTargetData")[0][1..],
        [source_inner, destination_inner]
    );
}

// spec: GFX-D3D8-2
#[test]
fn managed_copy_row_bytes_use_format_not_aligned_pitch_division() {
    assert_eq!(device::row_bytes(21, 17), Some(68));
    assert_eq!(device::row_bytes(23, 17), Some(34));
    assert_eq!(device::row_bytes(0x3154_5844, 17), Some(40));
    assert_eq!(device::row_bytes(0x3554_5844, 17), Some(80));
    assert_eq!(device::row_bytes(999, 17), None);
}

// spec: GFX-D3D8-2
#[test]
fn copy_rects_uploads_into_a_managed_texture_level_through_its_lock() {
    let mut test = Test::new();
    let texture_inner = test.fake_described("IDirect3DTexture9", [21, 1, 0, 1, 0, 0, 17, 16]);
    let surface_inner = test.fake_described("IDirect3DSurface9", [21, 1, 0, 1, 0, 0, 17, 16]);
    let source_inner = test.fake_described("IDirect3DSurface9", [21, 1, 0, 2, 0, 0, 17, 16]);
    let (destination, source) = {
        let mut e = env(&mut test.m);
        let texture = wrap(&mut e, Kind::Texture, texture_inner, test.device, 0, 0).unwrap();
        (
            // A managed surface is a level of its container texture.
            wrap(
                &mut e,
                Kind::Surface,
                surface_inner,
                test.device,
                texture,
                2,
            )
            .unwrap(),
            wrap(&mut e, Kind::Surface, source_inner, test.device, 0, 0).unwrap(),
        )
    };
    let source_bits = test.allocate(256 * 16);
    let destination_bits = test.allocate(256 * 16);
    let pattern: Vec<u8> = (0..256 * 16).map(|index| (index % 251) as u8).collect();
    test.m.cpu.write(source_bits, &pattern).unwrap();
    test.locks.insert(source_inner, (source_bits, 256));
    test.locks.insert(texture_inner, (destination_bits, 256));
    // The fixture's lock answers report the buffer start, so the source
    // rectangle starts at column 0; its width still differs from the surface
    // width, which is what exercises the row arithmetic.
    let rect = test.write_words(&[0, 1, 8, 5]);
    let point = test.write_words(&[0, 0]);
    assert_eq!(
        test.call("CopyRects", vec![source, rect, 1, destination, point]),
        0
    );
    assert_eq!(
        test.calls.methods(),
        [
            "GetDesc",
            "GetDesc",
            "LockRect",
            "LockRect",
            "UnlockRect",
            "UnlockRect"
        ]
    );
    // The destination lock names the level the wrapper came from, and the
    // source is locked read only.
    let texture_lock = test.calls.args("LockRect")[0].clone();
    assert_eq!(texture_lock[0], texture_inner);
    assert_eq!(texture_lock[1], 2, "level");
    assert_eq!(texture_lock[4], 0, "destination flags");
    let surface_lock = test.calls.args("LockRect")[1].clone();
    assert_eq!(surface_lock[0], source_inner);
    assert_eq!(surface_lock[3], 0x10, "source flags");
    // The lock's pBits starts at the rectangle; eight pixels (32 bytes) move
    // from each row while the host pitch remains 256 bytes.
    let mut destination = vec![0u8; 256 * 16];
    test.m.cpu.read(destination_bits, &mut destination).unwrap();
    for row in 0..4usize {
        assert_eq!(
            &destination[row * 256..row * 256 + 32],
            &pattern[row * 256..row * 256 + 32],
            "row {row}"
        );
        assert!(
            destination[row * 256 + 32..row * 256 + 256]
                .iter()
                .all(|&byte| byte == 0),
            "row {row} past the rectangle"
        );
    }
    // Rows past the rectangle stay untouched.
    assert!(destination[4 * 256..].iter().all(|&byte| byte == 0));
}

// spec: GFX-D3D8-2
#[test]
fn copy_rects_reports_a_failed_managed_lock_and_keeps_no_lock() {
    let mut test = Test::new();
    let texture_inner = test.fake_described("IDirect3DTexture9", [21, 1, 0, 1, 0, 0, 16, 16]);
    let surface_inner = test.fake_described("IDirect3DSurface9", [21, 1, 0, 1, 0, 0, 16, 16]);
    let source_inner = test.fake_described("IDirect3DSurface9", [21, 1, 0, 2, 0, 0, 16, 16]);
    let (destination, source) = {
        let mut e = env(&mut test.m);
        let texture = wrap(&mut e, Kind::Texture, texture_inner, test.device, 0, 0).unwrap();
        (
            wrap(
                &mut e,
                Kind::Surface,
                surface_inner,
                test.device,
                texture,
                0,
            )
            .unwrap(),
            wrap(&mut e, Kind::Surface, source_inner, test.device, 0, 0).unwrap(),
        )
    };
    let source_bits = test.allocate(64);
    let destination_bits = test.allocate(64);
    test.locks.insert(source_inner, (source_bits, 64));
    test.locks.insert(texture_inner, (destination_bits, 64));
    // The destination lock is the first one; nothing follows it.
    test.failing = Some("LockRect");
    assert_eq!(
        test.call("CopyRects", vec![source, 0, 0, destination, 0]),
        0x8876_086c
    );
    assert_eq!(test.calls.methods(), ["GetDesc", "GetDesc", "LockRect"]);
}

// spec: GFX-D3D8-2
#[test]
fn copy_rects_unlocks_both_sides_when_a_row_cannot_be_read() {
    let mut test = Test::new();
    let texture_inner = test.fake_described("IDirect3DTexture9", [21, 1, 0, 1, 0, 0, 16, 16]);
    let surface_inner = test.fake_described("IDirect3DSurface9", [21, 1, 0, 1, 0, 0, 16, 16]);
    let source_inner = test.fake_described("IDirect3DSurface9", [21, 1, 0, 2, 0, 0, 16, 16]);
    let (destination, source) = {
        let mut e = env(&mut test.m);
        let texture = wrap(&mut e, Kind::Texture, texture_inner, test.device, 0, 0).unwrap();
        (
            wrap(
                &mut e,
                Kind::Surface,
                surface_inner,
                test.device,
                texture,
                0,
            )
            .unwrap(),
            wrap(&mut e, Kind::Surface, source_inner, test.device, 0, 0).unwrap(),
        )
    };
    // An unmapped read address fails the row copy after both locks are taken.
    let destination_bits = test.allocate(64);
    test.locks.insert(source_inner, (0xffff_f000, 64));
    test.locks.insert(texture_inner, (destination_bits, 64));
    assert_eq!(
        test.call("CopyRects", vec![source, 0, 0, destination, 0]),
        0x8876_086c
    );
    assert_eq!(
        test.calls.methods(),
        [
            "GetDesc",
            "GetDesc",
            "LockRect",
            "LockRect",
            "UnlockRect",
            "UnlockRect"
        ]
    );
}

// spec: GFX-D3D8-2
#[test]
fn copy_rects_uploads_a_system_memory_surface_into_a_default_one() {
    let mut test = Test::new();
    let source_inner = test.fake_surface(2, 21, 16, 16);
    let destination_inner = test.fake_surface(0, 21, 16, 16);
    let (source, destination) = {
        let mut e = env(&mut test.m);
        (
            wrap(&mut e, Kind::Surface, source_inner, test.device, 0, 0).unwrap(),
            wrap(&mut e, Kind::Surface, destination_inner, test.device, 0, 0).unwrap(),
        )
    };
    let rect = test.write_words(&[2, 1, 10, 5]);
    assert_eq!(
        test.call("CopyRects", vec![source, rect, 1, destination, 0]),
        0
    );
    assert_eq!(
        test.calls.methods(),
        ["GetDesc", "GetDesc", "UpdateSurface"]
    );
    let args = test.calls.args("UpdateSurface")[0].clone();
    assert_eq!((args[1], args[3]), (source_inner, destination_inner));
    assert_eq!(args.len(), 5, "source rect and destination point");
}

// spec: GFX-D3D8-2
#[test]
fn copy_rects_stretches_between_default_surfaces() {
    let mut test = Test::new();
    let source_inner = test.fake_surface(0, 21, 16, 16);
    let destination_inner = test.fake_surface(0, 21, 16, 16);
    let (source, destination) = {
        let mut e = env(&mut test.m);
        (
            wrap(&mut e, Kind::Surface, source_inner, test.device, 0, 0).unwrap(),
            wrap(&mut e, Kind::Surface, destination_inner, test.device, 0, 0).unwrap(),
        )
    };
    let rect = test.write_words(&[2, 1, 10, 5]);
    assert_eq!(
        test.call("CopyRects", vec![source, rect, 1, destination, 0]),
        0
    );
    assert_eq!(test.calls.methods(), ["GetDesc", "GetDesc", "StretchRect"]);
    let args = test.calls.args("StretchRect")[0].clone();
    assert_eq!((args[1], args[3]), (source_inner, destination_inner));
    assert_eq!(args.len(), 6, "source and destination rectangles");
}

// spec: GFX-D3D8-2
#[test]
fn shader_function_rejects_a_buffer_that_is_too_small() {
    let mut test = Test::new();
    let code = test.write_words(&[0xffff_0101, 0xffff]);
    let output = test.allocate(4);
    assert_eq!(test.call("CreatePixelShader", vec![code, output]), 0);
    let handle = test.read_words(output, 1)[0];

    let data = test.allocate(4);
    let size = test.allocate(4);
    test.m.cpu.write_u32(size, 4).unwrap();
    // The retail runtime refuses the short buffer and leaves the size alone.
    assert_eq!(
        test.call("GetPixelShaderFunction", vec![handle, data, size]),
        0x8876_086c
    );
    assert_eq!(test.read_words(size, 1), [4]);
}

// spec: GFX-D3D8-2
#[test]
fn default_pool_textures_gain_render_target_or_dynamic_usage() {
    let mut test = Test::new();
    let output = test.allocate(4);
    // A render-target format keeps the render-target usage, as the reference
    // implementation's CheckDeviceFormat probe decides.
    assert_eq!(
        test.call("CreateTexture", vec![16, 8, 1, 0, 21, 0, output]),
        0
    );
    let calls = test.calls.args("CreateTexture");
    assert_eq!(calls[0][1..7], [16, 8, 1, 1, 21, 0]);

    // A format that cannot be a render target gains the lockable usage.
    test.calls.clear();
    assert_eq!(
        test.call("CreateTexture", vec![16, 8, 1, 0, 26, 0, output]),
        0
    );
    let calls = test.calls.args("CreateTexture");
    assert_eq!(calls[0][1..7], [16, 8, 1, 0x200, 26, 0]);
}

// spec: GFX-D3D8-2
#[test]
fn state_blocks_restore_texture_wrapping() {
    let mut test = Test::new();
    assert_eq!(test.call("SetRenderState", vec![128, 1]), 0);
    let token = test.allocate(4);
    assert_eq!(test.call("CreateStateBlock", vec![1, token]), 0);
    let block = test.read_words(token, 1)[0];
    assert_eq!(test.call("SetRenderState", vec![128, 0]), 0);

    assert_eq!(test.call("ApplyStateBlock", vec![block]), 0);
    let output = test.allocate(4);
    assert_eq!(test.call("GetRenderState", vec![128, output]), 0);
    assert_eq!(test.read_words(output, 1), [1]);

    // Reset clears the wrapping state, including a detached block's shadow.
    let parameter = test.allocate(52);
    assert_eq!(test.call("Reset", vec![parameter]), 0);
    assert_eq!(test.call("GetRenderState", vec![128, output]), 0);
    assert_eq!(test.read_words(output, 1), [0]);
}

// spec: GFX-D3D8-2
#[test]
fn zbias_scales_with_the_bound_depth_precision() {
    let mut test = Test::new();
    assert_eq!(test.call("SetRenderState", vec![47, 1]), 0);
    let calls = test.calls.args("SetRenderState");
    assert_eq!(
        calls.last().unwrap()[1..],
        [195, (-(1.0f32 / 16_777_215.0)).to_bits()]
    );
    let output = test.allocate(4);
    assert_eq!(test.call("GetRenderState", vec![47, output]), 0);
    assert_eq!(test.read_words(output, 1), [1]);

    let depth = test.allocate(4);
    assert_eq!(
        test.call("CreateDepthStencilSurface", vec![16, 16, 80, 0, depth]),
        0
    );
    let depth = test.read_words(depth, 1)[0];
    test.calls.clear();
    test.failing = Some("SetDepthStencilSurface");
    assert_eq!(test.call("SetRenderTarget", vec![0, depth]), INVALID);
    assert_eq!(test.calls.methods(), ["SetDepthStencilSurface"]);
    assert_eq!(test.call("GetRenderState", vec![47, output]), 0);
    assert_eq!(test.read_words(output, 1), [1]);
    test.failing = None;
    assert_eq!(test.call("SetRenderTarget", vec![0, depth]), 0);
    let calls = test.calls.args("SetRenderState");
    assert_eq!(
        calls.last().unwrap()[1..],
        [195, (-(1.0f32 / 65_535.0)).to_bits()]
    );
    assert_eq!(test.call("GetRenderState", vec![47, output]), 0);
    assert_eq!(test.read_words(output, 1), [1]);
    assert_eq!(test.call("SetRenderTarget", vec![0, 0]), 0);
    assert_eq!(test.states[&195], (-(1.0f32 / 16_777_215.0)).to_bits());
    let parameter = test.allocate(52);
    assert_eq!(test.call("Reset", vec![parameter]), 0);
    assert_eq!(test.states[&195], (-0.0f32).to_bits());
    assert_eq!(test.call("GetRenderState", vec![47, output]), 0);
    assert_eq!(test.read_words(output, 1), [0]);
}
