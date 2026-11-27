use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::Mutex;

use byteorder::{BigEndian, ByteOrder, LittleEndian};
use debugid::DebugId;
use linux_perf_data::jitdump::{
    JitCodeDebugInfoRecord, JitCodeLoadRecord, JitDumpReader, JitDumpRecord, JitDumpRecordHeader,
    JitDumpRecordType,
};
use linux_perf_data::linux_perf_event_reader::RawData;
use linux_perf_data::Endianness;
use yoke::Yoke;
use yoke_derive::Yokeable;

use crate::error::Error;
use crate::generation::SymbolMapGeneration;
use crate::shared::{
    FileContents, FileContentsCursor, FileContentsWrapper, FrameDebugInfo, FramesLookupResult,
    LookupAddress, SymbolInfo,
};
use crate::symbol_map::{GetInnerSymbolMap, SymbolMap, SymbolMapTrait};
use crate::symbol_map_string_interner::SymbolMapStringHandle;
use crate::{FileTypes, SourceFilePath, SourceFilePathHandle, SyncAddressInfo};
use crate::{FunctionNameHandle, SymbolMapStringInterner, SymbolNameHandle};

pub fn is_jitdump_file<T: FileContents>(file_contents: &FileContentsWrapper<T>) -> bool {
    const MAGIC_BYTES_BE: &[u8] = b"JiTD";
    const MAGIC_BYTES_LE: &[u8] = b"DTiJ";
    matches!(
        file_contents.read_bytes_at(0, 4),
        Ok(MAGIC_BYTES_BE | MAGIC_BYTES_LE)
    )
}

/// This makes up an ID which looks like an ELF build ID, composed of
/// information from the jitdump file header.
pub fn debug_id_and_code_id_for_jitdump(
    pid: u32,
    timestamp: u64,
    elf_machine_arch: u32,
) -> (DebugId, [u8; 20]) {
    let mut code_id_bytes = [0; 20];
    code_id_bytes[0..4].copy_from_slice(b"JITD");
    code_id_bytes[4..8].copy_from_slice(&pid.to_le_bytes());
    code_id_bytes[8..16].copy_from_slice(&timestamp.to_le_bytes());
    code_id_bytes[16..20].copy_from_slice(&elf_machine_arch.to_le_bytes());
    let debug_id = DebugId::from_guid_age(&code_id_bytes[..16], 0).unwrap();
    (debug_id, code_id_bytes)
}

const JS_PREFIXES_WITH_SPACE_SEPARATED_FILENAME_AT_THE_END: &[&str] = &[
    // JSC categories.
    "JSC-Baseline: ",
    "JSC-DFG: ",
    "JSC-FTL: ",
    "JSC-WasmOMG: ",
    "JSC-WasmBBQ: ",
    // V8 prefixes: https://source.chromium.org/chromium/chromium/src/+/main:v8/src/objects/code-kind.cc;l=21;drc=52e0bed2a5bce0ccc0894c03bdd7a6e13e6aff50
    "JS:~",
    "Script:~",
    "JS:^",
    "JS:+'",
    "JS:+",
    "JS:o+",
    "JS:*'",
    "JS:*",
    "JS:o*",
    "JS:?",
];

const JS_PREFIXES_WITH_PARENTHESIZED_FILENAME_AT_THE_END: &[&str] =
    &["Interpreter: ", "Baseline: ", "Ion: ", "Wasm: "];

const JS_PREFIXES_WITHOUT_FILENAME: &[&str] = &["py::"];

struct JsFileInfo<'a> {
    filename: &'a str,
    start_line: Option<u32>,
    start_col: Option<u32>,
}

impl<'a> JsFileInfo<'a> {
    pub fn file_only(filename: &'a str) -> Self {
        Self {
            filename,
            start_line: None,
            start_col: None,
        }
    }
    pub fn file_and_line(filename: &'a str, line: u32) -> Self {
        Self {
            filename,
            start_line: Some(line),
            start_col: None,
        }
    }
    pub fn file_and_line_and_col(filename: &'a str, line: u32, col: u32) -> Self {
        Self {
            filename,
            start_line: Some(line),
            start_col: Some(col),
        }
    }
}

fn split_colon_separated_number_from_end(s: &str) -> Option<(&str, u32)> {
    let (rest, suffix) = s.rsplit_once(':')?;
    let num = suffix.parse::<u32>().ok()?;
    Some((rest, num))
}

/// Split "filename.js:4:5" into ("filename.js", 4, 5)
fn extract_file_info(file: &str) -> JsFileInfo<'_> {
    let Some((rest, last_num)) = split_colon_separated_number_from_end(file) else {
        return JsFileInfo::file_only(file);
    };
    match split_colon_separated_number_from_end(rest) {
        Some((rest, second_last_num)) => {
            JsFileInfo::file_and_line_and_col(rest, second_last_num, last_num)
        }
        None => JsFileInfo::file_and_line(rest, last_num),
    }
}

fn parse_js_jit_function_name(raw_name: &str) -> Option<(&str, Option<&str>)> {
    for prefix in JS_PREFIXES_WITH_SPACE_SEPARATED_FILENAME_AT_THE_END {
        let Some(rest) = raw_name.strip_prefix(prefix) else {
            continue;
        };
        if let Some((name, filename)) = rest.rsplit_once(' ') {
            return Some((name, Some(filename)));
        }
        return Some((rest, None));
    }
    for prefix in JS_PREFIXES_WITH_PARENTHESIZED_FILENAME_AT_THE_END {
        let Some(rest) = raw_name.strip_prefix(prefix) else {
            continue;
        };
        if let Some(without_trailing_paren) = rest.strip_suffix(')') {
            if let Some((name, filename)) = without_trailing_paren.rsplit_once(" (") {
                return Some((name, Some(filename)));
            }
        }
        return Some((rest, None));
    }
    for prefix in JS_PREFIXES_WITHOUT_FILENAME {
        let Some(rest) = raw_name.strip_prefix(prefix) else {
            continue;
        };
        return Some((rest, None));
    }
    None
}

/// `SAMPLY_JIT_CODE_DEBUG_INFO`, "SJdi" in little endian. Maps the code of the
/// next JIT_CODE_LOAD record to source positions, including inlined functions.
///
/// ```text
/// struct SamplyJitCodeDebugInfoRecord {
///   code_addr: u64,
///   code_offset_count: u64,
///   source_position_count: u64,
///   string_count: u64,
///   /// The size of each source position, at least 32 bytes.
///   source_position_size: u64,
///   code_offsets: CodeOffset[code_offset_count],
///   source_positions: SourcePosition[source_position_count],
///   /// NUL-terminated UTF-8.
///   strings: char[][string_count],
/// }
/// ```
///
/// Consumers ignore any fields after the ones they know, so new fields can be
/// appended to the source positions without a new record type.
const SAMPLY_JIT_CODE_DEBUG_INFO: JitDumpRecordType =
    JitDumpRecordType(u32::from_le_bytes(*b"SJdi"));

/// Set in `SourcePosition::flags` if the function is a script function, for
/// example a JS function.
const SOURCE_POSITION_FLAG_IS_SCRIPT: u32 = 1;

/// `SAMPLY_JIT_SOURCE`, "SJsr" in little endian. Embeds the contents of a source
/// file, or of a fragment of one, so that the profiler can show the source of
/// JIT functions without access to the original files.
///
/// ```text
/// struct SamplyJitSourceRecord {
///   /// The 1-based line and column at which `content` starts within the file.
///   /// A record for a whole file uses 1 and 1.
///   start_line: u32,
///   start_column: u32,
///   /// The size of `content` in bytes.
///   content_size: u64,
///   /// NUL-terminated UTF-8. The same string that SAMPLY_JIT_CODE_DEBUG_INFO
///   /// records use as the file of a source position.
///   path: char[],
///   /// UTF-8, not NUL-terminated.
///   content: u8[content_size],
/// }
/// ```
///
/// Several records with the same path are fragments of the same file, for
/// example the inline scripts of an HTML document. Records may appear anywhere
/// in the file, and duplicate fragments are ignored.
const SAMPLY_JIT_SOURCE: JitDumpRecordType = JitDumpRecordType(u32::from_le_bytes(*b"SJsr"));

