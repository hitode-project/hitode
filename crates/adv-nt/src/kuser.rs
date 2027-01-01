//! KUSER_SHARED_DATA, the read-only page where ntdll.dll reads the system
//! version, the processor features and the clocks.
//!
//! In Wine the server shares the page, wineboot and ntdll.so fill its fixed
//! fields, and the server refreshes its clocks every tick. Here the platform
//! owns it: the processor features are the guest CPU's, and the clocks are
//! refreshed from the machine clock as each system call enters and before
//! each context runs, so a guest that polls the page without a system call
//! still sees time pass.

use adv_cpu::backend::{Guest, MemFault, Prot};
use adv_machine::Env;
use adv_machine::amd64::{MemoryError, Permissions, Placement, RW, Vm64};
use adv_machine::layout::PAGE;

use crate::profile::Windows;
use crate::timezone;

pub const ADDRESS: u32 = 0x7ffe_0000;

const TICK_COUNT_LOW: u32 = 0x000;
const TICK_COUNT_MULTIPLIER: u32 = 0x004;
const INTERRUPT_TIME: u32 = 0x008;
const SYSTEM_TIME: u32 = 0x014;
const TIME_ZONE_BIAS: u32 = 0x020;
const IMAGE_NUMBER_LOW: u32 = 0x02c;
const NT_SYSTEM_ROOT: u32 = 0x030;
const LARGE_PAGE_MINIMUM: u32 = 0x244;
const NT_BUILD_NUMBER: u32 = 0x260;
const NT_PRODUCT_TYPE: u32 = 0x264;
const PRODUCT_TYPE_IS_VALID: u32 = 0x268;
const NATIVE_PROCESSOR_ARCHITECTURE: u32 = 0x26a;
const NT_MAJOR_VERSION: u32 = 0x26c;
const NT_MINOR_VERSION: u32 = 0x270;
const PROCESSOR_FEATURES: u32 = 0x274;
const SUITE_MASK: u32 = 0x2d0;
const NX_SUPPORT_POLICY: u32 = 0x2d5;
const NUMBER_OF_PHYSICAL_PAGES: u32 = 0x2e8;
const QPC_FREQUENCY: u32 = 0x300;
const SYSTEM_CALL: u32 = 0x308;
const TICK_COUNT: u32 = 0x320;
const ACTIVE_PROCESSOR_COUNT: u32 = 0x3c0;
const ACTIVE_GROUP_COUNT: u32 = 0x3c4;

/// Windows 10 22H2, as the PEB reports it.
pub const BUILD_NUMBER: u32 = 19045;
const VER_NT_WORKSTATION: u32 = 1;
const VER_SUITE_SINGLEUSERTS: u32 = 0x100;
const PROCESSOR_ARCHITECTURE_INTEL: u16 = 0;
const PROCESSOR_ARCHITECTURE_AMD64: u16 = 9;
const NX_SUPPORT_POLICY_OPTIN: u8 = 2;
const MACHINE_I386: u16 = 0x014c;
const MACHINE_AMD64: u16 = 0x8664;

/// PF_* indices and the CPUID leaf 1 EDX bits that grant them, as Wine's
/// `init_shared_data_cpuinfo` reads them. `PF_NX_ENABLED` reflects the
/// platform's hardware-enforced DEP (`NX_SUPPORT_POLICY_OPTIN`), matching
/// `SYSTEM_CPU_INFORMATION`.
const PF_COMPARE_EXCHANGE_DOUBLE: u32 = 2;
const PF_MMX_INSTRUCTIONS_AVAILABLE: u32 = 3;
const PF_XMMI_INSTRUCTIONS_AVAILABLE: u32 = 6;
const PF_RDTSC_INSTRUCTION_AVAILABLE: u32 = 8;
const PF_PAE_ENABLED: u32 = 9;
const PF_XMMI64_INSTRUCTIONS_AVAILABLE: u32 = 10;
const PF_NX_ENABLED: u32 = 12;
const PF_FASTFAIL_AVAILABLE: u32 = 23;

/// Maps the page with its fixed fields; `features` is the guest CPU's
/// CPUID leaf 1 EDX.
pub fn map(
    cpu: &mut dyn Guest,
    features: u32,
    physical_pages: u32,
    windows: Windows,
) -> Result<(), MemFault> {
    cpu.map(ADDRESS, PAGE, Prot::READ)?;
    cpu.write(
        ADDRESS,
        &fixed_fields(
            features,
            physical_pages,
            windows,
            PROCESSOR_ARCHITECTURE_INTEL,
        ),
    )
}

