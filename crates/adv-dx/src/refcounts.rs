//! Vtable AddRef/Release stay in guest code above zero. CAS loops preserve
//! concurrent x86 semantics; the original handler owns zero/overflow edges.
//!
//! Each stub has a 32-bit stdcall form, installed here, and a Microsoft x64
//! form, which [`win64`] hands to a 64-bit process. The x64 forms take `this`
//! in RCX, find the counter address at `[rcx+8]`
//! ([`adv_abi::com::InterfaceLayout::Win64`]) and return with a plain `ret`.
//! They change only RAX, RDX and R8, so the host still finds `this` in RCX.
//! [`binding64`] places them in a front's 64-bit vtables.
use adv_abi::{GuestCode, Registry, com::InterfaceLayout};

/// Where the x64 audio stubs find the machine-private word that marks a thread
/// as using audio, as an offset from the GS base. The last pointer of the
/// two-page TEB lies past every Windows field, like `fs:[0xffc]` on x86. A null
/// pointer there sends the call to the host.
pub const TEB64_AUDIO_GUEST: u32 = 0x1ff8;

struct Stubs {
    add_ref: &'static GuestCode,
    release: &'static GuestCode,
}

static X86: Stubs = Stubs {
    add_ref: &ADDREF,
    release: &RELEASE,
};
static X86_AUDIO: Stubs = Stubs {
    add_ref: &AUDIO_ADDREF,
    release: &AUDIO_RELEASE,
};
static X64: Stubs = Stubs {
    add_ref: &ADDREF64,
    release: &RELEASE64,
};
static X64_AUDIO: Stubs = Stubs {
    add_ref: &AUDIO_ADDREF64,
    release: &AUDIO_RELEASE64,
};

impl Stubs {
    /// The stub for the method `name`, if it counts references.
    fn get(&self, name: &str) -> Option<&'static GuestCode> {
        if name.ends_with("::AddRef") {
            Some(self.add_ref)
        } else if name.ends_with("::Release") {
            Some(self.release)
        } else {
            None
        }
    }
}

/// Whether reference calls into `module` count as audio work.
fn audio(module: &str) -> bool {
    matches!(module, "dsound.dll" | "quartz.dll")
}

pub(crate) fn install(registry: &mut Registry, module: &str) {
    let stubs = if audio(module) { &X86_AUDIO } else { &X86 };
    let methods: Vec<_> = registry
        .registered()
        .filter(|(m, ..)| *m == module)
        .filter_map(|(_, name, _)| Some((name.to_owned(), stubs.get(name)?)))
        .collect();
    for (name, stub) in methods {
        registry.set_guest(module, &name, stub);
    }
}

/// How the 64-bit vtables of a front count references in guest code.
#[derive(Clone, Copy, Debug)]
pub struct Binding64 {
    /// Where the stubs expect an interface's counter address.
    pub layout: InterfaceLayout,
    /// The code for the vtable slots of `AddRef` and `Release`.
    pub slots: [(u16, &'static GuestCode); 2],
}

impl Binding64 {
    const fn new(stubs: &'static Stubs) -> Self {
        Self {
            layout: InterfaceLayout::Win64,
            // IUnknown opens every vtable.
            slots: [(1, stubs.add_ref), (2, stubs.release)],
        }
    }
}

static BINDING64: Binding64 = Binding64::new(&X64);
static AUDIO_BINDING64: Binding64 = Binding64::new(&X64_AUDIO);

/// The binding for a front whose interfaces have a counter, which [`install`]
/// gives the 32-bit stubs. The others keep the host's methods.
pub fn binding64(module: &str) -> Option<&'static Binding64> {
    match module {
        "d3d9.dll" | "ddraw.dll" => Some(&BINDING64),
        module if audio(module) => Some(&AUDIO_BINDING64),
        _ => None,
    }
}

/// The x64 stub for the COM method `name` of `module`, if it counts references.
/// It serves any front, since it sends a call on an interface without a counter
/// to the host. [`binding64`] says which fronts gain from it.
pub fn win64(module: &str, name: &str) -> Option<&'static GuestCode> {
    if audio(module) { &X64_AUDIO } else { &X64 }.get(name)
}

