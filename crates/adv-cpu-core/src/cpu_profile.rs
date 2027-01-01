//! Stable virtual processor identity. Never expose host features to guest code:
//! doing so would make instruction selection depend on host capabilities.

/// Identity of the emulated processor, shared by instruction and OS queries.
#[derive(Clone, Copy, Debug)]
pub struct ProcessorIdentity {
    pub vendor: &'static str,
    pub signature: u32,
    pub name: &'static str,
}
impl ProcessorIdentity {
    pub const fn family(self) -> u32 {
        let base = (self.signature >> 8) & 15;
        base + if base == 15 {
            (self.signature >> 20) & 255
        } else {
            0
        }
    }
    pub const fn model(self) -> u32 {
        let base_family = (self.signature >> 8) & 15;
        ((self.signature >> 4) & 15)
            | if base_family == 6 || base_family == 15 {
                (self.signature >> 12) & 240
            } else {
                0
            }
    }
    pub const fn stepping(self) -> u32 {
        self.signature & 15
    }
}
pub const PROCESSOR_IDENTITY: ProcessorIdentity = ProcessorIdentity {
    vendor: "GenuineIntel",
    signature: 0x0000_0690,
    name: "ADV virtual x86 processor",
};

/// Logical processors in the guest's single processor group.
pub const PROCESSORS: u32 = 8;
pub const PROCESSOR_MASK: u32 = (1 << PROCESSORS) - 1;

/// Guest-visible flat segment selectors and descriptor-table identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentState {
    /// x86 encoding order: ES, CS, SS, DS, FS, GS.
    pub selectors: [u16; 6],
    pub gdt_base: u32,
    pub gdt_limit: u16,
    /// Guest-owned table identity, never a host kernel address. Exception
    /// delivery stays with the execution owner's existing exception pipeline.
    pub idt_base: u32,
    pub idt_limit: u16,
    /// The flat process has no local descriptor table unless its owner installs one.
    pub ldt_selector: u16,
}
impl Default for SegmentState {
    fn default() -> Self {
        Self {
            selectors: [16, 8, 16, 16, 24, 0],
            gdt_base: 0,
            gdt_limit: 0,
            idt_base: 0,
            idt_limit: 0,
            ldt_selector: 0,
        }
    }
}

impl SegmentState {
    /// Writes the WoW64 flat GDT at `addr` and an empty IDT after it, and
    /// selects them.
    pub fn wow64(memory: &mut crate::Memory, addr: u32) -> Result<Self, String> {
        use crate::backend::SegmentSetup;
        memory.pages(addr, 4096)?;
        memory.committed(addr, 4096)?;
        let mut gdt = [0u8; 128];
        // The selectors and their loadability match current WoW64. 0x30
        // names the 64-bit user code segment there, readable from 32-bit code.
        for (selector, code, dpl) in [
            (0x23u16, true, 3),
            (0x2b, false, 3),
            (0x30, true, 3),
            (0x53, false, 3),
        ] {
            let offset = usize::from(selector >> 3) * 8;
            gdt[offset..offset + 8].copy_from_slice(&descriptor(0, code, dpl).to_le_bytes());
        }
        memory.write(addr, &gdt)?;
        let idt_base = addr + SegmentSetup::IDT_OFFSET;
        memory.write(idt_base, &[0; SegmentSetup::IDT_LIMIT as usize + 1])?;
        Ok(Self {
            selectors: [0x2b, 0x23, 0x2b, 0x2b, 0x53, 0x2b],
            gdt_base: addr,
            gdt_limit: 127,
            idt_base,
            idt_limit: SegmentSetup::IDT_LIMIT,
            ldt_selector: 0,
        })
    }

    /// Points the FS descriptor, if there is a GDT, at `base`.
    pub fn set_fs_base(&self, memory: &mut crate::Memory, base: u32) -> Result<(), String> {
        if self.gdt_limit != 0 {
            let offset = u32::from(self.selectors[4] >> 3) * 8;
            let addr = self
                .gdt_base
                .checked_add(offset)
                .ok_or("GDT address overflow")?;
            memory.write(addr, &descriptor(base, false, 3).to_le_bytes())?;
        }
        Ok(())
    }
}

/// A flat 4 GiB code or data descriptor at `base` with privilege `dpl`.
fn descriptor(base: u32, code: bool, dpl: u64) -> u64 {
    let base = u64::from(base);
    0xffff
        | ((base & 0xffff) << 16)
        | (((base >> 16) & 0xff) << 32)
        | (((if code { 0x9b } else { 0x93 }) | (dpl << 5)) << 40)
        | (0xcf << 48)
        | ((base >> 24) << 56)
}

