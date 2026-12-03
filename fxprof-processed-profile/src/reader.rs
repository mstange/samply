//! Reads profiles back that this crate wrote, see [`Profile::from_slice`].
//!
//! This is not a general reader for the processed profile format. It
//! accepts what [`Profile::to_writer`] writes, in the format version that
//! this crate writes, and returns an error for much of what it would never
//! write. Profiles from other tools may happen to work.

use std::collections::hash_map::Entry;
use std::fmt;
use std::marker::PhantomData;

use debugid::DebugId;
use json_slabs::{ParsedFile, SlabPlaceholder, SlabPrimitive, SlabType, MAGIC};
use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
use serde::de::{DeserializeOwned, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::category::{InternalCategory, SubcategoryIndex};
use crate::counters::Counter;
use crate::fast_hash_map::FastHashMap;
use crate::frame_table::{
    InternalFrame, InternalFrameVariant, NativeFrameData, FLAG_HAS_ADDRESS, FLAG_HAS_COLUMN,
    FLAG_HAS_LINE, FLAG_HAS_NATIVE_SYMBOL, FLAG_IS_INLINED,
};
use crate::func_table::{
    FLAG_HAS_COLUMN as FUNC_FLAG_HAS_COLUMN, FLAG_HAS_LINE as FUNC_FLAG_HAS_LINE,
    FLAG_HAS_SOURCE as FUNC_FLAG_HAS_SOURCE, FLAG_IS_JS as FUNC_FLAG_IS_JS,
    FLAG_IS_RELEVANT_FOR_JS as FUNC_FLAG_IS_RELEVANT_FOR_JS,
};
use crate::markers::MarkerFieldValueConsumer;
use crate::process::Process;
use crate::thread::Thread;
use crate::{
    CategoryColor, CategoryHandle, CounterDisplayConfig, CounterGraphType, CounterTooltipCo2,
    CounterTooltipDataSource, CounterTooltipFormat, CounterTooltipRow, CounterTooltipScale,
    CounterTooltipUnit, CpuDelta, DynamicSchemaMarker, DynamicSchemaMarkerField,
    DynamicSchemaMarkerFieldFormat, DynamicSchemaMarkerGraph, DynamicSchemaMarkerSchema,
    FrameFlags, GraphColor, LibraryInfo, MarkerFieldPIICategory, MarkerFlowFieldFormat,
    MarkerGraphType, MarkerLocations, MarkerNumberFieldFormat, MarkerStringFieldFormat,
    MarkerTiming, MarkerTypeHandle, PlatformSpecificReferenceTimestamp, ProcessHandle, Profile,
    ReferenceTimestamp, SamplingInterval, SourceLocation, StackHandle, StringHandle,
    SubcategoryHandle, ThreadHandle, TimelineUnit, Timestamp, WeightType,
};

/// The version of the processed profile format that this crate writes, and
/// the only one that it reads.
pub(crate) const PROCESSED_PROFILE_VERSION: u32 = 75;

/// An error from [`Profile::from_slice`].
#[derive(Debug)]
pub enum ProfileReadError {
    /// The JSON is malformed, or doesn't have the structure that this crate writes.
    Json(serde_json::Error),
    /// The JsonSlabs container is malformed.
    JsonSlabs(json_slabs::DecodeError),
    /// The profile has a different `meta.preprocessedProfileVersion` than the
    /// one this crate writes.
    UnsupportedVersion(u32),
    /// The profile has contents that this crate would not have written.
    Unexpected(String),
}

impl fmt::Display for ProfileReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(e) => write!(f, "Could not parse the profile JSON: {e}"),
            Self::JsonSlabs(e) => write!(f, "Could not parse the JsonSlabs container: {e}"),
            Self::UnsupportedVersion(v) => write!(
                f,
                "The profile has format version {v}, but only version \
                 {PROCESSED_PROFILE_VERSION} is supported"
            ),
            Self::Unexpected(s) => write!(f, "Unexpected profile contents: {s}"),
        }
    }
}

impl std::error::Error for ProfileReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(e) => Some(e),
            Self::JsonSlabs(e) => Some(e),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for ProfileReadError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

impl From<json_slabs::DecodeError> for ProfileReadError {
    fn from(e: json_slabs::DecodeError) -> Self {
        Self::JsonSlabs(e)
    }
}

impl From<json_slabs::ParseError> for ProfileReadError {
    fn from(e: json_slabs::ParseError) -> Self {
        Self::JsonSlabs(e.into())
    }
}

type Result<T> = std::result::Result<T, ProfileReadError>;

fn unexpected<T>(msg: impl Into<String>) -> Result<T> {
    Err(ProfileReadError::Unexpected(msg.into()))
}