/// `SAMPLY_JIT_INTERPRETED_CODE`, "SJic" in little endian. Describes code that
/// an interpreter runs. It takes up `code_size` bytes in the relative address
/// space, in sequence with the JIT_CODE_LOAD records, and its debug info maps
/// bytecode offsets to source positions.
///
/// ```text
/// struct SamplyJitInterpretedCodeRecord {
///   key: u64,
///   code_size: u64,
///   name: char[],  // NUL-terminated
///   // Followed by the body of a SAMPLY_JIT_CODE_DEBUG_INFO record.
/// }
/// ```
const SAMPLY_JIT_INTERPRETED_CODE: JitDumpRecordType =
    JitDumpRecordType(u32::from_le_bytes(*b"SJic"));

/// `SAMPLY_JIT_CATEGORY`, "SJca" in little endian. Declares the profiler
/// category for the JIT functions after it whose name starts with a prefix.
/// samply's jitdump reader documents the full layout. Symbolication only needs
/// the flags and the prefix:
///
/// ```text
/// struct SamplyJitCategoryRecord {
///   /// Bit 0: the rest of the name after the prefix is the name of a JS function.
///   flags: u32,
///   /// NUL-terminated UTF-8.
///   name_prefix: char[],
///   ...
/// }
/// ```
const SAMPLY_JIT_CATEGORY: JitDumpRecordType = JitDumpRecordType(u32::from_le_bytes(*b"SJca"));
const SAMPLY_JIT_CATEGORY_FLAG_IS_JS: u32 = 1;

/// Reads the name prefix and the is_js flag of a SAMPLY_JIT_CATEGORY record.
fn read_category_record_prefix(endian: Endianness, data: &[u8]) -> Option<(Vec<u8>, bool)> {
    let flags_bytes: [u8; 4] = data.get(..4)?.try_into().ok()?;
    let flags = match endian {
        Endianness::LittleEndian => u32::from_le_bytes(flags_bytes),
        Endianness::BigEndian => u32::from_be_bytes(flags_bytes),
    };
    let rest = &data[4..];
    let prefix = &rest[..rest.iter().position(|b| *b == 0)?];
    Some((prefix.to_vec(), flags & SAMPLY_JIT_CATEGORY_FLAG_IS_JS != 0))
}

/// What a SAMPLY_JIT_CATEGORY declaration says about the name of a JIT function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclaredJitCategory {
    /// No declared prefix matches the name, so the built-in prefixes apply.
    Undeclared,
    /// The name starts with a prefix that was declared as JS. The rest of the
    /// name is the JS function name.
    Js { prefix_len: usize },
    /// The name starts with a prefix that was declared as not JS.
    NotJs,
}

impl DeclaredJitCategory {
    /// Picks the longest of the (name prefix, is_js) declarations that `name`
    /// starts with.
    fn for_name(declared_prefixes: &[(Vec<u8>, bool)], name: &[u8]) -> Self {
        declared_prefixes
            .iter()
            .filter(|(prefix, _)| name.starts_with(prefix))
            .max_by_key(|(prefix, _)| prefix.len())
            .map_or(Self::Undeclared, |(prefix, is_js)| {
                if *is_js {
                    Self::Js {
                        prefix_len: prefix.len(),
                    }
                } else {
                    Self::NotJs
                }
            })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct JitDumpSourceRecordRef {
    pub record_offset: u64,
    pub record_len: u32,
}

struct SamplyJitSourceRecord<'a> {
    start_line: u32,
    start_column: u32,
    path: RawData<'a>,
    content: RawData<'a>,
}

impl<'a> SamplyJitSourceRecord<'a> {
    fn parse(endian: Endianness, data: RawData<'a>) -> Result<Self, std::io::Error> {
        match endian {
            Endianness::LittleEndian => Self::parse_impl::<LittleEndian>(data),
            Endianness::BigEndian => Self::parse_impl::<BigEndian>(data),
        }
    }

    fn parse_impl<O: ByteOrder>(data: RawData<'a>) -> Result<Self, std::io::Error> {
        let mut cur = data;
        let start_line = cur.read_u32::<O>()?;
        let start_column = cur.read_u32::<O>()?;
        let content_size = usize::try_from(cur.read_u64::<O>()?)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let path = cur.read_string().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Couldn't find NUL byte for the path in SAMPLY_JIT_SOURCE record",
            )
        })?;
        let content = cur.split_off_prefix(content_size)?;
        Ok(Self {
            start_line,
            start_column,
            path,
            content,
        })
    }
}

/// Reads the path of a SAMPLY_JIT_SOURCE record, without the content.
fn read_source_record_path(endian: Endianness, data: &[u8]) -> Option<Vec<u8>> {
    let record = SamplyJitSourceRecord::parse(endian, RawData::Single(data)).ok()?;
    Some(record.path.as_slice().into_owned())
}

/// The most padding [`assemble_source_fragments`] adds in total. Fragments
/// that would need more are skipped, so that a fragment claiming to start at a
/// huge line or column can't make us allocate gigabytes of whitespace.
const MAX_SOURCE_FRAGMENT_PADDING: u64 = 16 * 1024 * 1024;

/// Places source fragments at their start positions. Gaps become newlines and
/// spaces, so that line and column numbers within the fragments stay valid.
fn assemble_source_fragments(mut fragments: Vec<(u32, u32, String)>) -> String {
    fragments.sort_by_key(|(line, column, _)| (*line, *column));
    fragments.dedup();
    let mut result = String::new();
    let mut padding_budget = MAX_SOURCE_FRAGMENT_PADDING;
    // u64, so that counting the lines of a fragment that starts near u32::MAX
    // can't overflow.
    let (mut line, mut column) = (1u64, 1u64);
    for (start_line, start_column, content) in fragments {
        let start_line = u64::from(start_line.max(1));
        let start_column = u64::from(start_column.max(1));
        if (start_line, start_column) < (line, column) {
            // Overlaps the previous fragment.
            continue;
        }
        let (newlines, spaces) = if start_line > line {
            (start_line - line, start_column - 1)
        } else {
            (0, start_column - column)
        };
        let Some(remaining_budget) = padding_budget.checked_sub(newlines + spaces) else {
            continue;
        };
        padding_budget = remaining_budget;
        result.extend(std::iter::repeat('\n').take(newlines as usize));
        result.extend(std::iter::repeat(' ').take(spaces as usize));
        (line, column) = (start_line, start_column);
        for c in content.chars() {
            if c == '\n' {
                line += 1;
                column = 1;
            } else {
                column += 1;
            }
        }
        result.push_str(&content);
    }
    result
}

#[derive(Debug)]
struct SamplyJitCodeDebugInfoRecord<'a> {
    #[allow(unused)]
    code_addr: u64,

    code_offsets: RawDataElemSlice<'a, CodeOffsetRecord>,
    source_positions: RawDataElemSlice<'a, SourcePosition>,

    strings: Vec<RawData<'a>>,
}

struct CodeOffsetRecord {
    /// The code address offset, relative to the function start address.
    /// This record describes all instructions starting at this offset,
    /// up to the next code offset record's offset.
    code_offset: u32,
    /// The index of the source position.
    source_position: u32,
}