fn fixed_fields(features: u32, physical_pages: u32, windows: Windows, arch: u16) -> Vec<u8> {
    let (major, minor, build) = windows.version();
    let mut page = vec![0u8; PAGE as usize];
    let mut put = |offset: u32, bytes: &[u8]| {
        let offset = offset as usize;
        page[offset..offset + bytes.len()].copy_from_slice(bytes);
    };
    put(TICK_COUNT_MULTIPLIER, &(1u32 << 24).to_le_bytes());
    let machine = if arch == PROCESSOR_ARCHITECTURE_AMD64 {
        MACHINE_AMD64
    } else {
        MACHINE_I386
    };
    put(IMAGE_NUMBER_LOW, [machine.to_le_bytes(); 2].as_flattened());
    let root: Vec<u8> = r"C:\windows"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    put(NT_SYSTEM_ROOT, &root);
    put(LARGE_PAGE_MINIMUM, &(2u32 << 20).to_le_bytes());
    // The field was reserved before Windows 10.
    if major >= 10 {
        put(NT_BUILD_NUMBER, &build.to_le_bytes());
    }
    put(NT_PRODUCT_TYPE, &VER_NT_WORKSTATION.to_le_bytes());
    put(PRODUCT_TYPE_IS_VALID, &[1]);
    put(NATIVE_PROCESSOR_ARCHITECTURE, &arch.to_le_bytes());
    put(NT_MAJOR_VERSION, &major.to_le_bytes());
    put(NT_MINOR_VERSION, &minor.to_le_bytes());
    put(SUITE_MASK, &VER_SUITE_SINGLEUSERTS.to_le_bytes());
    put(NX_SUPPORT_POLICY, &[NX_SUPPORT_POLICY_OPTIN]);
    put(NUMBER_OF_PHYSICAL_PAGES, &physical_pages.to_le_bytes());
    if arch == PROCESSOR_ARCHITECTURE_AMD64 {
        // Wine's native thunk selects SYSCALL when SystemCall is zero.
        put(QPC_FREQUENCY, &adv_machine::clock::QPC_FREQ.to_le_bytes());
    } else {
        put(SYSTEM_CALL, &1u32.to_le_bytes());
    }
    put(ACTIVE_PROCESSOR_COUNT, &adv_cpu::PROCESSORS.to_le_bytes());
    put(ACTIVE_GROUP_COUNT, &[1]);

    let has = |bit: u32| u8::from(features & (1 << bit) != 0);
    for (feature, value) in [
        (PF_FASTFAIL_AVAILABLE, 1),
        (PF_COMPARE_EXCHANGE_DOUBLE, 1),
        (PF_NX_ENABLED, 1),
        (PF_RDTSC_INSTRUCTION_AVAILABLE, has(4)),
        (PF_PAE_ENABLED, has(6)),
        (PF_MMX_INSTRUCTIONS_AVAILABLE, has(23)),
        (PF_XMMI_INSTRUCTIONS_AVAILABLE, has(24) & has(25)),
        (PF_XMMI64_INSTRUCTIONS_AVAILABLE, has(26)),
    ] {
        put(PROCESSOR_FEATURES + feature, &[value]);
    }
    page
}

/// When the time zone bias was last read, and its value.
#[derive(Default)]
struct Bias {
    read_at_us: Option<u64>,
    seconds: libc::time_t,
}

pub struct SharedData64 {
    locale: u32,
    bias: Bias,
    backing: std::sync::Arc<adv_cpu::shared_memory::SharedAllocation>,
    last: Option<(u64, u64)>,
}

impl SharedData64 {
    pub fn map(vm: &mut Vm64, locale: u32, time: crate::server::Time) -> Result<Self, MemoryError> {
        let page = fixed_fields(
            adv_cpu::cpu_profile::cpuid_amd64(1, 0)[3],
            crate::system::physical_pages(),
            Windows::default(),
            PROCESSOR_ARCHITECTURE_AMD64,
        );
        let ro = Permissions { write: false, ..RW };
        let base = vm.reserve(
            Placement::Fixed(adv_cpu::GuestVa(ADDRESS.into())),
            PAGE.into(),
        )?;
        let backing = match vm.map_pages_with(base, PAGE.into(), ro, |memory| {
            memory.map_shared_allocation(base.0, PAGE.into(), ro)
        }) {
            Ok(backing) => backing,
            Err(error) => {
                let _ = vm.unmap(base);
                return Err(error);
            }
        };
        backing.store_bytes(0, &page);
        let mut data = Self {
            locale,
            bias: Bias::default(),
            backing,
            last: None,
        };
        data.refresh(vm, time)?;
        Ok(data)
    }