impl Profile {
    /// Reads a profile that [`Profile::to_writer`] wrote, in either
    /// [`ProfileFormat`](crate::ProfileFormat). The format is detected from
    /// the contents.
    ///
    /// Only profiles written by the same version of this crate are
    /// supported. Older profiles are not upgraded, and profiles from other
    /// tools may be rejected even if they are valid. In particular, this
    /// returns an error if the profile's format version differs from the one
    /// this crate writes.
    ///
    /// Writing the returned profile produces the same output again. Some
    /// state that the profile doesn't contain is not restored: library
    /// mappings, library symbol tables from [`Profile::set_lib_symbol_table`],
    /// and the names that main threads had in addition to their process name.
    /// So frames for absolute addresses can't be resolved to libraries in the
    /// returned profile, but [`Profile::native_frame_addresses_per_library`]
    /// and [`Profile::make_symbolicated_profile`] work as for the original.
    pub fn from_slice(bytes: &[u8]) -> std::result::Result<Profile, ProfileReadError> {
        if bytes.starts_with(&MAGIC) {
            let file = ParsedFile::parse(bytes)?;
            let root = file.root_json_bytes();
            check_version(root)?;
            let raw: RawProfile = serde_json::from_slice(root)?;
            build_profile(raw, &Slabs(Some(file)))
        } else {
            check_version(bytes)?;
            let raw: RawProfile = serde_json::from_slice(bytes)?;
            build_profile(raw, &Slabs(None))
        }
    }
}

/// Checks the version before the rest, so that profiles of other versions
/// get a clear error rather than whatever doesn't parse first.
fn check_version(json: &[u8]) -> Result<()> {
    #[derive(Deserialize)]
    struct VersionOnly {
        meta: VersionMeta,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct VersionMeta {
        preprocessed_profile_version: u32,
    }
    let v: VersionOnly = serde_json::from_slice(json)?;
    match v.meta.preprocessed_profile_version {
        PROCESSED_PROFILE_VERSION => Ok(()),
        other => Err(ProfileReadError::UnsupportedVersion(other)),
    }
}

/// Either a value of type `T`, which must be a JSON array, or, in JsonSlabs
/// files, a reference to the slab that contains it.
enum MaybeSlab<T> {
    Inline(T),
    Slab(SlabPlaceholder),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for MaybeSlab<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct MaybeSlabVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for MaybeSlabVisitor<T> {
            type Value = MaybeSlab<T>;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an array or a slab reference")
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                T::deserialize(SeqAccessDeserializer::new(seq)).map(MaybeSlab::Inline)
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct SlabRef {
                    #[serde(rename = "$s")]
                    index: usize,
                }
                let r = SlabRef::deserialize(MapAccessDeserializer::new(map))?;
                Ok(MaybeSlab::Slab(SlabPlaceholder(r.index)))
            }
        }

        d.deserialize_any(MaybeSlabVisitor(PhantomData))
    }
}

type Column<T> = MaybeSlab<Vec<T>>;

/// The slabs of a JsonSlabs file, or `None` for a JSON file.
struct Slabs<'a>(Option<ParsedFile<'a>>);

impl Slabs<'_> {
    fn file(&self, p: SlabPlaceholder) -> Result<&ParsedFile<'_>> {
        match &self.0 {
            Some(file) => Ok(file),
            None => unexpected(format!("slab reference {} in a JSON file", p.0)),
        }
    }

    fn column<T: SlabPrimitive>(&self, c: Column<T>) -> Result<Vec<T>> {
        match c {
            MaybeSlab::Inline(v) => Ok(v),
            MaybeSlab::Slab(p) => Ok(self.file(p)?.read(p)?),
        }
    }

    /// For columns that are written as `u8` or as `u16`, depending on their values.
    fn u8_or_u16_column(&self, c: Column<u16>) -> Result<Vec<u16>> {
        match c {
            MaybeSlab::Slab(p) if self.file(p)?.slab_at(p)?.slab_type == SlabType::Uint8 => {
                let v: Vec<u8> = self.file(p)?.read(p)?;
                Ok(v.into_iter().map(u16::from).collect())
            }
            c => self.column(c),
        }
    }

    fn json<T: DeserializeOwned>(&self, v: MaybeSlab<T>) -> Result<T> {
        match v {
            MaybeSlab::Inline(v) => Ok(v),
            MaybeSlab::Slab(p) => Ok(serde_json::from_slice(
                self.file(p)?.read_subjson_bytes(p)?,
            )?),
        }
    }
}