#[derive(Debug, Clone, Copy)]
struct SourcePosition {
    /// The index of the caller source position, if this source position
    /// is within an inlined function. Otherwise -1.
    caller_index: i32,
    /// The name of the function. This is an index into the string list.
    function_name: u32,
    /// The name of the file which the function is declared in. This is
    /// an index into the string list. -1 if unknown.
    file: i32,
    /// The line number where the function starts, 1-based. 0 if unknown.
    function_start_line: u32,
    /// The column number where the function starts, 1-based. 0 if unknown.
    function_start_column: u32,
    /// The line number, 1-based. 0 if unknown.
    line: u32,
    /// The column number, 1-based. 0 if unknown.
    column: u32,
    /// `SOURCE_POSITION_FLAG_*` bits.
    flags: u32,
}

trait InfallibleParseFromRawData<'a> {
    /// The minimum size of an element.
    const DATA_LEN: usize;

    /// Receives a RawData of at least `elem_len` bytes, with `elem_len >= DATA_LEN`.
    fn parse(endian: Endianness, data: RawData<'a>, elem_len: usize) -> Self;
}

struct RawDataElemSlice<'a, T> {
    endian: Endianness,
    data: RawData<'a>,
    len: usize,
    elem_len: usize,
    _phantom: PhantomData<&'a T>,
}

impl<'a, T: InfallibleParseFromRawData<'a>> RawDataElemSlice<'a, T> {
    pub fn new(endian: Endianness, data: RawData<'a>, len: usize, elem_len: usize) -> Self {
        assert!(elem_len >= T::DATA_LEN);
        assert_eq!(data.len(), len * elem_len);
        Self {
            endian,
            data,
            len,
            elem_len,
            _phantom: PhantomData,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    #[allow(unused)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, index: usize) -> Option<T> {
        if index >= self.len {
            return None;
        }

        let data = self
            .data
            .get(index * self.elem_len..self.data.len())
            .unwrap();
        Some(T::parse(self.endian, data, self.elem_len))
    }

    #[inline]
    pub fn binary_search_by<F>(&self, mut f: F) -> Result<usize, usize>
    where
        F: FnMut(&T) -> Ordering,
    {
        let mut size = self.len();
        if size == 0 {
            return Err(0);
        }
        let mut base = 0usize;

        while size > 1 {
            let half = size / 2;
            let mid = base + half;

            let cmp = f(&self.get(mid).unwrap());
            base = if cmp == Ordering::Greater { base } else { mid };
            size -= half;
        }

        let cmp = f(&self.get(base).unwrap());
        if cmp == Ordering::Equal {
            Ok(base)
        } else {
            let result = base + (cmp == Ordering::Less) as usize;
            Err(result)
        }
    }

    #[inline]
    pub fn binary_search_by_key<B, F>(&self, b: &B, mut f: F) -> Result<usize, usize>
    where
        F: FnMut(&T) -> B,
        B: Ord,
    {
        self.binary_search_by(|k| f(k).cmp(b))
    }
}

impl<'a, T: InfallibleParseFromRawData<'a> + std::fmt::Debug> std::fmt::Debug
    for RawDataElemSlice<'a, T>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries((0..self.len).map(|i| self.get(i).unwrap()))
            .finish()
    }
}

impl std::fmt::Debug for CodeOffsetRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeOffsetRecord")
            .field("code_offset", &format_args!("{:#x}", self.code_offset))
            .field("source_position", &self.source_position)
            .finish()
    }
}

impl<'a> SamplyJitCodeDebugInfoRecord<'a> {
    pub fn parse(endian: Endianness, data: RawData<'a>) -> Result<Self, std::io::Error> {
        let (code_addr, code_offset_count, source_position_count, string_count, remaining_data) =
            match endian {
                Endianness::LittleEndian => Self::parse_fields::<LittleEndian>(data)?,
                Endianness::BigEndian => Self::parse_fields::<BigEndian>(data)?,
            };

        let mut cur = remaining_data;
        let size = match endian {
            Endianness::LittleEndian => cur.read_u64::<LittleEndian>()?,
            Endianness::BigEndian => cur.read_u64::<BigEndian>()?,
        };
        let source_position_size = usize::try_from(size)
            .ok()
            .filter(|size| *size >= SourcePosition::DATA_LEN)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "Invalid source_position_size {size} in SAMPLY_JIT_CODE_DEBUG_INFO record"
                    ),
                )
            })?;
        let list_len = |count: usize, elem_size: usize, what: &str| {
            count.checked_mul(elem_size).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Invalid {what} count {count} in SAMPLY_JIT_CODE_DEBUG_INFO record"),
                )
            })
        };
        let code_offset_list_bytes = cur.split_off_prefix(list_len(
            code_offset_count,
            CodeOffsetRecord::DATA_LEN,
            "code offset",
        )?)?;
        let source_position_list_bytes = cur.split_off_prefix(list_len(
            source_position_count,
            source_position_size,
            "source position",
        )?)?;

        let mut strings = Vec::new();

        for i in 0..string_count {
            let Some(s) = cur.read_string() else {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("Couldn't find NUL byte for string at index {i} in SAMPLY_JIT_CODE_DEBUG_INFO record for address {code_addr:#x}")));
            };
            strings.push(s);
        }

        Ok(Self {
            code_addr,
            code_offsets: RawDataElemSlice::new(
                endian,
                code_offset_list_bytes,
                code_offset_count,
                CodeOffsetRecord::DATA_LEN,
            ),
            source_positions: RawDataElemSlice::new(
                endian,
                source_position_list_bytes,
                source_position_count,
                source_position_size,
            ),
            strings,
        })
    }

    fn parse_fields<O: ByteOrder>(
        data: RawData<'a>,
    ) -> Result<(u64, usize, usize, u64, RawData<'a>), std::io::Error> {
        let mut cur = data;
        let code_addr = cur.read_u64::<O>()?;
        let code_offset_count = usize::try_from(cur.read_u64::<O>()?)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let source_position_count = usize::try_from(cur.read_u64::<O>()?)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let string_count = cur.read_u64::<O>()?;
        Ok((
            code_addr,
            code_offset_count,
            source_position_count,
            string_count,
            cur,
        ))
    }

    pub fn get_string(&self, index: usize) -> Option<RawData<'a>> {
        self.strings.get(index).copied()
    }
}

impl CodeOffsetRecord {
    pub fn parse(endian: Endianness, data: RawData<'_>) -> Result<Self, std::io::Error> {
        match endian {
            Endianness::LittleEndian => Self::parse_impl::<LittleEndian>(data),
            Endianness::BigEndian => Self::parse_impl::<BigEndian>(data),
        }
    }

    pub fn parse_impl<O: ByteOrder>(data: RawData<'_>) -> Result<Self, std::io::Error> {
        let mut cur = data;
        let code_offset = cur.read_u32::<O>()?;
        let source_position = cur.read_u32::<O>()?;
        Ok(Self {
            code_offset,
            source_position,
        })
    }
}

impl<'a> InfallibleParseFromRawData<'a> for CodeOffsetRecord {
    const DATA_LEN: usize = 8;
    fn parse(endian: Endianness, data: RawData<'a>, _elem_len: usize) -> Self {
        Self::parse(endian, data).unwrap()
    }
}

impl SourcePosition {
    pub fn parse(endian: Endianness, data: RawData<'_>) -> Result<Self, std::io::Error> {
        match endian {
            Endianness::LittleEndian => Self::parse_impl::<LittleEndian>(data),
            Endianness::BigEndian => Self::parse_impl::<BigEndian>(data),
        }
    }

    pub fn parse_impl<O: ByteOrder>(data: RawData<'_>) -> Result<Self, std::io::Error> {
        let mut cur = data;
        let caller_index = cur.read_i32::<O>()?;
        let function_name = cur.read_u32::<O>()?;
        let file = cur.read_i32::<O>()?;
        let function_start_line = cur.read_u32::<O>()?;
        let function_start_column = cur.read_u32::<O>()?;
        let line = cur.read_u32::<O>()?;
        let column = cur.read_u32::<O>()?;
        let flags = cur.read_u32::<O>()?;
        Ok(Self {
            caller_index,
            function_name,
            file,
            line,
            column,
            function_start_line,
            function_start_column,
            flags,
        })
    }
}