// .intel_syntax noprefix
// .code32
//  mov edx,[esp+4]
//  mov edx,[edx+4]
//  test edx,edx
//  jz host
// again:
//  mov eax,[edx]
//  test eax,eax
//  jz host
//  cmp eax,[edx+4]
//  jae host
//  lea ecx,[eax+1]
//  lock cmpxchg [edx],ecx
//  jne again
//  mov eax,ecx
//  ret 4
// host:
//  .byte 0xe9
//  .long 0
//
static ADDREF: GuestCode = GuestCode {
    code: &[
        0x8b, 0x54, 0x24, 0x4, 0x8b, 0x52, 0x4, 0x85, 0xd2, 0x74, 0x19, 0x8b, 0x2, 0x85, 0xc0,
        0x74, 0x13, 0x3b, 0x42, 0x4, 0x73, 0xe, 0x8d, 0x48, 0x1, 0xf0, 0xf, 0xb1, 0xa, 0x75, 0xec,
        0x89, 0xc8, 0xc2, 0x4, 0x0, 0xe9, 0x0, 0x0, 0x0, 0x0,
    ],
    host: &[37],
    links: &[],
};

// .intel_syntax noprefix
// .code32
//  mov edx,[esp+4]
//  mov edx,[edx+4]
//  test edx,edx
//  jz host
// again:
//  mov eax,[edx]
//  cmp eax,1
//  jbe host
//  lea ecx,[eax-1]
//  lock cmpxchg [edx],ecx
//  jne again
//  mov eax,ecx
//  ret 4
// host:
//  .byte 0xe9
//  .long 0
//
static RELEASE: GuestCode = GuestCode {
    code: &[
        0x8b, 0x54, 0x24, 0x4, 0x8b, 0x52, 0x4, 0x85, 0xd2, 0x74, 0x15, 0x8b, 0x2, 0x83, 0xf8, 0x1,
        0x76, 0xe, 0x8d, 0x48, 0xff, 0xf0, 0xf, 0xb1, 0xa, 0x75, 0xf0, 0x89, 0xc8, 0xc2, 0x4, 0x0,
        0xe9, 0x0, 0x0, 0x0, 0x0,
    ],
    host: &[33],
    links: &[],
};

// Audio refs mark the thread through the machine-private TEB pointer.
static AUDIO_ADDREF: GuestCode = GuestCode {
    code: &[
        0x64, 0x8b, 0x15, 0xfc, 0xf, 0x0, 0x0, 0x85, 0xd2, 0x74, 0x2a, 0xc7, 0x2, 0x1, 0x0, 0x0,
        0x0, 0x8b, 0x54, 0x24, 0x4, 0x8b, 0x52, 0x4, 0x85, 0xd2, 0x74, 0x19, 0x8b, 0x2, 0x85, 0xc0,
        0x74, 0x13, 0x3b, 0x42, 0x4, 0x73, 0xe, 0x8d, 0x48, 0x1, 0xf0, 0xf, 0xb1, 0xa, 0x75, 0xec,
        0x89, 0xc8, 0xc2, 0x4, 0x0, 0xe9, 0x0, 0x0, 0x0, 0x0,
    ],
    host: &[54],
    links: &[],
};

// Audio refs mark the thread through the machine-private TEB pointer.
static AUDIO_RELEASE: GuestCode = GuestCode {
    code: &[
        0x64, 0x8b, 0x15, 0xfc, 0xf, 0x0, 0x0, 0x85, 0xd2, 0x74, 0x26, 0xc7, 0x2, 0x1, 0x0, 0x0,
        0x0, 0x8b, 0x54, 0x24, 0x4, 0x8b, 0x52, 0x4, 0x85, 0xd2, 0x74, 0x15, 0x8b, 0x2, 0x83, 0xf8,
        0x1, 0x76, 0xe, 0x8d, 0x48, 0xff, 0xf0, 0xf, 0xb1, 0xa, 0x75, 0xf0, 0x89, 0xc8, 0xc2, 0x4,
        0x0, 0xe9, 0x0, 0x0, 0x0, 0x0,
    ],
    host: &[50],
    links: &[],
};