#[derive(Deserialize)]
struct RawProfile {
    meta: RawMeta,
    libs: Vec<RawLib>,
    shared: RawShared,
    threads: MaybeSlab<Vec<RawThread>>,
    counters: Vec<RawCounter>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMeta {
    categories: Vec<RawCategory>,
    interval: f64,
    product: String,
    oscpu: Option<String>,
    sample_units: RawSampleUnits,
    start_time: f64,
    start_time_as_clock_monotonic_nanoseconds_since_boot: Option<u64>,
    start_time_as_mach_absolute_time_nanoseconds: Option<u64>,
    start_time_as_query_performance_counter_value: Option<u64>,
    symbolicated: bool,
    marker_schema: Vec<RawMarkerSchema>,
    #[serde(default)]
    initial_visible_threads: Vec<usize>,
    #[serde(default)]
    initial_selected_threads: Vec<usize>,
}

#[derive(Deserialize)]
struct RawSampleUnits {
    time: String,
}

#[derive(Deserialize)]
struct RawCategory {
    name: String,
    color: String,
    subcategories: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMarkerSchema {
    name: String,
    display: Vec<String>,
    chart_label: Option<String>,
    tooltip_label: Option<String>,
    table_label: Option<String>,
    description: Option<String>,
    fields: Vec<RawMarkerField>,
    #[serde(default)]
    graphs: Vec<RawMarkerGraph>,
}

#[derive(Deserialize)]
struct RawMarkerField {
    key: String,
    #[serde(default)]
    label: String,
    format: String,
    #[serde(default, rename = "containsPII")]
    contains_pii: Vec<String>,
}

#[derive(Deserialize)]
struct RawMarkerGraph {
    key: String,
    #[serde(rename = "type")]
    graph_type: String,
    color: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLib {
    name: String,
    path: String,
    debug_name: String,
    debug_path: String,
    breakpad_id: String,
    code_id: Option<String>,
    arch: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawShared {
    stack_table: RawStackTable,
    frame_table: RawFrameTable,
    func_table: RawFuncTable,
    native_symbols: RawNativeSymbols,
    sources: RawSources,
    string_array: MaybeSlab<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStackTable {
    length: usize,
    prefix_offset: Column<i32>,
    frame: Column<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFrameTable {
    length: usize,
    flags: Column<u8>,
    func: Column<i32>,
    category: Column<u8>,
    subcategory: Column<u16>,
    line: Column<i32>,
    column: Column<i32>,
    address: Column<u32>,
    lib: Column<i32>,
    native_symbol: Column<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFuncTable {
    length: usize,
    flags: Column<u8>,
    name: Column<i32>,
    source: Column<i32>,
    line_number: Column<i32>,
    column_number: Column<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNativeSymbols {
    length: usize,
    address: Column<u32>,
    function_size: Column<i32>,
    lib_index: Column<i32>,
    name: Column<i32>,
}

#[derive(Deserialize)]
struct RawSources {
    length: usize,
    filename: Vec<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawThread {
    name: String,
    is_main_thread: bool,
    pid: String,
    process_name: String,
    process_shutdown_time: Option<f64>,
    process_startup_time: f64,
    register_time: f64,
    tid: String,
    unregister_time: Option<f64>,
    show_markers_in_timeline: bool,
    samples: RawSamples,
    native_allocations: Option<RawNativeAllocations>,
    markers: RawMarkers,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSamples {
    length: usize,
    weight_type: String,
    stack: Vec<Option<u32>>,
    weight: Vec<i32>,
    #[serde(rename = "threadCPUDelta")]
    thread_cpu_delta: Vec<u64>,
    time_deltas: Column<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNativeAllocations {
    length: usize,
    time: Column<f64>,
    weight: Vec<i64>,
    stack: Vec<Option<u32>>,
    memory_address: Vec<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMarkers {
    length: usize,
    category: Vec<u8>,
    data: Vec<Map<String, Value>>,
    end_time: Column<f64>,
    name: Vec<u32>,
    phase: Vec<u8>,
    start_time: Column<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCounter {
    category: String,
    name: String,
    description: String,
    main_thread_index: usize,
    pid: String,
    samples: RawCounterSamples,
    display: RawCounterDisplay,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCounterSamples {
    length: usize,
    count: Vec<f64>,
    number: Vec<u32>,
    time_deltas: Column<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCounterDisplay {
    graph_type: String,
    unit: String,
    color: String,
    marker_schema_location: Option<String>,
    sort_weight: i32,
    label: String,
    tooltip_rows: Vec<RawTooltipRow>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTooltipRow {
    #[serde(rename = "type")]
    row_type: String,
    source: Option<String>,
    format: Option<RawTooltipFormat>,
    label: Option<String>,
    label_key: Option<String>,
    #[serde(default)]
    requires_preview_selection: bool,
}

#[derive(Deserialize)]
struct RawTooltipFormat {
    unit: String,
    co2: Option<String>,
    scale: Option<String>,
}

fn parse_enum<T>(parse: impl Fn(&str) -> Option<T>, s: &str, what: &str) -> Result<T> {
    match parse(s) {
        Some(v) => Ok(v),
        None => unexpected(format!("unknown {what} {s:?}")),
    }
}

fn get<T: Copy>(
    v: &[T],
    index: impl TryInto<usize> + Copy + fmt::Display,
    what: &str,
) -> Result<T> {
    match index.try_into().ok().and_then(|i| v.get(i)) {
        Some(v) => Ok(*v),
        None => unexpected(format!("{what} index {index} out of range")),
    }
}

fn check_len(actual: usize, expected: usize, what: &str) -> Result<()> {
    if actual == expected {
        Ok(())
    } else {
        unexpected(format!("{what} has {actual} values, expected {expected}"))
    }
}

/// The inverse of [`Timestamp::as_millis_f64`]: rounding recovers the integer
/// nanoseconds that this crate wrote.
fn millis_to_nanos(ms: f64) -> u64 {
    (ms * 1_000_000.0).round() as u64
}

fn timestamp(ms: f64) -> Timestamp {
    Timestamp::from_nanos_since_reference(millis_to_nanos(ms))
}

/// The inverse of `write_timestamps_as_deltas`.
fn timestamps_from_deltas(deltas: Vec<f64>) -> Vec<Timestamp> {
    let mut nanos = 0u64;
    deltas
        .into_iter()
        .map(|delta| {
            nanos += millis_to_nanos(delta);
            Timestamp::from_nanos_since_reference(nanos)
        })
        .collect()
}

/// Records a pid or tid string like "123" or "123.2", as written by
/// `Profile::make_unique_pid_or_tid`, so that ids added after reading get
/// new suffixes.
fn note_used_id(map: &mut FastHashMap<u32, u32>, id: &str) -> Result<()> {
    let (number, next_suffix) = match id.split_once('.') {
        None => (id, 1),
        Some((number, suffix)) => match suffix.parse::<u32>() {
            Ok(suffix) => (number, suffix + 1),
            Err(_) => return unexpected(format!("pid or tid {id:?}")),
        },
    };
    let Ok(number) = number.parse::<u32>() else {
        return unexpected(format!("pid or tid {id:?}"));
    };
    let entry = map.entry(number).or_insert(0);
    *entry = (*entry).max(next_suffix);
    Ok(())
}

struct FuncInfo {
    name: StringHandle,
    file_path: Option<StringHandle>,
    start_line: Option<u32>,
    start_col: Option<u32>,
    flags: FrameFlags,
}

#[derive(Clone, Copy)]
enum FieldValue {
    String(StringHandle),
    Number(f64),
    Flow(u64),
}

struct ReadMarker {
    marker_type: MarkerTypeHandle,
    name: StringHandle,
    values: Vec<FieldValue>,
}

impl DynamicSchemaMarker for ReadMarker {
    fn marker_type(&self, _profile: &mut Profile) -> MarkerTypeHandle {
        self.marker_type
    }

    fn name(&self, _profile: &mut Profile) -> StringHandle {
        self.name
    }

    fn push_field_values(&self, consumer: &mut impl MarkerFieldValueConsumer) {
        for value in &self.values {
            match *value {
                FieldValue::String(s) => consumer.consume_string_field(s),
                FieldValue::Number(n) => consumer.consume_number_field(n),
                FieldValue::Flow(f) => consumer.consume_flow_field(f),
            }
        }
    }
}

fn build_profile(raw: RawProfile, slabs: &Slabs) -> Result<Profile> {
    let RawProfile {
        meta,
        libs,
        shared,
        threads,
        counters,
    } = raw;

    let mut profile = Profile::new(
        &meta.product,
        ReferenceTimestamp::from_millis_since_unix_epoch(meta.start_time),
        SamplingInterval::from_nanos(millis_to_nanos(meta.interval)),
    );
    if let Some(os_name) = &meta.oscpu {
        profile.set_os_name(os_name);
    }
    profile.timeline_unit = match meta.sample_units.time.as_str() {
        "ms" => TimelineUnit::Milliseconds,
        "bytes" => TimelineUnit::Bytes,
        other => return unexpected(format!("time unit {other:?}")),
    };
    profile.platform_specific_reference_timestamp = match (
        meta.start_time_as_clock_monotonic_nanoseconds_since_boot,
        meta.start_time_as_mach_absolute_time_nanoseconds,
        meta.start_time_as_query_performance_counter_value,
    ) {
        (None, None, None) => None,
        (Some(v), None, None) => {
            Some(PlatformSpecificReferenceTimestamp::ClockMonotonicNanosecondsSinceBoot(v))
        }
        (None, Some(v), None) => {
            Some(PlatformSpecificReferenceTimestamp::MachAbsoluteTimeNanoseconds(v))
        }
        (None, None, Some(v)) => {
            Some(PlatformSpecificReferenceTimestamp::QueryPerformanceCounterValue(v))
        }
        _ => return unexpected("more than one platform-specific start time"),
    };
    profile.symbolicated = meta.symbolicated;

    read_categories(&mut profile, meta.categories)?;

    let strings: Vec<String> = slabs.json(shared.string_array)?;
    let string_handles: Vec<StringHandle> = strings
        .iter()
        .map(|s| profile.shared_data.string_table.index_for_string(s))
        .collect();
    let string = |index: u32| get(&string_handles, index, "string");

    let mut lib_indexes = Vec::with_capacity(libs.len());
    for lib in libs {
        let Ok(debug_id) = DebugId::from_breakpad(&lib.breakpad_id) else {
            return unexpected(format!("breakpad id {:?}", lib.breakpad_id));
        };
        let handle = profile.add_lib(LibraryInfo {
            name: lib.name,
            debug_name: lib.debug_name,
            path: lib.path,
            debug_path: lib.debug_path,
            debug_id,
            code_id: lib.code_id,
            arch: lib.arch,
        });
        let index = profile
            .global_libs
            .index_for_used_lib(handle, &mut profile.shared_data.string_table);
        lib_indexes.push(index);
    }

    let ns = shared.native_symbols;
    let addresses = slabs.column(ns.address)?;
    let function_sizes = slabs.column(ns.function_size)?;
    let ns_libs = slabs.column(ns.lib_index)?;
    let ns_names = slabs.column(ns.name)?;
    check_len(addresses.len(), ns.length, "nativeSymbols.address")?;
    check_len(
        function_sizes.len(),
        ns.length,
        "nativeSymbols.functionSize",
    )?;
    check_len(ns_libs.len(), ns.length, "nativeSymbols.libIndex")?;
    check_len(ns_names.len(), ns.length, "nativeSymbols.name")?;
    let mut native_symbol_indexes = Vec::with_capacity(ns.length);
    for i in 0..ns.length {
        let lib = get(&lib_indexes, ns_libs[i], "lib")?;
        let name = get(&string_handles, ns_names[i], "string")?;
        let size = match function_sizes[i] {
            -1 => None,
            size => Some(size as u32),
        };
        native_symbol_indexes.push(profile.shared_data.native_symbols.symbol_index_for_symbol(
            lib,
            addresses[i],
            size,
            name,
        ));
    }

    let sources = shared.sources;
    check_len(sources.filename.len(), sources.length, "sources.filename")?;
    let source_files = sources
        .filename
        .iter()
        .map(|&f| string(f))
        .collect::<Result<Vec<_>>>()?;

    let funcs = read_funcs(shared.func_table, slabs, &string_handles, &source_files)?;

    let ft = shared.frame_table;
    let flags = slabs.column(ft.flags)?;
    let func = slabs.column(ft.func)?;
    let category = slabs.column(ft.category)?;
    let subcategory = slabs.u8_or_u16_column(ft.subcategory)?;
    let line = slabs.column(ft.line)?;
    let column = slabs.column(ft.column)?;
    let address = slabs.column(ft.address)?;
    let lib = slabs.column(ft.lib)?;
    let native_symbol = slabs.column(ft.native_symbol)?;
    for (len, what) in [
        (flags.len(), "flags"),
        (func.len(), "func"),
        (category.len(), "category"),
        (subcategory.len(), "subcategory"),
        (line.len(), "line"),
        (column.len(), "column"),
        (address.len(), "address"),
        (lib.len(), "lib"),
        (native_symbol.len(), "nativeSymbol"),
    ] {
        check_len(len, ft.length, &format!("frameTable.{what}"))?;
    }
    let category_count = profile.categories.len();
    let mut frame_handles = Vec::with_capacity(ft.length);
    for i in 0..ft.length {
        let flags = flags[i];
        let f = match usize::try_from(func[i]).ok().and_then(|f| funcs.get(f)) {
            Some(f) => f,
            None => return unexpected(format!("func index {} out of range", func[i])),
        };
        if usize::from(category[i]) >= category_count {
            return unexpected(format!("category {} out of range", category[i]));
        }
        let variant = if flags & FLAG_HAS_ADDRESS != 0 {
            let native_symbol = if flags & FLAG_HAS_NATIVE_SYMBOL != 0 {
                Some(get(
                    &native_symbol_indexes,
                    native_symbol[i],
                    "native symbol",
                )?)
            } else {
                None
            };
            InternalFrameVariant::Native(NativeFrameData {
                lib: get(&lib_indexes, lib[i], "lib")?,
                native_symbol,
                relative_address: address[i],
                // Only whether the depth is zero is written, and nothing
                // depends on more than that.
                inline_depth: u16::from(flags & FLAG_IS_INLINED != 0),
            })
        } else {
            InternalFrameVariant::Label
        };
        let frame = InternalFrame {
            name: f.name,
            variant,
            subcategory: SubcategoryHandle(
                CategoryHandle(category[i]),
                SubcategoryIndex(subcategory[i]),
            ),
            source_location: SourceLocation {
                file_path: f.file_path,
                line: (flags & FLAG_HAS_LINE != 0).then_some(line[i] as u32),
                col: (flags & FLAG_HAS_COLUMN != 0).then_some(column[i] as u32),
                function_start_line: f.start_line,
                function_start_col: f.start_col,
            },
            flags: f.flags,
        };
        frame_handles.push(profile.shared_data.frame_index_for_frame(frame));
    }

    let st = shared.stack_table;
    let prefix_offset = slabs.column(st.prefix_offset)?;
    let stack_frame = slabs.column(st.frame)?;
    check_len(prefix_offset.len(), st.length, "stackTable.prefixOffset")?;
    check_len(stack_frame.len(), st.length, "stackTable.frame")?;
    let mut stack_handles: Vec<StackHandle> = Vec::with_capacity(st.length);
    for i in 0..st.length {
        let prefix = match prefix_offset[i] {
            0 => None,
            offset if offset > 0 && offset as usize <= i => {
                Some(stack_handles[i - offset as usize])
            }
            offset => return unexpected(format!("stack prefix offset {offset} at index {i}")),
        };
        let frame = get(&frame_handles, stack_frame[i], "frame")?;
        stack_handles.push(profile.shared_data.stack_index_for_stack(prefix, frame));
    }
    let stack = |index: Option<u32>| -> Result<Option<StackHandle>> {
        index.map(|i| get(&stack_handles, i, "stack")).transpose()
    };

    let threads: Vec<RawThread> = slabs.json(threads)?;

    // The marker schemas in the profile don't say which category their
    // markers have, but every marker does.
    let mut category_for_marker_type: FastHashMap<&str, u8> = FastHashMap::default();
    for thread in &threads {
        let markers = &thread.markers;
        for (data, &category) in markers.data.iter().zip(&markers.category) {
            if let Some(Value::String(type_name)) = data.get("type") {
                category_for_marker_type
                    .entry(type_name)
                    .or_insert(category);
            }
        }
    }
    let mut marker_types: FastHashMap<String, MarkerTypeHandle> = FastHashMap::default();
    for schema in meta.marker_schema {
        let category = category_for_marker_type
            .get(schema.name.as_str())
            .copied()
            .unwrap_or(0);
        if usize::from(category) >= category_count {
            return unexpected(format!("marker category {category} out of range"));
        }
        let name = schema.name.clone();
        let handle = profile.register_marker_type(read_marker_schema(schema, category)?);
        if marker_types.insert(name.clone(), handle).is_some() {
            return unexpected(format!("duplicate marker schema {name:?}"));
        }
        profile.static_schema_marker_types.insert(name, handle);
    }
    drop(category_for_marker_type);

    let mut processes: FastHashMap<String, ProcessHandle> = FastHashMap::default();
    for t in threads {
        let process = match processes.entry(t.pid.clone()) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                note_used_id(&mut profile.used_pids, &t.pid)?;
                let handle = ProcessHandle(profile.processes.len());
                let mut process =
                    Process::new(&t.process_name, t.pid, timestamp(t.process_startup_time));
                if let Some(end) = t.process_shutdown_time {
                    process.set_end_time(timestamp(end));
                }
                profile.processes.push(process);
                *entry.insert(handle)
            }
        };

        note_used_id(&mut profile.used_tids, &t.tid)?;
        let thread_handle = ThreadHandle(profile.threads.len());
        let mut thread = Thread::new(
            process,
            t.tid.clone(),
            timestamp(t.register_time),
            t.is_main_thread,
        );
        // Main threads are written with their process's name, and unnamed
        // threads with a name made from their tid.
        if t.is_main_thread || t.name != format!("Thread <{}>", t.tid) {
            thread.set_name(&t.name);
        }
        if let Some(end) = t.unregister_time {
            thread.set_end_time(timestamp(end));
        }
        thread.set_show_markers_in_timeline(t.show_markers_in_timeline);

        let s = t.samples;
        thread.set_samples_weight_type(parse_enum(
            WeightType::from_json_str,
            &s.weight_type,
            "weight type",
        )?);
        let times = timestamps_from_deltas(slabs.column(s.time_deltas)?);
        check_len(times.len(), s.length, "samples.timeDeltas")?;
        check_len(s.stack.len(), s.length, "samples.stack")?;
        check_len(s.weight.len(), s.length, "samples.weight")?;
        check_len(s.thread_cpu_delta.len(), s.length, "samples.threadCPUDelta")?;
        for (((time, sample_stack), cpu_delta), weight) in times
            .into_iter()
            .zip(s.stack)
            .zip(s.thread_cpu_delta)
            .zip(s.weight)
        {
            thread.add_sample(
                time,
                stack(sample_stack)?,
                CpuDelta::from_micros(cpu_delta),
                weight,
            );
        }

        if let Some(a) = t.native_allocations {
            let times = slabs.column(a.time)?;
            check_len(times.len(), a.length, "nativeAllocations.time")?;
            check_len(a.stack.len(), a.length, "nativeAllocations.stack")?;
            check_len(a.weight.len(), a.length, "nativeAllocations.weight")?;
            check_len(
                a.memory_address.len(),
                a.length,
                "nativeAllocations.memoryAddress",
            )?;
            for (((time, sample_stack), address), size) in times
                .into_iter()
                .zip(a.stack)
                .zip(a.memory_address)
                .zip(a.weight)
            {
                thread.add_allocation_sample(timestamp(time), stack(sample_stack)?, address, size);
            }
        }

        profile.threads.push(thread);
        profile.processes[process.0].add_thread(thread_handle, t.is_main_thread);

        let m = t.markers;
        let start_times = slabs.column(m.start_time)?;
        let end_times = slabs.column(m.end_time)?;
        check_len(m.category.len(), m.length, "markers.category")?;
        check_len(m.data.len(), m.length, "markers.data")?;
        check_len(m.name.len(), m.length, "markers.name")?;
        check_len(m.phase.len(), m.length, "markers.phase")?;
        check_len(start_times.len(), m.length, "markers.startTime")?;
        check_len(end_times.len(), m.length, "markers.endTime")?;
        for (i, data) in m.data.into_iter().enumerate() {
            let type_name = match data.get("type") {
                Some(Value::String(type_name)) => type_name,
                _ => return unexpected("marker data without a type"),
            };
            let Some(&marker_type) = marker_types.get(type_name) else {
                return unexpected(format!("marker type {type_name:?} has no schema"));
            };
            let fields: Vec<(String, DynamicSchemaMarkerFieldFormat)> = profile.marker_schemas
                [marker_type.0]
                .fields()
                .iter()
                .map(|f| (f.key.clone(), f.format.clone()))
                .collect();
            let mut values = Vec::with_capacity(fields.len());
            for (key, format) in fields {
                let value = data.get(&key);
                let value = match (format, value) {
                    (
                        DynamicSchemaMarkerFieldFormat::String(MarkerStringFieldFormat::String),
                        Some(Value::Number(n)),
                    ) => n.as_u64().map(|i| string(i as u32).map(FieldValue::String)),
                    (DynamicSchemaMarkerFieldFormat::String(_), Some(Value::String(s))) => {
                        Some(Ok(FieldValue::String(profile.handle_for_string(s))))
                    }
                    (DynamicSchemaMarkerFieldFormat::Number(_), Some(Value::Number(n))) => {
                        n.as_f64().map(|n| Ok(FieldValue::Number(n)))
                    }
                    (DynamicSchemaMarkerFieldFormat::Flow(_), Some(Value::Number(n))) => {
                        n.as_u64().map(|i| {
                            let s = &strings[string(i as u32)?.as_u32() as usize];
                            match u64::from_str_radix(s, 16) {
                                Ok(flow) if s.len() == 16 => Ok(FieldValue::Flow(flow)),
                                _ => unexpected(format!("flow id {s:?}")),
                            }
                        })
                    }
                    _ => None,
                };
                match value {
                    Some(value) => values.push(value?),
                    None => {
                        return unexpected(format!(
                            "marker field {key:?} of type {type_name:?} is missing or has the \
                             wrong type"
                        ))
                    }
                }
            }
            let marker_stack = match data.get("cause") {
                None => None,
                Some(cause) => match cause.get("stack").and_then(Value::as_u64) {
                    Some(s) => stack(Some(s as u32))?,
                    None => return unexpected("marker cause without a stack"),
                },
            };
            let timing = match m.phase[i] {
                0 => MarkerTiming::Instant(timestamp(start_times[i])),
                1 => MarkerTiming::Interval(timestamp(start_times[i]), timestamp(end_times[i])),
                2 => MarkerTiming::IntervalStart(timestamp(start_times[i])),
                3 => MarkerTiming::IntervalEnd(timestamp(end_times[i])),
                phase => return unexpected(format!("marker phase {phase}")),
            };
            let marker = ReadMarker {
                marker_type,
                name: string(m.name[i])?,
                values,
            };
            let handle = profile.add_marker(thread_handle, timing, marker);
            if marker_stack.is_some() {
                profile.set_marker_stack(thread_handle, handle, marker_stack);
            }
        }
    }

    for c in counters {
        let Some(thread) = profile.threads.get(c.main_thread_index) else {
            return unexpected(format!(
                "counter thread {} out of range",
                c.main_thread_index
            ));
        };
        let mut counter = Counter::new(
            &c.name,
            &c.category,
            read_counter_display(c.display)?,
            &c.description,
            thread.process(),
            &c.pid,
        );
        let s = c.samples;
        let times = timestamps_from_deltas(slabs.column(s.time_deltas)?);
        check_len(times.len(), s.length, "counter timeDeltas")?;
        check_len(s.count.len(), s.length, "counter count")?;
        check_len(s.number.len(), s.length, "counter number")?;
        for ((time, count), number) in times.into_iter().zip(s.count).zip(s.number) {
            counter.add_sample(time, count, number);
        }
        profile.counters.push(counter);
    }

    for (list, indexes) in [
        (
            &mut profile.initial_visible_threads,
            meta.initial_visible_threads,
        ),
        (
            &mut profile.initial_selected_threads,
            meta.initial_selected_threads,
        ),
    ] {
        for index in indexes {
            if index >= profile.threads.len() {
                return unexpected(format!("initial thread {index} out of range"));
            }
            list.push(ThreadHandle(index));
        }
    }

    Ok(profile)
}

fn read_categories(profile: &mut Profile, categories: Vec<RawCategory>) -> Result<()> {
    profile.categories.clear();
    for c in categories {
        let color = parse_enum(CategoryColor::from_json_str, &c.color, "category color")?;
        let mut category = InternalCategory::new(&c.name, color);
        let mut subcategories = c.subcategories.iter();
        if subcategories.next().map(String::as_str) != Some("Other") {
            return unexpected(format!(
                "category {:?} doesn't start with the subcategory \"Other\"",
                c.name
            ));
        }
        for (i, subcategory) in subcategories.enumerate() {
            if usize::from(category.index_for_subcategory(subcategory).0) != i + 1 {
                return unexpected(format!("duplicate subcategory {subcategory:?}"));
            }
        }
        if !profile.categories.insert(category) {
            return unexpected(format!("duplicate category {:?}", c.name));
        }
    }
    if profile.categories.is_empty() || profile.categories.len() > 256 {
        return unexpected(format!("{} categories", profile.categories.len()));
    }
    Ok(())
}

fn read_funcs(
    ft: RawFuncTable,
    slabs: &Slabs,
    string_handles: &[StringHandle],
    source_files: &[StringHandle],
) -> Result<Vec<FuncInfo>> {
    let flags = slabs.column(ft.flags)?;
    let name = slabs.column(ft.name)?;
    let source = slabs.column(ft.source)?;
    let line = slabs.column(ft.line_number)?;
    let column = slabs.column(ft.column_number)?;
    check_len(flags.len(), ft.length, "funcTable.flags")?;
    check_len(name.len(), ft.length, "funcTable.name")?;
    check_len(source.len(), ft.length, "funcTable.source")?;
    check_len(line.len(), ft.length, "funcTable.lineNumber")?;
    check_len(column.len(), ft.length, "funcTable.columnNumber")?;
    (0..ft.length)
        .map(|i| {
            let f = flags[i];
            let mut frame_flags = FrameFlags::empty();
            if f & FUNC_FLAG_IS_JS != 0 {
                frame_flags |= FrameFlags::IS_JS;
            }
            if f & FUNC_FLAG_IS_RELEVANT_FOR_JS != 0 {
                frame_flags |= FrameFlags::IS_RELEVANT_FOR_JS;
            }
            let file_path = if f & FUNC_FLAG_HAS_SOURCE != 0 {
                Some(get(source_files, source[i], "source")?)
            } else {
                None
            };
            Ok(FuncInfo {
                name: get(string_handles, name[i], "string")?,
                file_path,
                start_line: (f & FUNC_FLAG_HAS_LINE != 0).then_some(line[i] as u32),
                start_col: (f & FUNC_FLAG_HAS_COLUMN != 0).then_some(column[i] as u32),
                flags: frame_flags,
            })
        })
        .collect()
}

fn read_marker_schema(schema: RawMarkerSchema, category: u8) -> Result<DynamicSchemaMarkerSchema> {
    let mut locations = MarkerLocations::empty();
    for location in &schema.display {
        locations |= match location.as_str() {
            "marker-chart" => MarkerLocations::MARKER_CHART,
            "marker-table" => MarkerLocations::MARKER_TABLE,
            "timeline-overview" => MarkerLocations::TIMELINE_OVERVIEW,
            "timeline-memory" => MarkerLocations::TIMELINE_MEMORY,
            "timeline-ipc" => MarkerLocations::TIMELINE_IPC,
            "timeline-fileio" => MarkerLocations::TIMELINE_FILEIO,
            "timeline-network" => MarkerLocations::TIMELINE_NETWORK,
            other => return unexpected(format!("marker display location {other:?}")),
        };
    }
    let fields = schema
        .fields
        .into_iter()
        .map(|f| {
            let format = if let Some(format) = MarkerStringFieldFormat::from_json_str(&f.format) {
                DynamicSchemaMarkerFieldFormat::String(format)
            } else if let Some(format) = MarkerNumberFieldFormat::from_json_str(&f.format) {
                DynamicSchemaMarkerFieldFormat::Number(format)
            } else if let Some(format) = MarkerFlowFieldFormat::from_json_str(&f.format) {
                DynamicSchemaMarkerFieldFormat::Flow(format)
            } else {
                return unexpected(format!("marker field format {:?}", f.format));
            };
            let contains_pii = f
                .contains_pii
                .iter()
                .map(|p| parse_enum(MarkerFieldPIICategory::from_json_str, p, "PII category"))
                .collect::<Result<_>>()?;
            Ok(DynamicSchemaMarkerField {
                key: f.key,
                label: f.label,
                format,
                contains_pii,
            })
        })
        .collect::<Result<_>>()?;
    let graphs = schema
        .graphs
        .into_iter()
        .map(|g| {
            Ok(DynamicSchemaMarkerGraph {
                key: g.key,
                graph_type: parse_enum(
                    MarkerGraphType::from_json_str,
                    &g.graph_type,
                    "graph type",
                )?,
                color: g
                    .color
                    .map(|c| parse_enum(GraphColor::from_json_str, &c, "graph color"))
                    .transpose()?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(DynamicSchemaMarkerSchema {
        type_name: schema.name,
        category: CategoryHandle(category),
        description: schema.description,
        locations,
        chart_label: schema.chart_label,
        tooltip_label: schema.tooltip_label,
        table_label: schema.table_label,
        fields,
        graphs,
    })
}

fn read_counter_display(d: RawCounterDisplay) -> Result<CounterDisplayConfig> {
    let tooltip_rows = d
        .tooltip_rows
        .into_iter()
        .map(|row| match row.row_type.as_str() {
            "separator" => Ok(CounterTooltipRow::Separator),
            "value" => {
                let (Some(source), Some(format), Some(label)) = (row.source, row.format, row.label)
                else {
                    return unexpected("incomplete counter tooltip row");
                };
                Ok(CounterTooltipRow::Value {
                    source: parse_enum(
                        CounterTooltipDataSource::from_json_str,
                        &source,
                        "tooltip data source",
                    )?,
                    format: CounterTooltipFormat {
                        unit: parse_enum(CounterTooltipUnit::from_json_str, &format.unit, "unit")?,
                        co2: format
                            .co2
                            .map(|c| parse_enum(CounterTooltipCo2::from_json_str, &c, "co2"))
                            .transpose()?,
                        scale: format
                            .scale
                            .map(|s| parse_enum(CounterTooltipScale::from_json_str, &s, "scale"))
                            .transpose()?,
                    },
                    label,
                    label_key: row.label_key,
                    requires_preview_selection: row.requires_preview_selection,
                })
            }
            other => unexpected(format!("counter tooltip row type {other:?}")),
        })
        .collect::<Result<_>>()?;
    Ok(CounterDisplayConfig {
        graph_type: parse_enum(CounterGraphType::from_json_str, &d.graph_type, "graph type")?,
        unit: d.unit,
        color: parse_enum(GraphColor::from_json_str, &d.color, "graph color")?,
        marker_schema_location: d.marker_schema_location,
        sort_weight: d.sort_weight,
        label: d.label,
        tooltip_rows,
    })
}
