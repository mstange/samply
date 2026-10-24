//! Types and helpers for getting the full source info of a function, as opposed to
//! the frames for a single address.
//!
//! The per-function representation is a tree of [`SourcePosition`]s plus a list of
//! [`CodeRange`]s, each of which points at the innermost source position for its
//! instructions. The parent chain of that position describes the inline stack.

use std::collections::HashMap;

use gimli::{EndianSlice, RunTimeEndian};

use crate::shared::ExternalFileAddressRef;
use crate::SymbolMapStringInterner;
use crate::{FunctionNameHandle, SourceFilePathHandle};

/// The source info of one function, in relative address space (i.e. relative to
/// the image base address).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionInfo {
    /// The start address of the function, relative to the image base address.
    pub start_address: u32,
    /// The size of the function in bytes.
    pub size: u32,
    /// The source positions. A position's `parent` always has a lower index than
    /// the position itself, so position 0 is always an outermost position.
    pub source_positions: Vec<SourcePosition>,
    /// Sorted by `offset`. Entry `i` covers the instructions from `offset_i` up to
    /// `offset_{i+1}`, or up to the end of the function for the last entry.
    pub code_ranges: Vec<CodeRange>,
}

/// A range of instructions within a function, see [`FunctionInfo::code_ranges`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeRange {
    /// The start offset of this range, relative to the function start address.
    pub offset: u32,
    /// The index of the innermost source position for this range in
    /// [`FunctionInfo::source_positions`], or `None` if this range has no
    /// debug info.
    pub source_position: Option<u32>,
}

/// A location in the source code, within a specific function.
///
/// A source position which is referenced as another position's `parent` describes
/// the call site of an inlined call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourcePosition {
    /// The index of the caller's source position (the call site), or `None` if
    /// this position is in the outermost function.
    pub parent: Option<u32>,
    /// The raw (mangled, if available) name of the function containing this
    /// position. Unlike the function names in [`FrameDebugInfo`](crate::FrameDebugInfo),
    /// this name is not demangled.
    pub function_name: Option<FunctionNameHandle>,
    /// The source file path.
    pub file: Option<SourceFilePathHandle>,
    /// The 1-based line number.
    pub line: Option<u32>,
    /// The 1-based column number.
    pub column: Option<u32>,
}

/// The result of a function info lookup.
#[derive(Debug, Clone)]
pub enum FunctionInfoLookupResult {
    /// The function info is available.
    Available(FunctionInfo),
    /// The debug info for the function is in an external file, which needs to be
    /// loaded first.
    External(ExternalFileAddressRef),
}

/// Identifies which function a source position is in: the outer function, or an
/// inlined call (by index into `FunctionDetails::inlined_functions`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Frame {
    Outer,
    Inlined(usize),
}

/// (parent, frame, file, line, column)
type SourcePositionKey<'s> = (
    Option<u32>,
    Frame,
    Option<&'s str>,
    Option<u32>,
    Option<u32>,
);

struct SourcePositionInterner<'s, 'i, 'a> {
    positions: Vec<SourcePosition>,
    index: HashMap<SourcePositionKey<'s>, u32>,
    strings: &'i mut SymbolMapStringInterner<'a>,
}

impl<'s> SourcePositionInterner<'s, '_, '_> {
    fn intern(
        &mut self,
        parent: Option<u32>,
        frame: Frame,
        function_name: Option<&str>,
        location: Option<&addr2line::Location<'s>>,
    ) -> u32 {
        let file = location.and_then(|l| l.file);
        let line = location.and_then(|l| l.line);
        let column = location.and_then(|l| l.column).filter(|c| *c != 0);
        let key = (parent, frame, file, line, column);
        if let Some(index) = self.index.get(&key) {
            return *index;
        }
        let index = self.positions.len() as u32;
        self.positions.push(SourcePosition {
            parent,
            function_name: function_name.map(|name| self.strings.intern_owned(name).into()),
            file: file.map(|file| self.strings.intern_owned(file).into()),
            line,
            column,
        });
        self.index.insert(key, index);
        index
    }
}

/// Convert the addr2line details for a function into a [`FunctionInfo`], for the
/// address range `start..end` (in the address space of the debug info).
/// `start_address` is the relative address that corresponds to `start`.
pub(crate) fn function_info_from_details(
    details: &addr2line::FunctionDetails<'_, EndianSlice<'_, RunTimeEndian>>,
    start: u64,
    end: u64,
    start_address: u32,
    strings: &mut SymbolMapStringInterner,
) -> Option<FunctionInfo> {
    let outer_name = details
        .name
        .as_ref()
        .map(|name| name.name.to_string_lossy());
    build_function_info(
        outer_name.as_deref(),
        &details.lines,
        &details.inlined_functions,
        start,
        end,
        start_address,
        strings,
    )
}