impl<'a> InfallibleParseFromRawData<'a> for SourcePosition {
    const DATA_LEN: usize = 32;
    fn parse(endian: Endianness, data: RawData<'a>, _elem_len: usize) -> Self {
        Self::parse(endian, data).unwrap()
    }
}

#[derive(Debug, Clone)]
pub struct JitDumpIndex {
    pub endian: Endianness,
    pub entries: Vec<JitDumpIndexEntry>,
    pub relative_addresses: Vec<u32>,
    pub debug_id: DebugId,
    /// SAMPLY_JIT_SOURCE records, keyed by path.
    pub sources: HashMap<Vec<u8>, Vec<JitDumpSourceRecordRef>>,
}

impl JitDumpIndex {
    pub fn from_reader<R: std::io::Read + std::io::Seek>(
        mut reader: JitDumpReader<R>,
    ) -> Result<Self, std::io::Error> {
        let header = reader.header();
        let (debug_id, _code_id_bytes) =
            debug_id_and_code_id_for_jitdump(header.pid, header.timestamp, header.elf_machine_arch);

        let endian = reader.endian();

        let mut entries = Vec::new();
        let mut relative_addresses = Vec::new();
        let mut cumulative_address: u32 = 0;
        let mut offset_and_len_of_pending_debug_info_record = None;
        let mut offset_and_len_of_pending_samply_debug_info_record = None;
        let mut sources: HashMap<Vec<u8>, Vec<JitDumpSourceRecordRef>> = HashMap::new();
        // (name prefix, is_js) from the SAMPLY_JIT_CATEGORY records so far.
        let mut declared_prefixes: Vec<(Vec<u8>, bool)> = Vec::new();
        while let Some(record_header) = reader.next_record_header()? {
            match record_header.record_type {
                JitDumpRecordType::JIT_CODE_LOAD => {
                    // Read the full record.
                    let Some(raw_record) = reader.next_record()? else {
                        break;
                    };
                    let JitDumpRecord::CodeLoad(record) = raw_record.parse()? else {
                        panic!()
                    };
                    let code_debug_info_record_offset_and_len =
                        offset_and_len_of_pending_debug_info_record.take();
                    let samply_debug_info_offset_and_len =
                        offset_and_len_of_pending_samply_debug_info_record.take();
                    let relative_address = cumulative_address;
                    // Skip code that doesn't fit into the u32 relative address
                    // space. samply's stack conversion skips the same records.
                    let Some(next_address) =
                        cumulative_address.checked_add(record.code_bytes.len() as u32)
                    else {
                        continue;
                    };
                    cumulative_address = next_address;
                    let declared_category = DeclaredJitCategory::for_name(
                        &declared_prefixes,
                        &record.function_name.as_slice(),
                    );

                    entries.push(JitDumpIndexEntry {
                        name_offset: raw_record.start_offset
                            + JitCodeLoadRecord::NAME_OFFSET_FROM_RECORD_START as u64,
                        code_bytes_offset: raw_record.start_offset
                            + record.code_bytes_offset_from_record_header_start() as u64,
                        name_len: record.function_name.len() as u32,
                        code_debug_info_record_offset_and_len,
                        samply_debug_info_offset_and_len,
                        code_bytes_len: record.code_bytes.len() as u64,
                        declared_category,
                    });
                    relative_addresses.push(relative_address);
                }
                JitDumpRecordType::JIT_CODE_DEBUG_INFO => {
                    let offset = reader.next_record_offset();
                    if !reader.skip_next_record()? {
                        break;
                    }
                    offset_and_len_of_pending_debug_info_record =
                        Some((offset, record_header.total_size));
                }
                SAMPLY_JIT_CODE_DEBUG_INFO => {
                    let offset = reader.next_record_offset();
                    if !reader.skip_next_record()? {
                        break;
                    }
                    offset_and_len_of_pending_samply_debug_info_record = Some((
                        offset + JitDumpRecordHeader::SIZE as u64,
                        record_header.total_size - JitDumpRecordHeader::SIZE as u32,
                    ));
                }
                SAMPLY_JIT_INTERPRETED_CODE => {
                    let Some(raw_record) = reader.next_record()? else {
                        break;
                    };
                    let body = raw_record.body.as_slice();
                    let read_u64 = |b: &[u8]| -> Option<u64> {
                        let bytes: [u8; 8] = b.get(..8)?.try_into().ok()?;
                        Some(match endian {
                            Endianness::LittleEndian => u64::from_le_bytes(bytes),
                            Endianness::BigEndian => u64::from_be_bytes(bytes),
                        })
                    };
                    let Some(code_size) = body.get(8..).and_then(read_u64) else {
                        continue;
                    };
                    let Some(name_len) = body
                        .get(16..)
                        .and_then(|rest| rest.iter().position(|b| *b == 0))
                    else {
                        continue;
                    };
                    let declared_category =
                        DeclaredJitCategory::for_name(&declared_prefixes, &body[16..16 + name_len]);
                    let body_offset = raw_record.start_offset + JitDumpRecordHeader::SIZE as u64;
                    let name_offset = body_offset + 16;
                    let debug_info_offset = name_offset + name_len as u64 + 1;
                    let debug_info_len = (body_offset + body.len()) - debug_info_offset;
                    let code_size = u32::try_from(code_size).unwrap_or(u32::MAX);
                    let relative_address = cumulative_address;
                    let Some(next_address) = cumulative_address.checked_add(code_size) else {
                        continue;
                    };
                    cumulative_address = next_address;
                    entries.push(JitDumpIndexEntry {
                        name_offset,
                        code_bytes_offset: body_offset,
                        name_len: name_len as u32,
                        code_debug_info_record_offset_and_len: None,
                        samply_debug_info_offset_and_len: Some((
                            debug_info_offset,
                            debug_info_len as u32,
                        )),
                        code_bytes_len: code_size.into(),
                        declared_category,
                    });
                    relative_addresses.push(relative_address);
                }
                SAMPLY_JIT_CATEGORY => {
                    let Some(raw_record) = reader.next_record()? else {
                        break;
                    };
                    let body = raw_record.body.as_slice();
                    if let Some((prefix, is_js)) = read_category_record_prefix(endian, &body) {
                        // A later declaration for the same prefix replaces the
                        // earlier one, as in samply's stack conversion.
                        match declared_prefixes.iter_mut().find(|(p, _)| *p == prefix) {
                            Some(existing) => existing.1 = is_js,
                            None => declared_prefixes.push((prefix, is_js)),
                        }
                    }
                }
                SAMPLY_JIT_SOURCE => {
                    let Some(raw_record) = reader.next_record()? else {
                        break;
                    };
                    let body = raw_record.body.as_slice();
                    if let Some(path) = read_source_record_path(endian, &body) {
                        sources
                            .entry(path)
                            .or_default()
                            .push(JitDumpSourceRecordRef {
                                record_offset: raw_record.start_offset,
                                record_len: record_header.total_size,
                            });
                    }
                }
                _ => {
                    // Skip other record types.
                    if !reader.skip_next_record()? {
                        break;
                    }
                }
            }
        }
        Ok(Self {
            endian,
            entries,
            relative_addresses,
            debug_id,
            sources,
        })
    }

    /// Returns (entry index, entry relative address, offset from entry start)
    pub fn lookup_relative_address(&self, address: u32) -> Option<(usize, u32, u32)> {
        let index = match self.relative_addresses.binary_search(&address) {
            Ok(i) => i,
            Err(0) => return None,
            Err(i) => i - 1,
        };
        let symbol_address = self.relative_addresses[index];
        let offset_relative_to_symbol = address - symbol_address;
        let desc = &self.entries[index];
        if u64::from(offset_relative_to_symbol) >= desc.code_bytes_len {
            return None;
        }
        Some((index, symbol_address, offset_relative_to_symbol))
    }