// .intel_syntax noprefix
// .code64
//  mov rdx,[rcx+8]
//  test rdx,rdx
//  jz host
// again:
//  mov eax,[rdx]
//  test eax,eax
//  jz host
//  cmp eax,[rdx+4]
//  jae host
//  lea r8d,[rax+1]
//  lock cmpxchg [rdx],r8d
//  jne again
//  mov eax,r8d
//  ret
// host:
//  .byte 0xe9
//  .long 0
//
static ADDREF64: GuestCode = GuestCode {
    code: &[
        0x48, 0x8b, 0x51, 0x8, 0x48, 0x85, 0xd2, 0x74, 0x1a, 0x8b, 0x2, 0x85, 0xc0, 0x74, 0x14,
        0x3b, 0x42, 0x4, 0x73, 0xf, 0x44, 0x8d, 0x40, 0x1, 0xf0, 0x44, 0xf, 0xb1, 0x2, 0x75, 0xea,
        0x44, 0x89, 0xc0, 0xc3, 0xe9, 0x0, 0x0, 0x0, 0x0,
    ],
    host: &[36],
    links: &[],
};

// .intel_syntax noprefix
// .code64
//  mov rdx,[rcx+8]
//  test rdx,rdx
//  jz host
// again:
//  mov eax,[rdx]
//  cmp eax,1
//  jbe host
//  lea r8d,[rax-1]
//  lock cmpxchg [rdx],r8d
//  jne again
//  mov eax,r8d
//  ret
// host:
//  .byte 0xe9
//  .long 0
//
static RELEASE64: GuestCode = GuestCode {
    code: &[
        0x48, 0x8b, 0x51, 0x8, 0x48, 0x85, 0xd2, 0x74, 0x16, 0x8b, 0x2, 0x83, 0xf8, 0x1, 0x76, 0xf,
        0x44, 0x8d, 0x40, 0xff, 0xf0, 0x44, 0xf, 0xb1, 0x2, 0x75, 0xee, 0x44, 0x89, 0xc0, 0xc3,
        0xe9, 0x0, 0x0, 0x0, 0x0,
    ],
    host: &[32],
    links: &[],
};

const SLOT: [u8; 4] = TEB64_AUDIO_GUEST.to_le_bytes();

// The audio forms first mark the thread, then continue as above:
//  mov rdx,gs:[TEB64_AUDIO_GUEST]
//  test rdx,rdx
//  jz host
//  mov dword ptr [rdx],1
static AUDIO_ADDREF64: GuestCode = GuestCode {
    code: &[
        0x65, 0x48, 0x8b, 0x14, 0x25, SLOT[0], SLOT[1], SLOT[2], SLOT[3], 0x48, 0x85, 0xd2, 0x74,
        0x29, 0xc7, 0x2, 0x1, 0x0, 0x0, 0x0, 0x48, 0x8b, 0x51, 0x8, 0x48, 0x85, 0xd2, 0x74, 0x1a,
        0x8b, 0x2, 0x85, 0xc0, 0x74, 0x14, 0x3b, 0x42, 0x4, 0x73, 0xf, 0x44, 0x8d, 0x40, 0x1, 0xf0,
        0x44, 0xf, 0xb1, 0x2, 0x75, 0xea, 0x44, 0x89, 0xc0, 0xc3, 0xe9, 0x0, 0x0, 0x0, 0x0,
    ],
    host: &[56],
    links: &[],
};

static AUDIO_RELEASE64: GuestCode = GuestCode {
    code: &[
        0x65, 0x48, 0x8b, 0x14, 0x25, SLOT[0], SLOT[1], SLOT[2], SLOT[3], 0x48, 0x85, 0xd2, 0x74,
        0x25, 0xc7, 0x2, 0x1, 0x0, 0x0, 0x0, 0x48, 0x8b, 0x51, 0x8, 0x48, 0x85, 0xd2, 0x74, 0x16,
        0x8b, 0x2, 0x83, 0xf8, 0x1, 0x76, 0xf, 0x44, 0x8d, 0x40, 0xff, 0xf0, 0x44, 0xf, 0xb1, 0x2,
        0x75, 0xee, 0x44, 0x89, 0xc0, 0xc3, 0xe9, 0x0, 0x0, 0x0, 0x0,
    ],
    host: &[52],
    links: &[],
};

#[cfg(test)]
mod tests;
