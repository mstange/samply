use std::path::{Path, PathBuf};
use std::sync::Arc;

use fxprof_processed_profile::{
    LibraryHandle, MarkerTiming, Profile, Symbol, SymbolTable, ThreadHandle,
};
use linux_perf_data::jitdump::{JitDumpReader, JitDumpRecord, JitDumpRecordType};
use linux_perf_data::Endianness;

use super::interpreter::{
    interpreted_code_range, InterpreterInfo, SAMPLY_JIT_INTERPRETED_CODE,
    SAMPLY_JIT_INTERPRETED_CODE_FREE, SAMPLY_JIT_INTERPRETER,
};
use super::jit_category_manager::{
    category_color_from_name, DeclaredJitCategories, JitCategoryManager,
};
use super::jit_function_add_marker::JitFunctionAddMarker;
use super::jit_function_recycler::JitFunctionRecycler;
use super::lib_mappings::{
    LibMappingAdd, LibMappingInfo, LibMappingMove, LibMappingOp, LibMappingOpQueue,
    LibMappingRemove,
};
use super::timestamp_converter::TimestampConverter;
use super::utils::open_file_with_fallback;

#[derive(Debug)]
pub struct JitDumpManager {
    pending_jitdump_paths: Vec<(ThreadHandle, PathBuf, Vec<PathBuf>)>,
    processors: Vec<SingleJitDumpProcessor>,
    unlink_after_open: bool,
    should_emit_jit_markers: bool,
}

impl JitDumpManager {
    pub fn new(unlink_after_open: bool, should_emit_jit_markers: bool) -> Self {
        JitDumpManager {
            pending_jitdump_paths: Vec::new(),
            processors: Vec::new(),
            unlink_after_open,
            should_emit_jit_markers,
        }
    }

    pub fn add_jitdump_path(
        &mut self,
        thread: ThreadHandle,
        path: impl Into<PathBuf>,
        lookup_dirs: Vec<PathBuf>,
    ) {
        self.pending_jitdump_paths
            .push((thread, path.into(), lookup_dirs));
    }

    pub fn process_pending_records(
        &mut self,
        jit_category_manager: &mut JitCategoryManager,
        profile: &mut Profile,
        mut recycler: Option<&mut JitFunctionRecycler>,
        timestamp_converter: &TimestampConverter,
    ) {
        self.pending_jitdump_paths
            .retain_mut(|(thread, path, lookup_dirs)| {
                fn jitdump_reader_for_path(
                    path: &Path,
                    lookup_dirs: &[PathBuf],
                    unlink_after_open: bool,
                ) -> Option<(JitDumpReader<std::fs::File>, PathBuf)> {
                    let (file, path) = open_file_with_fallback(path, lookup_dirs).ok()?;
                    let reader = JitDumpReader::new(file).ok()?;
                    if unlink_after_open {
                        std::fs::remove_file(&path).ok()?;
                    }
                    Some((reader, path))
                }
                let Some((reader, actual_path)) =
                    jitdump_reader_for_path(path, lookup_dirs, self.unlink_after_open)
                else {
                    return true;
                };
                let lib_handle = crate::shared::utils::lib_handle_for_jitdump(
                    &actual_path,
                    reader.header(),
                    profile,
                );
                self.processors
                    .push(SingleJitDumpProcessor::new(reader, lib_handle, *thread));
                false // "Do not retain", i.e. remove from pending_jitdump_paths
            });

        for jitdump in &mut self.processors {
            jitdump.process_pending_records(
                jit_category_manager,
                profile,
                recycler.as_deref_mut(),
                timestamp_converter,
                self.should_emit_jit_markers,
            );
        }
    }

    /// The interpreters declared by SAMPLY_JIT_INTERPRETER records so far.
    /// Only the macOS sampler walks interpreter frames.
    #[cfg(target_os = "macos")]
    pub fn interpreters(&self) -> impl Iterator<Item = &InterpreterInfo> {
        self.processors.iter().flat_map(|p| p.interpreters.iter())
    }

    pub fn finish(
        mut self,
        jit_category_manager: &mut JitCategoryManager,
        profile: &mut Profile,
        recycler: Option<&mut JitFunctionRecycler>,
        timestamp_converter: &TimestampConverter,
    ) -> Vec<LibMappingOpQueue> {
        self.process_pending_records(jit_category_manager, profile, recycler, timestamp_converter);
        self.processors
            .into_iter()
            .map(|processor| processor.finish(profile))
            .collect()
    }
}