/// Whether a bit scan searches from the top. TZCNT and LZCNT are
/// REP-prefixed BSF and BSR, which a processor without BMI1 and LZCNT, as
/// this one reports itself, runs as BSF and BSR.
pub fn reverse_scan(mnemonic: iced_x86::Mnemonic) -> bool {
    use iced_x86::Mnemonic as M;
    match mnemonic {
        M::Bsf | M::Tzcnt => false,
        M::Bsr | M::Lzcnt => true,
        _ => unreachable!("{mnemonic:?} is not a bit scan"),
    }
}

/// CPUID result in architectural EAX, EBX, ECX, EDX order.
/// Whether the Windows x86 user profile's IDT gate for `vector` admits CPL3:
/// breakpoint, overflow, fast fail, assertion, debug service and system
/// call. Any other `INT n` faults #GP at the instruction, which Windows
/// reports as an access violation; `INT 1` is not a single step.
pub const fn user_interrupt_gate(vector: u8) -> bool {
    matches!(vector, 0x03 | 0x04 | 0x29 | 0x2c | 0x2d | 0x2e)
}

pub fn cpuid(leaf: u32, _subleaf: u32) -> [u32; 4] {
    let vendor = PROCESSOR_IDENTITY.vendor.as_bytes();
    match leaf {
        0 => [
            1,
            u32::from_le_bytes(vendor[0..4].try_into().unwrap()),
            u32::from_le_bytes(vendor[8..12].try_into().unwrap()),
            u32::from_le_bytes(vendor[4..8].try_into().unwrap()),
        ],
        // Family 6; user-mode x87, CMOV, MMX, FXSAVE, SSE and SSE2.
        // TSC uses the owner's reference clock, never the host CPU counter.
        // HTT describes the package's logical processor count, not SMT.
        // No AVX/XSAVE or RDTSCP claim.
        1 => [
            PROCESSOR_IDENTITY.signature,
            PROCESSORS << 16,
            0,
            (1 << 0)
                | (1 << 4)
                | (1 << 15)
                | (1 << 23)
                | (1 << 24)
                | (1 << 25)
                | (1 << 26)
                | (1 << 28),
        ],
        0x8000_0000 => [0x8000_0000, 0, 0, 0],
        _ => [0; 4],
    }
}

/// CPUID result for the AMD64 scalar interpreter, in EAX, EBX,
/// ECX, EDX order. Reported features match implemented paths only: one logical
/// processor, FPU, TSC, CX8, CMOV, MMX, FXSR, SSE, SSE2, SSSE3, SSE4.1, SSE4.2,
/// POPCNT, LZCNT, BMI1, NX and long mode. AVX, XSAVE, SYSCALL and RDTSCP stay
/// clear because those paths are absent or incomplete. SSE3 stays clear: only
/// horizontal add/sub forms exist so far.
pub fn cpuid_amd64(leaf: u32, subleaf: u32) -> [u32; 4] {
    let vendor = PROCESSOR_IDENTITY.vendor.as_bytes();
    match leaf {
        0 => [
            7,
            u32::from_le_bytes(vendor[0..4].try_into().unwrap()),
            u32::from_le_bytes(vendor[8..12].try_into().unwrap()),
            u32::from_le_bytes(vendor[4..8].try_into().unwrap()),
        ],
        1 => [
            PROCESSOR_IDENTITY.signature,
            1 << 16,
            // ECX: SSSE3, SSE4.1, SSE4.2, POPCNT
            (1 << 9) | (1 << 19) | (1 << 20) | (1 << 23),
            // EDX: FPU, TSC, CX8, CMOV, MMX, FXSR, SSE, SSE2
            (1 << 0)
                | (1 << 4)
                | (1 << 8)
                | (1 << 15)
                | (1 << 23)
                | (1 << 24)
                | (1 << 25)
                | (1 << 26),
        ],
        // EBX: BMI1, FDP_EXCPTN_ONLY and deprecated FPU CS/DS selectors.
        7 if subleaf == 0 => [0, (1 << 3) | (1 << 6) | (1 << 13), 0, 0],
        0x8000_0000 => [0x8000_0001, 0, 0, 0],
        // ECX: LZCNT (ABM); EDX: NX, LM
        0x8000_0001 => [0, 0, 1 << 5, (1 << 20) | (1 << 29)],
        _ => [0; 4],
    }
}