    /// Updates clock fields directly in the host-writable shared backing so
    /// guest read-only permissions stay intact without `mprotect` or TLB churn.
    pub fn refresh(
        &mut self,
        _vm: &mut Vm64,
        time: crate::server::Time,
    ) -> Result<(), MemoryError> {
        if self.last == Some((time.monotonic, time.unix)) {
            return Ok(());
        }
        let now_us = time.monotonic / 10;
        if self
            .bias
            .read_at_us
            .is_none_or(|at| now_us - at > 1_000_000)
        {
            self.bias.seconds = timezone::default_bias(
                Some(self.locale),
                (time.unix / crate::system::TICKS_PER_SECOND) as libc::time_t,
            );
            self.bias.read_at_us = Some(now_us);
        }
        let tick = now_us / 1000;
        let ksys = |value: u64| -> [u8; 12] {
            let b = value.to_le_bytes();
            [
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[4], b[5], b[6], b[7],
            ]
        };
        let mut clocks = [0u8; 36];
        clocks[0..12].copy_from_slice(&ksys(time.monotonic));
        clocks[12..24].copy_from_slice(&ksys(
            time.unix + adv_machine::clock::UNIX_EPOCH_SYSTEM_TIME,
        ));
        clocks[24..36].copy_from_slice(&ksys((self.bias.seconds * 10_000_000) as u64));
        self.backing
            .store_bytes(TICK_COUNT_LOW as usize, &(tick as u32).to_le_bytes());
        self.backing.store_bytes(INTERRUPT_TIME as usize, &clocks);
        self.backing.store_bytes(TICK_COUNT as usize, &ksys(tick));
        self.last = Some((time.monotonic, time.unix));
        Ok(())
    }
}

/// Refreshes the clocks, as the server's `set_user_shared_data_time`: the
/// time zone bias at most once a second, the others every time.
pub fn refresh(env: &mut Env<'_>) {
    let system = env.sys.clock.system_time();
    let now_us = env.sys.clock.now_us();
    let interrupt = now_us * 10;
    let tick_count = now_us / 1000;
    let stale = env
        .ext
        .try_get::<Bias>()
        .is_none_or(|bias| bias.read_at_us.is_none_or(|at| now_us - at > 1_000_000));
    if stale {
        let seconds = timezone::bias_now(env);
        env.ext.insert(Bias {
            read_at_us: Some(now_us),
            seconds,
        });
    }
    let bias = (env.ext.get::<Bias>().seconds * 10_000_000) as u64;
    for (offset, time) in [
        (SYSTEM_TIME, system),
        (INTERRUPT_TIME, interrupt),
        (TIME_ZONE_BIAS, bias),
        (TICK_COUNT, tick_count),
    ] {
        write_time(env.cpu, ADDRESS + offset, time);
    }
    let _ = env
        .cpu
        .write(ADDRESS + TICK_COUNT_LOW, &(tick_count as u32).to_le_bytes());
}

/// KSYSTEM_TIME: the low part between two copies of the high part, written
/// high, low, high so a reader can tell a torn read.
fn write_time(cpu: &mut dyn Guest, address: u32, time: u64) {
    let (low, high) = (time as u32, (time >> 32) as u32);
    let _ = cpu.write(address + 8, &high.to_le_bytes());
    let _ = cpu.write(address, &low.to_le_bytes());
    let _ = cpu.write(address + 4, &high.to_le_bytes());
}

const PROCESSOR_FEATURE_MAX: u32 = 64;