#[derive(Debug)]
struct SingleJitDumpProcessor {
    /// Some() until a JIT_CODE_CLOSE record is encountered.
    reader: Option<JitDumpReader<std::fs::File>>,
    lib_handle: LibraryHandle,
    lib_mapping_ops: LibMappingOpQueue,
    symbols: Vec<Symbol>,
    thread_handle: ThreadHandle,

    /// The relative_address of the next JIT function.
    ///
    /// We define the relative address space for Jitdump files as follows:
    /// Pretend that all JIT code is located in sequence, without gaps, in
    /// the order of JIT_CODE_LOAD entries in the file. A given JIT function's
    /// relative address is the sum of the `code_size`s of all the `JIT_CODE_LOAD`
    /// entries that came before it in the file. SAMPLY_JIT_INTERPRETED_CODE
    /// records take up their `code_size` in the same sequence.
    cumulative_address: u32,

    /// The categories this file declared with SAMPLY_JIT_CATEGORY records.
    declared_categories: DeclaredJitCategories,

    interpreters: Vec<InterpreterInfo>,
    /// The synthetic start address of the interpreted code for each key.
    interpreted_code_starts: std::collections::HashMap<u64, u64>,
}

impl SingleJitDumpProcessor {
    pub fn new(
        reader: JitDumpReader<std::fs::File>,
        lib_handle: LibraryHandle,
        thread_handle: ThreadHandle,
    ) -> Self {
        Self {
            reader: Some(reader),
            lib_handle,
            lib_mapping_ops: Default::default(),
            symbols: Default::default(),
            thread_handle,
            cumulative_address: 0,
            declared_categories: DeclaredJitCategories::default(),
            interpreters: Vec::new(),
            interpreted_code_starts: Default::default(),
        }
    }