/// Build a [`FunctionInfo`] from line rows alone, for code which has line
/// information but no function entry in the debug info, such as functions written
/// in assembly. All source positions are in the function `function_name`.
///
/// Returns `None` if no row overlaps `start..end`.
pub(crate) fn function_info_from_line_rows(
    function_name: &str,
    rows: &[addr2line::LineRowDetails<'_>],
    start: u64,
    end: u64,
    start_address: u32,
    strings: &mut SymbolMapStringInterner,
) -> Option<FunctionInfo> {
    if !rows
        .iter()
        .any(|row| row.address < end && row.address + row.size > start)
    {
        return None;
    }
    let no_inlined_functions: &[addr2line::InlinedFunctionDetails<
        '_,
        EndianSlice<'_, RunTimeEndian>,
    >] = &[];
    build_function_info(
        Some(function_name),
        rows,
        no_inlined_functions,
        start,
        end,
        start_address,
        strings,
    )
}

/// Return the line rows which overlap `start..end`, clipped to that range and
/// sorted by address.
pub(crate) fn line_rows_in_range<'ctx>(
    context: &'ctx addr2line::Context<EndianSlice<'_, RunTimeEndian>>,
    start: u64,
    end: u64,
) -> Vec<addr2line::LineRowDetails<'ctx>> {
    let Ok(iter) = context.find_location_range(start, end) else {
        return Vec::new();
    };
    let mut rows: Vec<_> = iter
        .filter_map(|(address, size, location)| {
            let row_start = address.max(start);
            let row_end = address.saturating_add(size).min(end);
            (row_start < row_end).then_some(addr2line::LineRowDetails {
                address: row_start,
                size: row_end - row_start,
                location,
            })
        })
        .collect();
    rows.sort_by_key(|row| row.address);
    rows.dedup_by_key(|row| row.address);
    rows
}