/// NtWow64IsProcessorFeaturePresent(feature)
pub fn is_processor_feature_present(env: &mut Env<'_>, args: &[u32]) -> adv_machine::Outcome {
    let feature = args[0];
    let mut present = [0u8];
    if feature < PROCESSOR_FEATURE_MAX {
        let _ = env
            .cpu
            .read(ADDRESS + PROCESSOR_FEATURES + feature, &mut present);
    }
    adv_machine::Outcome::Return(u32::from(present[0] != 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_cpu::Cpu;
    use adv_machine::{Clock, Machine, Outcome, layout::PARK_ADDR};

    #[test]
    fn shared_data_reports_nx_enabled_matching_optin_dep_policy() {
        let mut machine = Machine::new(
            Cpu::new(PARK_ADDR, true).unwrap(),
            crate::dispatch::Platform,
            Clock::virtual_time(),
        )
        .unwrap();
        let main = machine.spawn("main", PARK_ADDR, &[], 0).unwrap();
        let features = machine.cpu.cpuid_features();
        map(&mut machine.cpu, features, 0x10_0000, Windows::Win10).unwrap();

        let mut policy = [0u8];
        machine
            .cpu
            .read(ADDRESS + NX_SUPPORT_POLICY, &mut policy)
            .unwrap();
        assert_eq!(policy[0], NX_SUPPORT_POLICY_OPTIN);

        let mut nx = [0u8];
        machine
            .cpu
            .read(ADDRESS + PROCESSOR_FEATURES + PF_NX_ENABLED, &mut nx)
            .unwrap();
        assert_eq!(nx[0], 1);

        machine
            .visit_context(Some(main), |env| {
                assert!(matches!(
                    is_processor_feature_present(env, &[PF_NX_ENABLED]),
                    Outcome::Return(1)
                ));
            })
            .unwrap();
    }

    // spec: WINE-SES-5
    #[test]
    fn shared_data_time_zone_bias_follows_regional_locale() {
        for (lcid, expected_minutes) in [(0x0411, -540i64), (0x0804, -480), (0x0404, -480)] {
            let mut machine = Machine::new(
                Cpu::new(PARK_ADDR, true).unwrap(),
                crate::dispatch::Platform,
                Clock::virtual_time(),
            )
            .unwrap();
            let main = machine.spawn("main", PARK_ADDR, &[], 0).unwrap();
            map(&mut machine.cpu, 0, 0x10_0000, Windows::Win10).unwrap();
            machine.ext.insert(crate::nls::Locale(lcid));

            machine
                .visit_context(Some(main), |env| {
                    refresh(env);
                })
                .unwrap();

            let mut raw = [0u8; 12];
            machine
                .cpu
                .read(ADDRESS + TIME_ZONE_BIAS, &mut raw)
                .unwrap();
            let low = u32::from_le_bytes(raw[0..4].try_into().unwrap());
            let high1 = u32::from_le_bytes(raw[4..8].try_into().unwrap());
            let high2 = u32::from_le_bytes(raw[8..12].try_into().unwrap());
            assert_eq!(high1, high2);
            let bias_100ns = ((u64::from(high1) << 32) | u64::from(low)) as i64;
            assert_eq!(bias_100ns, expected_minutes * 60 * 10_000_000);
        }
    }

    // spec: WINE-SES-5
    #[test]
    fn shared_data64_refreshes_without_bumping_mapping_generation_or_allowing_guest_writes() {
        let mut vm = Vm64::new(adv_cpu::amd64::SparseMemory::new(64));
        let t0 = crate::server::Time {
            monotonic: 12_345_000,
            unix: 1_700_000_000 * crate::system::TICKS_PER_SECOND,
        };
        let mut data = SharedData64::map(&mut vm, 0x0804, t0).unwrap();
        let generation = vm.memory.mapping_generation();

        // Guest writes must still fault with PermissionDenied.
        assert!(matches!(
            vm.memory.write(u64::from(ADDRESS), &[1, 2, 3, 4]),
            Err(MemoryError::PermissionDenied { .. })
        ));

        let t1 = crate::server::Time {
            monotonic: 98_765_000,
            unix: 1_700_000_005 * crate::system::TICKS_PER_SECOND,
        };
        data.refresh(&mut vm, t1).unwrap();
        assert_eq!(vm.memory.mapping_generation(), generation);

        let mut interrupt = [0u8; 12];
        vm.memory
            .read(u64::from(ADDRESS + INTERRUPT_TIME), &mut interrupt)
            .unwrap();
        assert_eq!(
            u64::from_le_bytes(interrupt[0..8].try_into().unwrap()),
            t1.monotonic
        );
        assert_eq!(&interrupt[4..8], &interrupt[8..12]);

        let mut system = [0u8; 12];
        vm.memory
            .read(u64::from(ADDRESS + SYSTEM_TIME), &mut system)
            .unwrap();
        assert_eq!(
            u64::from_le_bytes(system[0..8].try_into().unwrap()),
            t1.unix + adv_machine::clock::UNIX_EPOCH_SYSTEM_TIME
        );
        assert_eq!(&system[4..8], &system[8..12]);

        let mut tick = [0u8; 12];
        vm.memory
            .read(u64::from(ADDRESS + TICK_COUNT), &mut tick)
            .unwrap();
        assert_eq!(
            u64::from_le_bytes(tick[0..8].try_into().unwrap()),
            t1.monotonic / 10_000
        );
        assert_eq!(&tick[4..8], &tick[8..12]);
    }
}