    pub fn process_pending_records(
        &mut self,
        jit_category_manager: &mut JitCategoryManager,
        profile: &mut Profile,
        mut recycler: Option<&mut JitFunctionRecycler>,
        timestamp_converter: &TimestampConverter,
        should_add_marker: bool,
    ) {
        let Some(reader) = self.reader.as_mut() else {
            return;
        };
        while let Ok(Some(next_record_header)) = reader.next_record_header() {
            match next_record_header.record_type {
                JitDumpRecordType::JIT_CODE_LOAD
                | SAMPLY_JIT_CATEGORY
                | JitDumpRecordType(SAMPLY_JIT_INTERPRETER)
                | JitDumpRecordType(SAMPLY_JIT_INTERPRETED_CODE)
                | JitDumpRecordType(SAMPLY_JIT_INTERPRETED_CODE_FREE)
                | JitDumpRecordType::JIT_CODE_MOVE
                | JitDumpRecordType::JIT_CODE_UNWINDING_INFO
                | JitDumpRecordType::JIT_CODE_CLOSE => {
                    // These are interesting.
                }
                _ => {
                    // We skip other records. We especially want to skip JIT_CODE_DEBUG_INFO
                    // records because they can be big and we don't need to read them from
                    // the file.
                    if let Ok(true) = reader.skip_next_record() {
                        continue;
                    } else {
                        break;
                    }
                }
            }
            let Ok(Some(raw_jitdump_record)) = reader.next_record() else {
                break;
            };
            let endian = raw_jitdump_record.endian;
            let read_u32 = move |b: &[u8]| {
                let bytes: [u8; 4] = b.try_into().unwrap();
                match endian {
                    Endianness::LittleEndian => u32::from_le_bytes(bytes),
                    Endianness::BigEndian => u32::from_be_bytes(bytes),
                }
            };
            let read_u64 = move |b: &[u8]| -> Option<u64> {
                let low = u64::from(read_u32(b.get(..4)?));
                let high = u64::from(read_u32(b.get(4..8)?));
                Some(match endian {
                    Endianness::LittleEndian => low | (high << 32),
                    Endianness::BigEndian => (low << 32) | high,
                })
            };
            match raw_jitdump_record.record_type.0 {
                SAMPLY_JIT_INTERPRETER => {
                    let body = raw_jitdump_record.body.as_slice();
                    if let Some(info) = InterpreterInfo::parse(read_u32, &body) {
                        if !self.interpreters.contains(&info) {
                            self.interpreters.push(info);
                        }
                    }
                    continue;
                }
                SAMPLY_JIT_INTERPRETED_CODE => {
                    let body = raw_jitdump_record.body.as_slice();
                    let (Some(key), Some(code_size)) =
                        (read_u64(&body[..]), body.get(8..).and_then(read_u64))
                    else {
                        continue;
                    };
                    // Skip the same records as samply-symbols' JitDumpIndex, so
                    // that the relative addresses match: records without a
                    // NUL-terminated name, and code that doesn't fit into the
                    // u32 relative address space.
                    let Some(name_len) = body
                        .get(16..)
                        .and_then(|rest| rest.iter().position(|b| *b == 0))
                    else {
                        continue;
                    };
                    let name = std::str::from_utf8(&body[16..16 + name_len]).unwrap_or("");
                    let code_size = u32::try_from(code_size).unwrap_or(u32::MAX);
                    let relative_address_at_start = self.cumulative_address;
                    let Some(next_address) = self.cumulative_address.checked_add(code_size) else {
                        continue;
                    };
                    self.cumulative_address = next_address;
                    self.symbols.push(Symbol {
                        address: relative_address_at_start,
                        size: Some(code_size),
                        name: name.to_owned(),
                    });
                    let (start_avma, end_avma) = interpreted_code_range(key, code_size.into());
                    self.interpreted_code_starts.insert(key, start_avma);
                    let (category, js_frame) = jit_category_manager
                        .classify_jit_symbol_with_declarations(
                            name,
                            None,
                            &mut self.declared_categories,
                            profile,
                        );
                    self.lib_mapping_ops.push(
                        raw_jitdump_record.timestamp,
                        LibMappingOp::Add(LibMappingAdd {
                            start_avma,
                            end_avma,
                            relative_address_at_start,
                            info: LibMappingInfo::new_jit_function(
                                self.lib_handle,
                                category,
                                js_frame,
                            ),
                        }),
                    );
                    continue;
                }
                SAMPLY_JIT_INTERPRETED_CODE_FREE => {
                    let body = raw_jitdump_record.body.as_slice();
                    if let Some(start_avma) = read_u64(&body[..])
                        .and_then(|key| self.interpreted_code_starts.remove(&key))
                    {
                        self.lib_mapping_ops.push(
                            raw_jitdump_record.timestamp,
                            LibMappingOp::Remove(LibMappingRemove { start_avma }),
                        );
                    }
                    continue;
                }
                _ => {}
            }
            if raw_jitdump_record.record_type == SAMPLY_JIT_CATEGORY {
                let body = raw_jitdump_record.body.as_slice();
                if let Some(record) =
                    SamplyJitCategoryRecord::parse(raw_jitdump_record.endian, &body)
                {
                    self.declared_categories.declare(
                        record.name_prefix,
                        record.category,
                        (!record.subcategory.is_empty()).then_some(record.subcategory),
                        category_color_from_name(record.color),
                        record.flags & SamplyJitCategoryRecord::FLAG_IS_JS != 0,
                    );
                }
                continue;
            }
            match raw_jitdump_record.parse() {
                Ok(JitDumpRecord::CodeLoad(record)) => {
                    let start_avma = record.code_addr;
                    let code_size = record.code_bytes.len() as u32;
                    let end_avma = start_avma + u64::from(code_size);

                    let relative_address_at_start = self.cumulative_address;
                    // Skip code that doesn't fit into the u32 relative address
                    // space, as samply-symbols' JitDumpIndex does.
                    let Some(next_address) = self.cumulative_address.checked_add(code_size) else {
                        continue;
                    };
                    self.cumulative_address = next_address;

                    let symbol_name = record.function_name.as_slice();
                    let symbol_name = std::str::from_utf8(&symbol_name).unwrap_or("");
                    self.symbols.push(Symbol {
                        address: relative_address_at_start,
                        size: Some(code_size),
                        name: symbol_name.to_owned(),
                    });

                    if should_add_marker {
                        let timestamp =
                            timestamp_converter.convert_time(raw_jitdump_record.timestamp);
                        let symbol_name_handle = profile.handle_for_string(symbol_name);
                        profile.add_marker(
                            self.thread_handle,
                            MarkerTiming::Instant(timestamp),
                            JitFunctionAddMarker(symbol_name_handle),
                        );
                    }

                    let (lib_handle, relative_address_at_start) =
                        if let Some(recycler) = recycler.as_deref_mut() {
                            recycler.recycle(
                                symbol_name,
                                code_size,
                                self.lib_handle,
                                relative_address_at_start,
                            )
                        } else {
                            (self.lib_handle, relative_address_at_start)
                        };

                    let (category, js_frame) = jit_category_manager
                        .classify_jit_symbol_with_declarations(
                            symbol_name,
                            None,
                            &mut self.declared_categories,
                            profile,
                        );
                    self.lib_mapping_ops.push(
                        raw_jitdump_record.timestamp,
                        LibMappingOp::Add(LibMappingAdd {
                            start_avma,
                            end_avma,
                            relative_address_at_start,
                            info: LibMappingInfo::new_jit_function(lib_handle, category, js_frame),
                        }),
                    );
                    // TODO: Add to unwinder so that it can use the code bytes for prologue / epilogue detection
                }
                Ok(JitDumpRecord::CodeMove(record)) => {
                    self.lib_mapping_ops.push(
                        raw_jitdump_record.timestamp,
                        LibMappingOp::Move(LibMappingMove {
                            old_start_avma: record.old_code_addr,
                            new_start_avma: record.new_code_addr,
                            new_end_avma: record.new_code_addr + record.code_size,
                        }),
                    );
                    // TODO: Remove from + add to unwinder
                }
                Ok(JitDumpRecord::CodeUnwindingInfo(_unwinding_info)) => {
                    // TODO: Queue up, and add to unwinder on next CodeLoad
                }
                Ok(JitDumpRecord::CodeClose) => {
                    self.lib_mapping_ops
                        .push(raw_jitdump_record.timestamp, LibMappingOp::Clear);
                    self.close_and_commit_symbol_table(profile);
                    return;
                }
                _ => {}
            }
        }
    }