fn build_function_info<'s>(
    outer_name: Option<&str>,
    lines: &[addr2line::LineRowDetails<'s>],
    inlined_functions: &[addr2line::InlinedFunctionDetails<'s, EndianSlice<'_, RunTimeEndian>>],
    start: u64,
    end: u64,
    start_address: u32,
    strings: &mut SymbolMapStringInterner,
) -> Option<FunctionInfo> {
    // FunctionInfo has u32 sizes and offsets, which can't describe functions of
    // 4 GiB or more.
    let size = u32::try_from(end.checked_sub(start)?).ok()?;
    // Inlined ranges grouped by depth, each group sorted by address, so that we can
    // find the inline stack at an address with one binary search per depth.
    let mut ranges_by_depth: Vec<Vec<(gimli::Range, usize)>> = Vec::new();
    for (index, inlined) in inlined_functions.iter().enumerate() {
        if ranges_by_depth.len() <= inlined.call_depth {
            ranges_by_depth.resize_with(inlined.call_depth + 1, Vec::new);
        }
        for range in &inlined.ranges {
            if range.begin < end && range.end > start {
                ranges_by_depth[inlined.call_depth].push((*range, index));
            }
        }
    }
    for ranges in &mut ranges_by_depth {
        ranges.sort_unstable_by_key(|(range, _)| range.begin);
    }

    // Every address at which the inline stack or the line row may change.
    let mut boundaries = vec![start];
    for row in lines {
        boundaries.push(row.address);
        boundaries.push(row.address + row.size);
    }
    for ranges in &ranges_by_depth {
        for (range, _) in ranges {
            boundaries.push(range.begin);
            boundaries.push(range.end);
        }
    }
    boundaries.retain(|b| *b >= start && *b < end);
    boundaries.sort_unstable();
    boundaries.dedup();

    let mut interner = SourcePositionInterner {
        positions: Vec::new(),
        index: HashMap::new(),
        strings,
    };
    let inlined_names: Vec<_> = inlined_functions
        .iter()
        .map(|inlined| {
            inlined
                .name
                .as_ref()
                .map(|name| name.name.to_string_lossy())
        })
        .collect();
    let mut code_ranges: Vec<CodeRange> = Vec::new();
    let mut chain = Vec::new();

    for address in boundaries {
        let row = match lines.binary_search_by_key(&address, |row| row.address) {
            Ok(i) => Some(&lines[i]),
            Err(0) => None,
            Err(i) => Some(&lines[i - 1]),
        }
        .filter(|row| address < row.address + row.size);

        // Find the chain of inlined calls containing `address`, outermost first.
        chain.clear();
        for ranges in &ranges_by_depth {
            let found = ranges.binary_search_by(|(range, _)| {
                if address < range.begin {
                    std::cmp::Ordering::Greater
                } else if address >= range.end {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            });
            let Ok(i) = found else { break };
            let index = ranges[i].1;
            // Stop at inconsistent debug info, where the found call isn't a child of
            // the previously found call.
            if inlined_functions[index].parent != chain.last().copied() {
                break;
            }
            chain.push(index);
        }

        let source_position = if row.is_none() && chain.is_empty() {
            None
        } else {
            let leaf_location = row.map(|row| &row.location);
            // Each position is the location within its function: the call site of the
            // next deeper inlined call, or the leaf location for the innermost frame.
            let call_site = |index: usize| &inlined_functions[index].call_location;
            let outer_location = chain.first().map(|i| call_site(*i));
            let mut parent = interner.intern(
                None,
                Frame::Outer,
                outer_name,
                outer_location.or(leaf_location),
            );
            for (depth, index) in chain.iter().enumerate() {
                let location = chain.get(depth + 1).map(|i| call_site(*i));
                parent = interner.intern(
                    Some(parent),
                    Frame::Inlined(*index),
                    inlined_names[*index].as_deref(),
                    location.or(leaf_location),
                );
            }
            Some(parent)
        };

        if code_ranges.last().map(|r| r.source_position) != Some(source_position) {
            code_ranges.push(CodeRange {
                offset: (address - start) as u32,
                source_position,
            });
        }
    }

    Some(FunctionInfo {
        start_address,
        size,
        source_positions: interner.positions,
        code_ranges,
    })
}

#[cfg(test)]
mod tests {
    use addr2line::{
        FunctionDetails, FunctionName, InlinedFunctionDetails, LineRowDetails, Location,
    };

    use super::*;
    use crate::SymbolMapGeneration;

    fn name(s: &'static str) -> Option<FunctionName<EndianSlice<'static, RunTimeEndian>>> {
        Some(FunctionName {
            name: EndianSlice::new(s.as_bytes(), RunTimeEndian::Little),
            language: None,
        })
    }

    fn row(address: u64, size: u64, file: &'static str, line: u32) -> LineRowDetails<'static> {
        LineRowDetails {
            address,
            size,
            location: Location {
                file: Some(file),
                line: Some(line),
                column: None,
            },
        }
    }

    fn inlined(
        func: &'static str,
        parent: Option<usize>,
        call_depth: usize,
        call_file: &'static str,
        call_line: u32,
        range: std::ops::Range<u64>,
    ) -> InlinedFunctionDetails<'static, EndianSlice<'static, RunTimeEndian>> {
        InlinedFunctionDetails {
            dw_die_offset: gimli::UnitOffset(0),
            name: name(func),
            parent,
            call_depth,
            call_location: Location {
                file: Some(call_file),
                line: Some(call_line),
                column: None,
            },
            ranges: vec![gimli::Range {
                begin: range.start,
                end: range.end,
            }],
        }
    }

    fn new_interner() -> SymbolMapStringInterner<'static> {
        SymbolMapStringInterner::new(SymbolMapGeneration::new())
    }

    /// Formats the inline stack of each code range as "func@file:line" entries,
    /// outermost first.
    fn stacks(info: &FunctionInfo, strings: &SymbolMapStringInterner) -> Vec<(u32, String)> {
        let resolve = |handle: crate::symbol_map_string_interner::SymbolMapStringHandle| {
            strings.resolve(handle).unwrap().into_owned()
        };
        info.code_ranges
            .iter()
            .map(|range| {
                let mut frames = Vec::new();
                let mut position = range.source_position;
                while let Some(index) = position {
                    let pos = &info.source_positions[index as usize];
                    frames.push(format!(
                        "{}@{}:{}",
                        resolve(pos.function_name.unwrap().into()),
                        resolve(pos.file.unwrap().into()),
                        pos.line.unwrap()
                    ));
                    position = pos.parent;
                }
                frames.reverse();
                (range.offset, frames.join(" > "))
            })
            .collect()
    }

    #[test]
    fn builds_source_position_tree() {
        // outer: 0x100..0x120, with inlined call `a` at 0x108..0x118 (called from
        // f.c:10), which itself contains the inlined call `b` at 0x10c..0x110
        // (called from a.h:3).
        let details = FunctionDetails {
            dw_die_offset: gimli::UnitOffset(0),
            name: name("outer"),
            ranges: vec![gimli::Range {
                begin: 0x100,
                end: 0x120,
            }],
            inlined_functions: vec![
                inlined("a", None, 0, "f.c", 10, 0x108..0x118),
                inlined("b", Some(0), 1, "a.h", 3, 0x10c..0x110),
            ],
            lines: vec![
                row(0x100, 8, "f.c", 9),
                row(0x108, 4, "a.h", 2),
                row(0x10c, 4, "b.h", 7),
                row(0x110, 8, "a.h", 4),
                row(0x118, 8, "f.c", 11),
            ],
        };

        let mut strings = new_interner();
        let info =
            function_info_from_details(&details, 0x100, 0x120, 0x1100, &mut strings).unwrap();
        assert_eq!((info.start_address, info.size), (0x1100, 0x20));
        assert_eq!(
            stacks(&info, &strings),
            vec![
                (0x0, "outer@f.c:9".to_string()),
                (0x8, "outer@f.c:10 > a@a.h:2".to_string()),
                (0xc, "outer@f.c:10 > a@a.h:3 > b@b.h:7".to_string()),
                (0x10, "outer@f.c:10 > a@a.h:4".to_string()),
                (0x18, "outer@f.c:11".to_string()),
            ]
        );
        // The call site position of `a` is shared by all ranges inside `a`.
        let parent_of = |offset: u32| {
            let range = info
                .code_ranges
                .iter()
                .find(|r| r.offset == offset)
                .unwrap();
            info.source_positions[range.source_position.unwrap() as usize].parent
        };
        assert_eq!(parent_of(0x8), parent_of(0x10));

        // Restricting the range clips the code ranges, with offsets relative to the
        // new start.
        let info =
            function_info_from_details(&details, 0x10c, 0x114, 0x110c, &mut strings).unwrap();
        assert_eq!(
            stacks(&info, &strings),
            vec![
                (0x0, "outer@f.c:10 > a@a.h:3 > b@b.h:7".to_string()),
                (0x4, "outer@f.c:10 > a@a.h:4".to_string()),
            ]
        );
    }

    #[test]
    fn ranges_without_debug_info() {
        let details = FunctionDetails {
            dw_die_offset: gimli::UnitOffset(0),
            name: name("outer"),
            ranges: vec![gimli::Range {
                begin: 0x0,
                end: 0x10,
            }],
            inlined_functions: vec![],
            lines: vec![row(0x0, 4, "f.c", 1), row(0x8, 8, "f.c", 2)],
        };
        let info =
            function_info_from_details(&details, 0x0, 0x10, 0x0, &mut new_interner()).unwrap();
        assert_eq!(
            info.code_ranges,
            vec![
                CodeRange {
                    offset: 0x0,
                    source_position: Some(0)
                },
                CodeRange {
                    offset: 0x4,
                    source_position: None
                },
                CodeRange {
                    offset: 0x8,
                    source_position: Some(1)
                },
            ]
        );
    }

    #[test]
    fn function_info_from_rows() {
        let rows = vec![row(0x10, 4, "asm.s", 7), row(0x14, 8, "asm.s", 8)];
        let mut strings = new_interner();
        let info =
            function_info_from_line_rows("asm_fn", &rows, 0x10, 0x18, 0x10, &mut strings).unwrap();
        // The second row is clipped to the end of the function.
        assert_eq!(
            stacks(&info, &strings),
            vec![
                (0x0, "asm_fn@asm.s:7".to_string()),
                (0x4, "asm_fn@asm.s:8".to_string()),
            ]
        );
        // No rows in the range: no source info.
        assert!(
            function_info_from_line_rows("asm_fn", &rows, 0x20, 0x30, 0x20, &mut strings).is_none()
        );
    }

    #[test]
    fn functions_of_4_gib_or_more_are_rejected() {
        let details = FunctionDetails {
            dw_die_offset: gimli::UnitOffset(0),
            name: name("huge"),
            ranges: vec![gimli::Range {
                begin: 0x0,
                end: 0x1_0000_0010,
            }],
            inlined_functions: vec![],
            lines: vec![row(0x0, 4, "f.c", 1)],
        };
        let info =
            function_info_from_details(&details, 0x0, 0x1_0000_0010, 0x0, &mut new_interner());
        assert!(info.is_none());
    }
}