    /// Returns (entry index, entry relative address, offset from entry start)
    pub fn lookup_offset(&self, offset: u64) -> Option<(usize, u32, u32)> {
        let index = match self
            .entries
            .binary_search_by_key(&offset, |entry| entry.code_bytes_offset)
        {
            Ok(i) => i,
            Err(0) => return None,
            Err(i) => i - 1,
        };
        let symbol_code_bytes_offset = self.entries[index].code_bytes_offset;
        let offset_relative_to_symbol = u32::try_from(offset - symbol_code_bytes_offset).ok()?;
        let desc = &self.entries[index];
        if u64::from(offset_relative_to_symbol) >= desc.code_bytes_len {
            return None;
        }
        let symbol_address = self.relative_addresses[index];
        Some((index, symbol_address, offset_relative_to_symbol))
    }
}

#[derive(Debug, Clone)]
pub struct JitDumpIndexEntry {
    /// The file offset of the function name.
    pub name_offset: u64,
    pub code_bytes_offset: u64,
    pub name_len: u32,
    pub code_debug_info_record_offset_and_len: Option<(u64, u32)>,
    /// The file offset and length of the SAMPLY_JIT_CODE_DEBUG_INFO body,
    /// without the record header.
    pub samply_debug_info_offset_and_len: Option<(u64, u32)>,
    pub code_bytes_len: u64,
    /// What the SAMPLY_JIT_CATEGORY records before this function declared
    /// about its name.
    pub declared_category: DeclaredJitCategory,
}

/// If `jit_tier_frames` is true, lookups report a frame with the raw name of the
/// JIT code below each script function frame. See
/// [`LoadSymbolMap::with_jit_tier_frames`](crate::LoadSymbolMap::with_jit_tier_frames).
pub fn get_symbol_map_for_jitdump<FT: FileTypes>(
    file_contents: FileContentsWrapper<FT::F>,
    file_location: FT::FL,
    jit_tier_frames: bool,
) -> Result<SymbolMap<FT>, Error> {
    let outer = JitDumpSymbolMapOuter::new(file_contents, jit_tier_frames)?;
    let symbol_map = JitDumpSymbolMap(Yoke::attach_to_cart(Box::new(outer), |outer| {
        outer.make_symbol_map()
    }));
    Ok(SymbolMap::new_plain(file_location, Box::new(symbol_map)))
}

pub struct JitDumpSymbolMap<T: FileContents>(
    Yoke<JitDumpSymbolMapInnerWrapper<'static>, Box<JitDumpSymbolMapOuter<T>>>,
);

impl<T: FileContents> GetInnerSymbolMap for JitDumpSymbolMap<T> {
    fn get_inner_symbol_map<'a>(&'a self) -> &'a (dyn SymbolMapTrait + 'a) {
        self.0.get().0.as_ref()
    }
}

pub struct JitDumpSymbolMapOuter<T: FileContents> {
    data: FileContentsWrapper<T>,
    index: JitDumpIndex,
    jit_tier_frames: bool,
}

impl<T: FileContents> JitDumpSymbolMapOuter<T> {
    pub fn new(data: FileContentsWrapper<T>, jit_tier_frames: bool) -> Result<Self, Error> {
        let cursor = FileContentsCursor::new(&data);
        let reader = JitDumpReader::new(cursor)?;
        let index = JitDumpIndex::from_reader(reader).map_err(Error::JitDumpFileReading)?;
        Ok(Self {
            data,
            index,
            jit_tier_frames,
        })
    }

    pub fn make_symbol_map(&self) -> JitDumpSymbolMapInnerWrapper<'_> {
        let inner = JitDumpSymbolMapInner {
            index: &self.index,
            jit_tier_frames: self.jit_tier_frames,
            cache: Mutex::new(JitDumpSymbolMapCache::new(
                &self.data,
                &self.index,
                SymbolMapGeneration::new(),
            )),
        };
        JitDumpSymbolMapInnerWrapper(Box::new(inner))
    }
}

struct JitDumpSymbolMapInner<'a, T: FileContents> {
    index: &'a JitDumpIndex,
    /// Whether to put a frame with the raw JIT code name below each script frame.
    jit_tier_frames: bool,
    cache: Mutex<JitDumpSymbolMapCache<'a, T>>,
}

#[derive(Yokeable)]
pub struct JitDumpSymbolMapInnerWrapper<'data>(pub Box<dyn SymbolMapTrait + Send + Sync + 'data>);

#[derive(Debug)]
struct JitDumpSymbolMapCache<'a, T: FileContents> {
    pub inner: JitDumpSymbolMapCacheInner<'a, T>,
    pub string_interner: RawDataSymbolMapStringInterner<'a>,
}

#[derive(Debug)]
struct JitDumpSymbolMapCacheInner<'a, T: FileContents> {
    names: HashMap<usize, &'a [u8]>,
    debug_infos: HashMap<usize, JitDumpDebugInfoEnum<'a>>,
    data: &'a FileContentsWrapper<T>,
    index: &'a JitDumpIndex,
}

/// Puts a frame named `jit_code_name` below each script frame in `frames`, which
/// are ordered from the innermost to the outermost frame. The new frame stands
/// for the JIT code, and its name usually names the tier, for example
/// "JSC-DFG: f#abc". It has the location of the script frame above it. For an
/// inlined function, it names the code of the outer function that it was
/// inlined into.
fn add_jit_tier_frames(
    frames: Vec<FrameDebugInfo>,
    jit_code_name: FunctionNameHandle,
) -> Vec<FrameDebugInfo> {
    let mut result = Vec::with_capacity(frames.len() * 2);
    for frame in frames {
        if frame.is_script {
            result.push(FrameDebugInfo {
                function: Some(jit_code_name),
                function_start_line: None,
                function_start_column: None,
                is_script: false,
                ..frame.clone()
            });
        }
        result.push(frame);
    }
    result
}

#[derive(Debug)]
enum JitDumpDebugInfoEnum<'a> {
    Perf(JitCodeDebugInfoRecord<'a>),
    Samply(SamplyJitCodeDebugInfoRecord<'a>),
}

#[derive(Debug)]
struct RawDataSymbolMapStringInterner<'a>(SymbolMapStringInterner<'a>);

impl<'a, T: FileContents> JitDumpSymbolMapCache<'a, T> {
    pub fn new(
        data: &'a FileContentsWrapper<T>,
        index: &'a JitDumpIndex,
        generation: SymbolMapGeneration,
    ) -> Self {
        Self {
            inner: JitDumpSymbolMapCacheInner::new(data, index),
            string_interner: RawDataSymbolMapStringInterner(SymbolMapStringInterner::new(
                generation,
            )),
        }
    }
}

impl<'a, T: FileContents> JitDumpSymbolMapCacheInner<'a, T> {
    pub fn new(data: &'a FileContentsWrapper<T>, index: &'a JitDumpIndex) -> Self {
        Self {
            names: HashMap::new(),
            debug_infos: HashMap::new(),
            data,
            index,
        }
    }