    fn close_and_commit_symbol_table(&mut self, profile: &mut Profile) {
        if self.reader.is_none() {
            // We're already closed.
            return;
        }

        let symbol_table = SymbolTable::new(std::mem::take(&mut self.symbols));
        profile.set_lib_symbol_table(self.lib_handle, Arc::new(symbol_table));
        self.reader = None;
    }

    pub fn finish(mut self, profile: &mut Profile) -> LibMappingOpQueue {
        self.close_and_commit_symbol_table(profile);
        self.lib_mapping_ops
    }
}

/// `SAMPLY_JIT_CATEGORY`, "SJca" in little endian. Declares the profiler category
/// for JIT functions whose name starts with a prefix. Must come before the
/// JIT_CODE_LOAD records it applies to.
///
/// ```text
/// struct SamplyJitCategoryRecord {
///   /// Bit 0: the rest of the name after the prefix is the name of a JS
///   /// function, and frames of this code should be treated as JS frames.
///   flags: u32,
///   /// NUL-terminated UTF-8 strings.
///   name_prefix: char[],
///   category: char[],
///   /// Empty for no subcategory.
///   subcategory: char[],
///   /// A profiler color name, e.g. "blue", "green", "darkgray".
///   color: char[],
/// }
/// ```
const SAMPLY_JIT_CATEGORY: JitDumpRecordType = JitDumpRecordType(u32::from_le_bytes(*b"SJca"));

struct SamplyJitCategoryRecord<'a> {
    flags: u32,
    name_prefix: &'a str,
    category: &'a str,
    subcategory: &'a str,
    color: &'a str,
}

impl<'a> SamplyJitCategoryRecord<'a> {
    const FLAG_IS_JS: u32 = 1;

    fn parse(endian: Endianness, body: &'a [u8]) -> Option<Self> {
        let flags_bytes: [u8; 4] = body.get(..4)?.try_into().ok()?;
        let flags = match endian {
            Endianness::LittleEndian => u32::from_le_bytes(flags_bytes),
            Endianness::BigEndian => u32::from_be_bytes(flags_bytes),
        };
        let mut strings = body[4..].split(|b| *b == 0).map(std::str::from_utf8);
        let name_prefix = strings.next()?.ok()?;
        let category = strings.next()?.ok()?;
        let subcategory = strings.next()?.ok()?;
        let color = strings.next()?.ok()?;
        Some(Self {
            flags,
            name_prefix,
            category,
            subcategory,
            color,
        })
    }
}
