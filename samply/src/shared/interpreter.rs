//! Support for frames of an interpreter that a JIT describes in its jitdump file.
//!
//! A SAMPLY_JIT_INTERPRETER record says where the interpreter's machine code is,
//! and where an interpreter frame stores the key of the code it runs (JSC: the
//! CodeBlock*) and the current bytecode offset. SAMPLY_JIT_INTERPRETED_CODE
//! records describe the code for each key.
//!
//! While sampling, every interpreter frame gets an extra frame at a synthetic
//! address which encodes the key and the bytecode offset. Each interpreted code
//! record maps a synthetic address range to a range of relative addresses in the
//! jitdump library, so these frames are symbolicated like JIT code.

/// `SAMPLY_JIT_INTERPRETER`, "SJin" in little endian.
///
/// ```text
/// struct SamplyJitInterpreterRecord {
///   /// The interpreter's machine code. Frames whose instruction pointer or return
///   /// address is in [code_start, code_end) are interpreter frames.
///   code_start: u64,
///   code_end: u64,
///   /// Where the frame stores the key of the interpreted code, relative to the
///   /// frame pointer, and its size in bytes (4 or 8).
///   key_offset_from_fp: i32,
///   key_size: u32,
///   /// Where the frame stores the bytecode offset, which the interpreter updates
///   /// before it calls out.
///   pc_offset_from_fp: i32,
///   pc_size: u32,
///   /// The DWARF register number which holds the bytecode offset in the innermost
///   /// frame, or -1.
///   leaf_pc_register: i32,
///   reserved: u32,
/// }
/// ```
pub const SAMPLY_JIT_INTERPRETER: u32 = u32::from_le_bytes(*b"SJin");

/// `SAMPLY_JIT_INTERPRETED_CODE`, "SJic" in little endian.
///
/// ```text
/// struct SamplyJitInterpretedCodeRecord {
///   /// The value that interpreter frames running this code store as their key.
///   key: u64,
///   /// The size of the bytecode in bytes.
///   code_size: u64,
///   /// NUL-terminated UTF-8, classified like a JIT_CODE_LOAD name.
///   name: char[],
///   /// Followed by the body of a SAMPLY_JIT_CODE_DEBUG_INFO record whose code
///   /// offsets are bytecode offsets.
/// }
/// ```
pub const SAMPLY_JIT_INTERPRETED_CODE: u32 = u32::from_le_bytes(*b"SJic");

/// `SAMPLY_JIT_INTERPRETED_CODE_FREE`, "SJif" in little endian. Contains a u64
/// key. Interpreter frames with this key after this record's timestamp no
/// longer run the code of the earlier SAMPLY_JIT_INTERPRETED_CODE record.
pub const SAMPLY_JIT_INTERPRETED_CODE_FREE: u32 = u32::from_le_bytes(*b"SJif");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterpreterInfo {
    pub code_start: u64,
    pub code_end: u64,
    pub key_offset_from_fp: i32,
    pub key_size: u32,
    pub pc_offset_from_fp: i32,
    pub pc_size: u32,
    pub leaf_pc_register: Option<u16>,
}

impl InterpreterInfo {
    pub fn parse(read_u32: impl Fn(&[u8]) -> u32, body: &[u8]) -> Option<Self> {
        let u32_at = |offset: usize| body.get(offset..offset + 4).map(&read_u32);
        let u64_at = |offset: usize| {
            let low = u64::from(u32_at(offset)?);
            let high = u64::from(u32_at(offset + 4)?);
            Some(low | (high << 32))
        };
        let leaf_pc_register = u32_at(32)? as i32;
        Some(Self {
            code_start: u64_at(0)?,
            code_end: u64_at(8)?,
            key_offset_from_fp: u32_at(16)? as i32,
            key_size: u32_at(20)?,
            pc_offset_from_fp: u32_at(24)? as i32,
            pc_size: u32_at(28)?,
            leaf_pc_register: u16::try_from(leaf_pc_register).ok(),
        })
    }

    /// Only the macOS sampler walks interpreter frames.
    #[cfg(any(target_os = "macos", test))]
    pub fn contains(&self, address: u64) -> bool {
        self.code_start <= address && address < self.code_end
    }
}

/// Synthetic addresses have bit 63 set, which user space addresses never have.
const SYNTHETIC_ADDRESS_TAG: u64 = 1 << 63;
/// The number of low bits that hold the bytecode offset. Larger offsets are clamped.
const PC_BITS: u32 = 20;
/// Keys are pointers to 16-byte aligned objects, so the low 4 bits carry no information.
const KEY_ALIGNMENT_BITS: u32 = 4;

fn key_base(key: u64) -> u64 {
    SYNTHETIC_ADDRESS_TAG | (((key >> KEY_ALIGNMENT_BITS) << PC_BITS) & !SYNTHETIC_ADDRESS_TAG)
}

/// The synthetic address for a frame running the code with this key at this bytecode offset.
/// Only the macOS sampler walks interpreter frames.
#[cfg(any(target_os = "macos", test))]
pub fn interpreted_frame_address(key: u64, pc: u64) -> u64 {
    key_base(key) | pc.min((1 << PC_BITS) - 1)
}

/// The synthetic address range for the code with this key.
pub fn interpreted_code_range(key: u64, code_size: u64) -> (u64, u64) {
    let start = key_base(key);
    (start, start + code_size.clamp(1, 1 << PC_BITS))
}

pub fn is_interpreted_frame_address(address: u64) -> bool {
    address & SYNTHETIC_ADDRESS_TAG != 0
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn synthetic_addresses_stay_in_their_range() {
        let key = 0x1_2345_6780;
        let (start, end) = interpreted_code_range(key, 300);
        assert!(is_interpreted_frame_address(start));
        assert_eq!(interpreted_frame_address(key, 0), start);
        assert_eq!(interpreted_frame_address(key, 299), end - 1);
        // The next key's range starts after this one ends.
        let (next_start, _) = interpreted_code_range(key + 16, 300);
        assert!(next_start >= end);
    }

    #[test]
    fn parse_record_body() {
        let mut body = Vec::new();
        body.extend_from_slice(&0x1000u64.to_le_bytes());
        body.extend_from_slice(&0x2000u64.to_le_bytes());
        for v in [16i32, 8, 36, 4, 4, 0] {
            body.extend_from_slice(&v.to_le_bytes());
        }
        let info =
            InterpreterInfo::parse(|b| u32::from_le_bytes(b.try_into().unwrap()), &body).unwrap();
        assert_eq!(info.code_start, 0x1000);
        assert_eq!(info.pc_offset_from_fp, 36);
        assert_eq!(info.leaf_pc_register, Some(4));
        assert!(info.contains(0x1fff) && !info.contains(0x2000));
    }
}