    pub fn get_function_name(&mut self, entry_index: usize) -> Option<&'a [u8]> {
        let name = match self.names.entry(entry_index) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let desc = &self.index.entries[entry_index];
                let name_len = desc.name_len as u64;
                let name = self.data.read_bytes_at(desc.name_offset, name_len).ok()?;
                entry.insert(name)
            }
        };
        Some(name)
    }

    pub fn get_debug_info(&mut self, entry_index: usize) -> Option<&JitDumpDebugInfoEnum<'a>> {
        let entry = match self.debug_infos.entry(entry_index) {
            Entry::Occupied(entry) => return Some(entry.into_mut()),
            Entry::Vacant(entry) => entry,
        };
        let desc = &self.index.entries[entry_index];
        let record = if let Some((record_start, record_len)) = desc.samply_debug_info_offset_and_len
        {
            let record_data = self
                .data
                .read_bytes_at(record_start, record_len.into())
                .ok()?;
            let record_data = RawData::Single(record_data);
            let record =
                SamplyJitCodeDebugInfoRecord::parse(self.index.endian, record_data).ok()?;
            JitDumpDebugInfoEnum::Samply(record)
        } else if let Some((record_start, record_len)) = desc.code_debug_info_record_offset_and_len
        {
            let record_data = self
                .data
                .read_bytes_at(record_start, record_len.into())
                .ok()?;
            let mut record_data = RawData::Single(record_data);
            record_data.skip(JitDumpRecordHeader::SIZE).ok()?;
            let record = JitCodeDebugInfoRecord::parse(self.index.endian, record_data).ok()?;
            JitDumpDebugInfoEnum::Perf(record)
        } else {
            return None;
        };
        Some(entry.insert(record))
    }
}

impl<'a> RawDataSymbolMapStringInterner<'a> {
    pub fn intern_string(&mut self, s: RawData<'a>) -> SymbolMapStringHandle {
        match s.as_slice() {
            Cow::Borrowed(s) => self.0.intern_cow(String::from_utf8_lossy(s)),
            Cow::Owned(s) => self.0.intern_owned(&String::from_utf8_lossy(&s)),
        }
    }
}

impl<'a, T: FileContents> JitDumpSymbolMapInner<'a, T> {
    fn lookup_by_entry_index(
        &self,
        index: usize,
        symbol_address: u32,
        offset_relative_to_symbol: u32,
    ) -> Option<SyncAddressInfo> {
        let mut cache = self.cache.lock().unwrap();
        let JitDumpSymbolMapCache {
            inner: cache_inner,
            string_interner,
        } = &mut *cache;

        let name_bytes = cache_inner.get_function_name(index)?;
        let name_str = String::from_utf8_lossy(name_bytes);
        let mut frames = Self::get_frames(
            cache_inner,
            string_interner,
            index,
            &name_str,
            self.index.entries[index].declared_category,
            offset_relative_to_symbol,
        );
        if self.jit_tier_frames {
            if let Some(FramesLookupResult::Available(script_frames)) = frames {
                frames = Some(FramesLookupResult::Available(add_jit_tier_frames(
                    script_frames,
                    string_interner.0.intern_cow(name_str.clone()).into(),
                )));
            }
        }

        let name = string_interner.0.intern_cow(name_str);
        let symbol = SymbolInfo {
            address: symbol_address,
            size: Some(self.index.entries[index].code_bytes_len as u32),
            name: name.into(),
        };

        Some(SyncAddressInfo { symbol, frames })
    }

    fn get_frames(
        cache: &mut JitDumpSymbolMapCacheInner<'a, T>,
        string_interner: &mut RawDataSymbolMapStringInterner<'a>,
        index: usize,
        name_str: &str,
        declared_category: DeclaredJitCategory,
        offset_relative_to_symbol: u32,
    ) -> Option<FramesLookupResult> {
        let perf_debug_info = match cache.get_debug_info(index) {
            // JIT_CODE_DEBUG_INFO has no inline info.
            Some(JitDumpDebugInfoEnum::Perf(perf_debug_info)) => Some(perf_debug_info),
            // SAMPLY_JIT_CODE_DEBUG_INFO has inline info.
            Some(JitDumpDebugInfoEnum::Samply(samply_debug_info)) => {
                match Self::get_frames_from_samply_debug_info(
                    samply_debug_info,
                    string_interner,
                    offset_relative_to_symbol,
                ) {
                    Some(frames) => return Some(FramesLookupResult::Available(frames)),
                    None => None,
                }
            }
            // No debug info
            None => None,
        };

        let mut frame = FrameDebugInfo::default();
        let mut has_any_frame_info = false;
        if let Some(debug_info) = perf_debug_info {
            has_any_frame_info = true;
            let lookup_avma = debug_info.code_addr + u64::from(offset_relative_to_symbol);
            let entry = debug_info.lookup(lookup_avma)?;
            let line = entry.line;
            // In jitdump, column 0 means "no column information" and column 1 means
            // "beginning of the line". FrameDebugInfo has no zero column, so treat
            // 0 as "unknown".
            let column = (entry.column != 0).then_some(entry.column);
            let file_path = string_interner.intern_string(entry.file_path);
            let name = string_interner.0.intern_owned(name_str);
            frame.function = Some(name.into());
            frame.file_path = Some(file_path.into());
            frame.line_number = Some(line);
            frame.column_number = column;
        }

        let js_function_name = match declared_category {
            DeclaredJitCategory::Undeclared => parse_js_jit_function_name(name_str),
            DeclaredJitCategory::Js { prefix_len } => {
                name_str.get(prefix_len..).map(|name| (name, None))
            }
            DeclaredJitCategory::NotJs => None,
        };
        if let Some((function_name_str, raw_filename)) = js_function_name {
            has_any_frame_info = true;
            let function_name = string_interner.0.intern_owned(function_name_str);
            frame.function = Some(function_name.into());
            frame.is_script = true;
            if let Some(raw_filename) = raw_filename {
                let file_info = extract_file_info(raw_filename);
                let file = string_interner.0.intern_owned(file_info.filename);
                frame.file_path = Some(file.into());
                frame.function_start_line = file_info.start_line;
                frame.function_start_column = file_info.start_col;
            }
        }

        if has_any_frame_info {
            Some(FramesLookupResult::Available(vec![frame]))
        } else {
            None
        }
    }

    fn get_frames_from_samply_debug_info(
        debug_info: &SamplyJitCodeDebugInfoRecord<'a>,
        string_interner: &mut RawDataSymbolMapStringInterner<'a>,
        offset_relative_to_symbol: u32,
    ) -> Option<Vec<FrameDebugInfo>> {
        let index = match debug_info
            .code_offsets
            .binary_search_by_key(&offset_relative_to_symbol, |r| r.code_offset)
        {
            Ok(i) => i,
            Err(0) => return None,
            Err(i) => i - 1,
        };
        let mut source_pos_index = debug_info.code_offsets.get(index).unwrap().source_position;
        let mut frames = Vec::new();
        // A well-formed caller chain visits each source position at most once.
        // Stop after that many steps so that a cycle can't make us loop forever.
        let max_frames = debug_info.source_positions.len();
        while let Some(source_pos) = usize::try_from(source_pos_index)
            .ok()
            .filter(|_| frames.len() < max_frames)
            .and_then(|i| debug_info.source_positions.get(i))
        {
            let func_name_index = usize::try_from(source_pos.function_name).ok();
            let file_path_index = usize::try_from(source_pos.file).ok();
            let caller_index = u32::try_from(source_pos.caller_index).ok();
            let func_name = func_name_index.and_then(|i| debug_info.get_string(i));
            let file_path = file_path_index.and_then(|i| debug_info.get_string(i));

            let func_name = func_name.map(|s| string_interner.intern_string(s).into());
            let file_path = file_path.map(|s| string_interner.intern_string(s).into());
            frames.push(FrameDebugInfo {
                function: func_name,
                file_path,
                line_number: some_if_nonzero(source_pos.line),
                column_number: some_if_nonzero(source_pos.column),
                function_start_line: some_if_nonzero(source_pos.function_start_line),
                function_start_column: some_if_nonzero(source_pos.function_start_column),
                is_script: source_pos.flags & SOURCE_POSITION_FLAG_IS_SCRIPT != 0,
            });
            if let Some(caller_index) = caller_index {
                source_pos_index = caller_index;
            } else {
                break;
            }
        }
        Some(frames)
    }
}

