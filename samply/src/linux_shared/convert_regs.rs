use framehop::aarch64::{PtrAuthMask, UnwindRegsAarch64};
use framehop::loongarch64::UnwindRegsLoongArch64;
use framehop::x86_64::UnwindRegsX86_64;
use linux_perf_data::linux_perf_event_reader;
use linux_perf_event_reader::constants::{
    PERF_REG_ARM64_LR, PERF_REG_ARM64_PC, PERF_REG_ARM64_SP, PERF_REG_ARM64_X29, PERF_REG_X86_BP,
    PERF_REG_X86_IP, PERF_REG_X86_SP,
};
use linux_perf_event_reader::Regs;

// Not yet provided by linux-perf-event-reader.
// From arch/loongarch/include/uapi/asm/perf_regs.h: index 0 is the pc, followed by r1 to r31.
const PERF_REG_LOONGARCH_PC: u64 = 0;
const PERF_REG_LOONGARCH_RA: u64 = 1;
const PERF_REG_LOONGARCH_SP: u64 = 3;
const PERF_REG_LOONGARCH_FP: u64 = 22;

pub trait ConvertRegs {
    type UnwindRegs;
    fn convert_regs(regs: &Regs, max_known_code_address: u64) -> (u64, u64, Self::UnwindRegs);

    #[allow(unused)]
    fn regs_mask() -> u64;
}

pub struct ConvertRegsX86_64;
impl ConvertRegs for ConvertRegsX86_64 {
    type UnwindRegs = UnwindRegsX86_64;
    fn convert_regs(regs: &Regs, _max_known_code_address: u64) -> (u64, u64, UnwindRegsX86_64) {
        let ip = regs.get(PERF_REG_X86_IP).unwrap();
        let sp = regs.get(PERF_REG_X86_SP).unwrap();
        let bp = regs.get(PERF_REG_X86_BP).unwrap();
        let regs = UnwindRegsX86_64::new(ip, sp, bp);
        (ip, sp, regs)
    }

    fn regs_mask() -> u64 {
        (1 << PERF_REG_X86_IP) | (1 << PERF_REG_X86_SP) | (1 << PERF_REG_X86_BP)
    }
}

pub struct ConvertRegsAarch64;
impl ConvertRegs for ConvertRegsAarch64 {
    type UnwindRegs = UnwindRegsAarch64;
    fn convert_regs(regs: &Regs, max_known_code_address: u64) -> (u64, u64, UnwindRegsAarch64) {
        let ip = regs.get(PERF_REG_ARM64_PC).unwrap();
        let lr = regs.get(PERF_REG_ARM64_LR).unwrap();
        let sp = regs.get(PERF_REG_ARM64_SP).unwrap();
        let fp = regs.get(PERF_REG_ARM64_X29).unwrap();
        // perf doesn't record the pointer authentication mask. Estimate the VA
        // width from the sampled PC, SP and known code mappings. LR itself
        // can be signed, as can the return addresses restored from the stack.
        let mask = aarch64_ptr_auth_mask(max_known_code_address.max(ip).max(sp));
        let regs = UnwindRegsAarch64::new_with_ptr_auth_mask(mask, lr, sp, fp);
        (ip, sp, regs)
    }

    fn regs_mask() -> u64 {
        (1 << PERF_REG_ARM64_PC)
            | (1 << PERF_REG_ARM64_LR)
            | (1 << PERF_REG_ARM64_SP)
            | (1 << PERF_REG_ARM64_X29)
    }
}

fn aarch64_ptr_auth_mask(max_address: u64) -> PtrAuthMask {
    // Round up to a VA width supported by Linux (arch/arm64/Kconfig).
    // If even the smallest address space is barely used, the sample may
    // have only low addresses and be missing mappings. Don't guess then.
    let bits = u64::BITS - max_address.leading_zeros();
    if bits < 36 {
        return PtrAuthMask::new_no_strip();
    }
    let width = [36, 39, 42, 47, 48, 52]
        .into_iter()
        .find(|&width| width >= bits)
        .unwrap_or(u64::BITS);
    PtrAuthMask(u64::MAX >> (u64::BITS - width))
}

pub struct ConvertRegsLoongArch64;
impl ConvertRegs for ConvertRegsLoongArch64 {
    type UnwindRegs = UnwindRegsLoongArch64;
    fn convert_regs(
        regs: &Regs,
        _max_known_code_address: u64,
    ) -> (u64, u64, UnwindRegsLoongArch64) {
        let ip = regs.get(PERF_REG_LOONGARCH_PC).unwrap();
        let ra = regs.get(PERF_REG_LOONGARCH_RA).unwrap();
        let sp = regs.get(PERF_REG_LOONGARCH_SP).unwrap();
        let fp = regs.get(PERF_REG_LOONGARCH_FP).unwrap();
        let regs = UnwindRegsLoongArch64::new(ra, sp, fp);
        (ip, sp, regs)
    }