fn some_if_nonzero(x: u32) -> Option<u32> {
    if x != 0 {
        Some(x)
    } else {
        None
    }
}

impl<T: FileContents> JitDumpSymbolMapInner<'_, T> {
    fn read_source_fragment(
        &self,
        source_ref: &JitDumpSourceRecordRef,
    ) -> Option<(u32, u32, String)> {
        let cache = self.cache.lock().unwrap();
        let record_data = cache
            .inner
            .data
            .read_bytes_at(source_ref.record_offset, source_ref.record_len.into())
            .ok()?;
        let mut record_data = RawData::Single(record_data);
        record_data.skip(JitDumpRecordHeader::SIZE).ok()?;
        let record = SamplyJitSourceRecord::parse(self.index.endian, record_data).ok()?;
        let content = String::from_utf8_lossy(&record.content.as_slice()).into_owned();
        Some((record.start_line, record.start_column, content))
    }
}

impl<T: FileContents> SymbolMapTrait for JitDumpSymbolMapInner<'_, T> {
    fn debug_id(&self) -> debugid::DebugId {
        self.index.debug_id
    }

    fn symbol_count(&self) -> usize {
        self.index.relative_addresses.len()
    }

    fn iter_symbols(&self) -> Box<dyn Iterator<Item = (u32, Cow<'_, str>)> + '_> {
        let iter = (0..self.symbol_count()).filter_map(move |i| {
            let address = self.index.relative_addresses[i];
            let mut cache = self.cache.lock().unwrap();
            let name = cache.inner.get_function_name(i)?;
            Some((address, String::from_utf8_lossy(name)))
        });
        Box::new(iter)
    }

    fn lookup_sync(&self, address: LookupAddress) -> Option<SyncAddressInfo> {
        let (index, symbol_address, offset_from_symbol) = match address {
            LookupAddress::Relative(address) => self.index.lookup_relative_address(address)?,
            LookupAddress::Svma(_) => {
                // SVMAs are not meaningful for JitDump files.
                return None;
            }
            LookupAddress::FileOffset(offset) => self.index.lookup_offset(offset)?,
        };
        self.lookup_by_entry_index(index, symbol_address, offset_from_symbol)
    }

    fn resolve_function_name(&self, handle: FunctionNameHandle) -> Cow<'_, str> {
        let s = self
            .cache
            .lock()
            .unwrap()
            .string_interner
            .0
            .resolve(handle.into());
        s.expect("unknown handle?")
    }

    fn resolve_symbol_name(&self, handle: SymbolNameHandle) -> Cow<'_, str> {
        let s = self
            .cache
            .lock()
            .unwrap()
            .string_interner
            .0
            .resolve(handle.into());
        s.expect("unknown handle?")
    }

    fn resolve_source_file_path(&self, handle: SourceFilePathHandle) -> SourceFilePath<'_> {
        let s = self
            .cache
            .lock()
            .unwrap()
            .string_interner
            .0
            .resolve(handle.into());
        SourceFilePath::RawPath(s.expect("unknown handle?"))
    }

    fn embedded_source_file(&self, path: &str) -> Option<String> {
        let source_refs = self.index.sources.get(path.as_bytes())?;
        let fragments: Vec<_> = source_refs
            .iter()
            .filter_map(|source_ref| self.read_source_fragment(source_ref))
            .collect();
        if fragments.is_empty() {
            return None;
        }
        Some(assemble_source_fragments(fragments))
    }
}

#[cfg(test)]
mod source_fragment_tests {
    use super::assemble_source_fragments;

    #[test]
    fn whole_file() {
        let s = assemble_source_fragments(vec![(1, 1, "a\nb".to_string())]);
        assert_eq!(s, "a\nb");
    }

    #[test]
    fn inline_scripts_keep_their_positions() {
        let s = assemble_source_fragments(vec![
            (4, 9, "f();\ng();".to_string()),
            (2, 3, "x".to_string()),
            (2, 3, "x".to_string()),
        ]);
        assert_eq!(s, "\n  x\n\n        f();\ng();");
        let lines: Vec<_> = s.split('\n').collect();
        assert_eq!(&lines[3][8..], "f();");
    }

    #[test]
    fn overlapping_fragments_are_skipped() {
        let s = assemble_source_fragments(vec![(1, 1, "abc".to_string()), (1, 2, "z".to_string())]);
        assert_eq!(s, "abc");
    }

    #[test]
    fn fragments_at_huge_positions_are_skipped() {
        let s = assemble_source_fragments(vec![
            (1, 1, "a".to_string()),
            (u32::MAX, 1, "b\nc".to_string()),
            (2, u32::MAX, "d".to_string()),
        ]);
        assert_eq!(s, "a");
    }
}

#[cfg(test)]
mod debug_info_tests {
    use linux_perf_data::linux_perf_event_reader::RawData;
    use linux_perf_data::Endianness;

    use super::SamplyJitCodeDebugInfoRecord;

    fn body(source_positions: &[&[u32]]) -> Vec<u8> {
        let mut body = Vec::new();
        let source_position_size = source_positions[0].len() * 4;
        for v in [0x1000u64, 1, source_positions.len() as u64, 2] {
            body.extend_from_slice(&v.to_le_bytes());
        }
        body.extend_from_slice(&(source_position_size as u64).to_le_bytes());
        for v in [0u32, 0] {
            body.extend_from_slice(&v.to_le_bytes());
        }
        for pos in source_positions {
            for v in *pos {
                body.extend_from_slice(&v.to_le_bytes());
            }
        }
        body.extend_from_slice(b"f\0file.js\0");
        body
    }

    #[test]
    fn flags_and_unknown_trailing_fields() {
        // caller, name, file, start line, start col, line, col, flags, unknown
        let body = body(&[&[u32::MAX, 0, 1, 3, 4, 5, 6, 1, 0xdead]]);
        let record =
            SamplyJitCodeDebugInfoRecord::parse(Endianness::LittleEndian, RawData::Single(&body))
                .unwrap();
        let pos = record.source_positions.get(0).unwrap();
        assert_eq!((pos.line, pos.column, pos.flags), (5, 6, 1));
        assert_eq!(
            record.get_string(1).unwrap().as_slice().as_ref(),
            b"file.js"
        );
    }

    #[test]
    fn source_positions_without_flags_are_rejected() {
        let body = body(&[&[u32::MAX, 0, 1, 3, 4, 5, 6]]);
        assert!(SamplyJitCodeDebugInfoRecord::parse(
            Endianness::LittleEndian,
            RawData::Single(&body)
        )
        .is_err());
    }

    #[test]
    fn huge_counts_are_rejected() {
        for counts in [[u64::MAX, 0], [0, u64::MAX], [u64::MAX / 4, 0]] {
            // code_addr, code_offset_count, source_position_count, string_count,
            // source_position_size
            let mut body = Vec::new();
            for v in [0x1000u64, counts[0], counts[1], 0, 32] {
                body.extend_from_slice(&v.to_le_bytes());
            }
            assert!(SamplyJitCodeDebugInfoRecord::parse(
                Endianness::LittleEndian,
                RawData::Single(&body)
            )
            .is_err());
        }
    }

    #[test]
    fn caller_cycle_terminates() {
        // The only source position names itself as its caller.
        let body = body(&[&[0, 0, 1, 3, 4, 5, 6, 1]]);
        let record =
            SamplyJitCodeDebugInfoRecord::parse(Endianness::LittleEndian, RawData::Single(&body))
                .unwrap();
        let mut string_interner = super::RawDataSymbolMapStringInterner(
            crate::symbol_map_string_interner::SymbolMapStringInterner::new(
                crate::generation::SymbolMapGeneration::new(),
            ),
        );
        let frames = super::JitDumpSymbolMapInner::<Vec<u8>>::get_frames_from_samply_debug_info(
            &record,
            &mut string_interner,
            0,
        )
        .unwrap();
        assert_eq!(frames.len(), 1);
    }
}