    fn regs_mask() -> u64 {
        (1 << PERF_REG_LOONGARCH_PC)
            | (1 << PERF_REG_LOONGARCH_RA)
            | (1 << PERF_REG_LOONGARCH_SP)
            | (1 << PERF_REG_LOONGARCH_FP)
    }
}

#[test]
fn aarch64_strips_pointer_auth_from_sampled_and_saved_return_addresses() {
    use byteorder::LittleEndian;
    use framehop::aarch64::{CacheAarch64, UnwinderAarch64};
    use linux_perf_event_reader::{RawData, RawDataU64};

    let sp = 0x0000_ffff_ffff_0000u64;
    let pc = 0x0000_ed79_e0b2_e304;
    let lr = 0x0000_ca97_0cbe_0874;
    let saved_lr = 0x0000_ed79_e0ab_305c;
    // perf delivers x29, x30, sp and pc in register order.
    let bytes = [sp, lr | 0x0004_0000_0000_0000, sp, pc]
        .map(u64::to_le_bytes)
        .concat();
    let raw = RawDataU64::from_raw_data::<LittleEndian>(RawData::Single(&bytes));
    let regs = Regs::new(ConvertRegsAarch64::regs_mask(), raw);
    let (_, _, regs) = ConvertRegsAarch64::convert_regs(&regs, 0);
    assert_eq!(regs.lr(), lr);

    let unwinder = UnwinderAarch64::<Vec<u8>>::default();
    let mut cache: CacheAarch64 = Default::default();
    let mut read_stack = |addr| match addr {
        a if a == sp => Ok(0),
        a if a == sp + 8 => Ok(saved_lr | 0x0033_0000_0000_0000),
        _ => Err(()),
    };
    let mut frames = unwinder.iter_frames(pc, regs, &mut cache, &mut read_stack);
    assert_eq!(frames.next().unwrap().unwrap().address(), pc);
    assert_eq!(frames.next().unwrap().unwrap().address(), saved_lr);
}

#[test]
fn aarch64_ptr_auth_mask_preserves_address_bits() {
    assert_eq!(aarch64_ptr_auth_mask(0), PtrAuthMask::new_no_strip());
    assert_eq!(aarch64_ptr_auth_mask(0x400000), PtrAuthMask::new_no_strip());
    for width in [36, 39, 42, 47, 48, 52] {
        let mask = aarch64_ptr_auth_mask(1 << (width - 1));
        assert_eq!(mask.strip_ptr_auth(u64::MAX), (1 << width) - 1);
    }
    // A code mapping above the 48-bit range requires 52-bit addresses.
    let mask = aarch64_ptr_auth_mask(1 << 48);
    assert_eq!(
        mask.strip_ptr_auth(0x005a_0000_0000_1234),
        0x000a_0000_0000_1234
    );
}

#[test]
fn aarch64_preserves_high_caller_in_inherited_mapping_without_unwind_info() {
    use super::processes::Processes;
    use crate::shared::lib_mappings::LibMappingInfo;
    use byteorder::LittleEndian;
    use framehop::aarch64::ArchAarch64;
    use fxprof_processed_profile::{LibraryInfo, Profile, ReferenceTimestamp, SamplingInterval};
    use linux_perf_event_reader::{RawData, RawDataU64};

    let mut profile = Profile::new(
        "",
        ReferenceTimestamp::from_millis_since_unix_epoch(0.0),
        SamplingInterval::from_millis(1),
    );
    let lib = profile.add_lib(LibraryInfo {
        name: "lib.so".into(),
        debug_name: "lib.so".into(),
        path: "/lib.so".into(),
        debug_path: "/lib.so".into(),
        debug_id: Default::default(),
        code_id: None,
        arch: None,
    });
    let mut processes = Processes::<ArchAarch64>::new(false, false, false);
    let parent = processes.get_by_pid(1, &mut profile);
    // An imported mapping whose file isn't available locally has no framehop module.
    parent.add_regular_lib_mapping(
        0,
        0xed79_e0ab_0000,
        0xed79_e0ac_0000,
        0,
        LibMappingInfo::new_lib(lib),
    );
    parent.add_regular_lib_mapping(1, 0x400000, 0x401000, 0, LibMappingInfo::new_lib(lib));
    let fork = parent.clone_fork_data();
    let child = processes.get_by_pid(2, &mut profile);
    child.adopt_fork_data_from_parent(fork);

    let caller = 0xed79_e0ab_305c;
    let bytes = [0u64, caller, 0x7fff_ffff_0000, 0x5555_5555_0024]
        .map(u64::to_le_bytes)
        .concat();
    let raw = RawDataU64::from_raw_data::<LittleEndian>(RawData::Single(&bytes));
    let regs = Regs::new(ConvertRegsAarch64::regs_mask(), raw);
    let (_, _, regs) = ConvertRegsAarch64::convert_regs(&regs, child.max_known_code_address);
    assert_eq!(regs.lr(), caller);
}