#[cfg(test)]
mod jit_tier_frame_tests {
    use super::JitDumpSymbolMapOuter;
    use crate::shared::{FileContentsWrapper, FramesLookupResult, LookupAddress};

    fn u32s(out: &mut Vec<u8>, values: &[u32]) {
        for v in values {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }

    fn u64s(out: &mut Vec<u8>, values: &[u64]) {
        for v in values {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }

    fn record(out: &mut Vec<u8>, id: u32, body: &[u8]) {
        u32s(out, &[id, (16 + body.len()) as u32]);
        u64s(out, &[0]);
        out.extend_from_slice(body);
    }

    /// A jitdump file with one code load named "JSC-DFG: outer#abc". Its code
    /// is in `outer`, line 7, and in `inner`, line 3, which `outer` inlined.
    fn jitdump_with_inlined_function() -> Vec<u8> {
        let mut file = Vec::new();
        // Header: magic, version, total_size, elf_mach, pad1, pid, timestamp, flags.
        u32s(&mut file, &[0x4A695444, 1, 40, 183, 0, 1234]);
        u64s(&mut file, &[0, 0]);

        let mut debug_info = Vec::new();
        // code_addr, code_offset_count, source_position_count, string_count,
        // source_position_size.
        u64s(&mut debug_info, &[0x1000, 1, 2, 3, 32]);
        // Code offset 0 maps to source position 0.
        u32s(&mut debug_info, &[0, 0]);
        // caller, name, file, start line, start col, line, col, flags (IS_SCRIPT).
        u32s(&mut debug_info, &[1, 0, 2, 2, 1, 3, 5, 1]);
        u32s(&mut debug_info, &[u32::MAX, 1, 2, 6, 1, 7, 9, 1]);
        debug_info.extend_from_slice(b"inner\0outer\0file.js\0");
        record(&mut file, u32::from_le_bytes(*b"SJdi"), &debug_info);

        let mut code_load = Vec::new();
        u32s(&mut code_load, &[1234, 1234]);
        // vma, code_addr, code_size, code_index.
        u64s(&mut code_load, &[0x1000, 0x1000, 16, 0]);
        code_load.extend_from_slice(b"JSC-DFG: outer#abc\0");
        code_load.extend_from_slice(&[0; 16]);
        record(&mut file, 0, &code_load);
        file
    }

    /// A jitdump file with SAMPLY_JIT_CATEGORY records for the given
    /// (flags, name prefix) pairs, followed by one code load named `name`.
    fn jitdump_with_declarations(declarations: &[(u32, &str)], name: &str) -> Vec<u8> {
        let mut file = Vec::new();
        u32s(&mut file, &[0x4A695444, 1, 40, 183, 0, 1234]);
        u64s(&mut file, &[0, 0]);
        for (flags, prefix) in declarations {
            let mut category = Vec::new();
            u32s(&mut category, &[*flags]);
            category.extend_from_slice(format!("{prefix}\0Category\0\0blue\0").as_bytes());
            record(&mut file, u32::from_le_bytes(*b"SJca"), &category);
        }
        let mut code_load = Vec::new();
        u32s(&mut code_load, &[1234, 1234]);
        u64s(&mut code_load, &[0x1000, 0x1000, 16, 0]);
        code_load.extend_from_slice(name.as_bytes());
        code_load.push(0);
        code_load.extend_from_slice(&[0; 16]);
        record(&mut file, 0, &code_load);
        file
    }

    /// Returns (function name, line, is_script) for each frame, innermost
    /// first, or `None` if the lookup has no frames.
    fn frames_of(file: Vec<u8>, jit_tier_frames: bool) -> Option<Vec<(String, Option<u32>, bool)>> {
        let data = FileContentsWrapper::new(file);
        let outer = JitDumpSymbolMapOuter::new(data, jit_tier_frames).unwrap();
        let symbol_map = outer.make_symbol_map();
        let symbol_map = &symbol_map.0;
        let info = symbol_map.lookup_sync(LookupAddress::Relative(4)).unwrap();
        let Some(FramesLookupResult::Available(frames)) = info.frames else {
            return None;
        };
        Some(
            frames
                .iter()
                .map(|f| {
                    let name = symbol_map.resolve_function_name(f.function.unwrap());
                    (name.into_owned(), f.line_number, f.is_script)
                })
                .collect(),
        )
    }

    fn frames(jit_tier_frames: bool) -> Vec<(String, Option<u32>, bool)> {
        frames_of(jitdump_with_inlined_function(), jit_tier_frames).expect("no frames")
    }

    #[test]
    fn script_frames_only_by_default() {
        assert_eq!(
            frames(false),
            [
                ("inner".to_owned(), Some(3), true),
                ("outer".to_owned(), Some(7), true),
            ]
        );
    }

    #[test]
    fn jit_tier_frame_below_every_script_frame() {
        let tier = "JSC-DFG: outer#abc".to_owned();
        assert_eq!(
            frames(true),
            [
                (tier.clone(), Some(3), false),
                ("inner".to_owned(), Some(3), true),
                (tier, Some(7), false),
                ("outer".to_owned(), Some(7), true),
            ]
        );
    }

    #[test]
    fn declared_js_prefix_is_stripped() {
        let file = jitdump_with_declarations(&[(1, "CustomTier: ")], "CustomTier: foo");
        assert_eq!(
            frames_of(file.clone(), false),
            Some(vec![("foo".to_owned(), None, true)])
        );
        assert_eq!(
            frames_of(file, true),
            Some(vec![
                ("CustomTier: foo".to_owned(), None, false),
                ("foo".to_owned(), None, true),
            ])
        );
    }

    #[test]
    fn declared_non_js_prefix_overrides_builtin_prefix() {
        // "JSC-DFG: " is a built-in JS prefix, but this file declared its own
        // "JSC-" prefix as not JS, and declared prefixes win.
        let file = jitdump_with_declarations(&[(0, "JSC-")], "JSC-DFG: outer#abc");
        assert_eq!(frames_of(file, false), None);
    }

    #[test]
    fn code_beyond_the_u32_address_space_is_skipped() {
        let mut file = Vec::new();
        u32s(&mut file, &[0x4A695444, 1, 40, 183, 0, 1234]);
        u64s(&mut file, &[0, 0]);
        // SAMPLY_JIT_INTERPRETED_CODE: key, code_size, name. It takes up the
        // whole u32 address space, so the code load after it doesn't fit.
        let mut interpreted = Vec::new();
        u64s(&mut interpreted, &[0x1000, 0xffff_ffff]);
        interpreted.extend_from_slice(b"f\0");
        record(&mut file, u32::from_le_bytes(*b"SJic"), &interpreted);
        let mut code_load = Vec::new();
        u32s(&mut code_load, &[1234, 1234]);
        u64s(&mut code_load, &[0x1000, 0x1000, 16, 0]);
        code_load.extend_from_slice(b"g\0");
        code_load.extend_from_slice(&[0; 16]);
        record(&mut file, 0, &code_load);

        let reader =
            linux_perf_data::jitdump::JitDumpReader::new(std::io::Cursor::new(file)).unwrap();
        let index = super::JitDumpIndex::from_reader(reader).unwrap();
        assert_eq!(index.relative_addresses, [0]);
        assert_eq!(index.entries[0].code_bytes_len, 0xffff_ffff);
    }

    #[test]
    fn longest_declared_prefix_wins() {
        let file =
            jitdump_with_declarations(&[(0, "JSC-"), (1, "JSC-FTL: ")], "JSC-FTL: outer#abc");
        assert_eq!(
            frames_of(file, false),
            Some(vec![("outer#abc".to_owned(), None, true)])
        );
    }
}
