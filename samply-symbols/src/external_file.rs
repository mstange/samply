use std::collections::HashMap;
use std::sync::Mutex;

use object::read::archive::ArchiveFile;
use object::{File, FileKind, ReadRef};
use yoke::Yoke;
use yoke_derive::Yokeable;

use crate::dwarf::{get_frames, Addr2lineContextData};
use crate::error::Error;
use crate::function_info::{
    function_info_from_details, function_info_from_line_rows, line_rows_in_range, FunctionInfo,
};
use crate::sans_io::{LoadStep, NeedsFiles};
use crate::shared::{
    ExternalFileAddressInFileRef, FileContents, FileContentsWrapper, FileLoadError, FileLocation,
    FileTypes, FrameDebugInfo,
};
use crate::SymbolMapStringInterner;

struct ExternalFileOuter<F: FileContents> {
    file_path: String,
    file_contents: FileContentsWrapper<F>,
    addr2line_context_data: Addr2lineContextData,
}

impl<F: FileContents> ExternalFileOuter<F> {
    pub fn new(file_path: &str, file: F) -> Self {
        let file_contents = FileContentsWrapper::new(file);
        Self {
            file_path: file_path.to_owned(),
            file_contents,
            addr2line_context_data: Addr2lineContextData::new(),
        }
    }

    pub fn file_path(&self) -> &str {
        &self.file_path
    }

    fn make_member_context(
        &self,
        offset_and_size: (u64, u64),
    ) -> Result<ExternalFileMemberContext<'_>, Error> {
        let (start, size) = offset_and_size;
        let data = self.file_contents.range(start, size);
        let object_file = File::parse(data).map_err(Error::MachOHeaderParseError)?;
        self.make_single_context(data, object_file)
    }

    fn make_single_context<'s, R: ReadRef<'s>>(
        &'s self,
        data: R,
        object_file: object::read::File<'s, R>,
    ) -> Result<ExternalFileMemberContext<'s>, Error> {
        use object::{Object, ObjectSymbol};
        let context = self
            .addr2line_context_data
            .make_context(data, &object_file, None, None);
        let symbol_addresses = object_file
            .symbols()
            .filter_map(|symbol| {
                let file_path = symbol.name_bytes().ok()?;
                let address = symbol.address();
                Some((file_path, address))
            })
            .collect();
        let member_context = ExternalFileMemberContext {
            context: context.ok(),
            symbol_addresses,
        };
        Ok(member_context)
    }

    pub fn make_inner(&self) -> Result<ExternalFileInner<'_, F>, Error> {
        let file_kind = FileKind::parse(&self.file_contents)
            .map_err(|_| Error::CouldNotDetermineExternalFileFileKind)?;
        let member_contexts = match file_kind {
            FileKind::MachO32 | FileKind::MachO64 => {
                let data = self.file_contents.full_range();
                let object_file = File::parse(data).map_err(Error::MachOHeaderParseError)?;
                let context = self.make_single_context(data, object_file)?;
                ExternalFileMemberContexts::SingleObject(context)
            }
            FileKind::Archive => {
                let archive = ArchiveFile::parse(&self.file_contents)
                    .map_err(Error::ParseErrorInExternalArchive)?;
                let mut member_ranges = HashMap::new();
                for member in archive.members() {
                    let member = member.map_err(Error::ParseErrorInExternalArchive)?;
                    let file_path = member.name().to_owned();
                    member_ranges.insert(file_path, member.file_range());
                }
                ExternalFileMemberContexts::Archive {
                    member_ranges,
                    contexts: Mutex::new(Vec::new()),
                }
            }
            FileKind::MachOFat32 | FileKind::MachOFat64 => {
                // TODO: Support universal object files, by picking the slice that
                // matches the architecture of the referencing binary. Builds which
                // compile multiple architectures into one .o are rare.
                return Err(Error::UnexpectedExternalFileFileKind(file_kind));
            }
            _ => {
                return Err(Error::UnexpectedExternalFileFileKind(file_kind));
            }
        };
        Ok(ExternalFileInner {
            external_file: self,
            member_contexts,
        })
    }
}

/// The maximum number of archive member contexts which are kept in memory.
///
/// Lookups usually come in address order, and the linker places the functions
/// of each archive member next to each other, so a few members are enough.
const MAX_CACHED_ARCHIVE_MEMBERS: usize = 4;

enum ExternalFileMemberContexts<'a> {
    SingleObject(ExternalFileMemberContext<'a>),
    Archive {
        /// member name -> file range
        member_ranges: HashMap<Vec<u8>, (u64, u64)>,
        /// (member name, context), the most recently used member last.
        /// Holds at most `MAX_CACHED_ARCHIVE_MEMBERS` entries.
        contexts: Mutex<Vec<(String, ExternalFileMemberContext<'a>)>>,
    },
}

#[derive(Yokeable)]
struct ExternalFileInnerWrapper<'a>(Box<dyn ExternalFileInnerTrait + Send + 'a>);

trait ExternalFileInnerTrait {
    fn lookup(
        &self,
        external_file_address: &ExternalFileAddressInFileRef,
        string_interner: &mut SymbolMapStringInterner,
    ) -> Option<Vec<FrameDebugInfo>>;

    fn lookup_function_info(
        &self,
        external_file_address: &ExternalFileAddressInFileRef,
        start_address: u32,
        size: u32,
        string_interner: &mut SymbolMapStringInterner,
    ) -> Option<FunctionInfo>;
}

struct ExternalFileInner<'a, T: FileContents> {
    external_file: &'a ExternalFileOuter<T>,
    member_contexts: ExternalFileMemberContexts<'a>,
}

impl<'a, F: FileContents> ExternalFileInner<'a, F> {
    /// Call `f` with the member context, the symbol name and the offset from the
    /// symbol for `external_file_address`.
    fn with_member_context<T>(
        &self,
        external_file_address: &ExternalFileAddressInFileRef,
        f: impl FnOnce(&ExternalFileMemberContext<'a>, &[u8], u32) -> Option<T>,
    ) -> Option<T> {
        match (&self.member_contexts, external_file_address) {
            (
                ExternalFileMemberContexts::SingleObject(context),
                ExternalFileAddressInFileRef::MachoOsoObject {
                    symbol_name,
                    offset_from_symbol,
                },
            ) => f(context, symbol_name, *offset_from_symbol),
            (
                ExternalFileMemberContexts::Archive {
                    member_ranges,
                    contexts,
                },
                ExternalFileAddressInFileRef::MachoOsoArchive {
                    name_in_archive,
                    symbol_name,
                    offset_from_symbol,
                },
            ) => {
                let mut contexts = contexts.lock().unwrap();
                let context =
                    self.archive_member_context(&mut contexts, member_ranges, name_in_archive)?;
                f(context, symbol_name, *offset_from_symbol)
            }
            (
                ExternalFileMemberContexts::SingleObject(_),
                ExternalFileAddressInFileRef::MachoOsoArchive { .. },
            )
            | (
                ExternalFileMemberContexts::Archive { .. },
                ExternalFileAddressInFileRef::MachoOsoObject { .. },
            )
            | (_, ExternalFileAddressInFileRef::ElfDwo { .. }) => None,
        }
    }

    /// Get the context for the archive member `name_in_archive`, creating it if
    /// needed. Evicts the least recently used member if the cache is full.
    fn archive_member_context<'c>(
        &self,
        contexts: &'c mut Vec<(String, ExternalFileMemberContext<'a>)>,
        member_ranges: &HashMap<Vec<u8>, (u64, u64)>,
        name_in_archive: &str,
    ) -> Option<&'c ExternalFileMemberContext<'a>> {
        match contexts
            .iter()
            .position(|(name, _)| name == name_in_archive)
        {
            Some(index) => {
                let entry = contexts.remove(index);
                contexts.push(entry);
            }
            None => {
                let range = *member_ranges.get(name_in_archive.as_bytes())?;
                let member_context = self.external_file.make_member_context(range).ok()?;
                if contexts.len() >= MAX_CACHED_ARCHIVE_MEMBERS {
                    contexts.remove(0);
                }
                contexts.push((name_in_archive.to_owned(), member_context));
            }
        }
        contexts.last().map(|(_, context)| context)
    }
}

impl<F: FileContents> ExternalFileInnerTrait for ExternalFileInner<'_, F> {
    fn lookup(
        &self,
        external_file_address: &ExternalFileAddressInFileRef,
        string_interner: &mut SymbolMapStringInterner,
    ) -> Option<Vec<FrameDebugInfo>> {
        self.with_member_context(
            external_file_address,
            |context, symbol_name, offset_from_symbol| {
                context.lookup(symbol_name, offset_from_symbol, string_interner)
            },
        )
    }

    fn lookup_function_info(
        &self,
        external_file_address: &ExternalFileAddressInFileRef,
        start_address: u32,
        size: u32,
        string_interner: &mut SymbolMapStringInterner,
    ) -> Option<FunctionInfo> {
        self.with_member_context(external_file_address, |context, symbol_name, _offset| {
            context.lookup_function_info(symbol_name, start_address, size, string_interner)
        })
    }
}

struct ExternalFileMemberContext<'a> {
    context: Option<addr2line::Context<gimli::EndianSlice<'a, gimli::RunTimeEndian>>>,
    symbol_addresses: HashMap<&'a [u8], u64>,
}

impl ExternalFileMemberContext<'_> {
    /// The source info of the function which starts at the symbol `symbol_name` and
    /// is `size` bytes long according to the debug map. `start_address` is the
    /// function's relative address in the referencing binary.
    ///
    /// The size is clamped to the end of the DWARF range which contains the
    /// function start, because debug map sizes include the alignment padding after
    /// the function. If there is no function entry for the symbol but the line
    /// table covers it, the source info is built from the line table, with the
    /// symbol name as the function name.
    pub fn lookup_function_info(
        &self,
        symbol_name: &[u8],
        start_address: u32,
        size: u32,
        string_interner: &mut SymbolMapStringInterner,
    ) -> Option<FunctionInfo> {
        let symbol_address = *self
            .symbol_addresses
            .get(symbol_name)
            .or_else(|| self.lookup_with_llvm_suffix_fallback(symbol_name))?;
        let context = self.context.as_ref()?;
        let mut end = symbol_address + u64::from(size);
        match context
            .find_function_details(symbol_address)
            .skip_all_loads()
        {
            Ok(Some(details)) => {
                if let Some(range) = details
                    .ranges
                    .iter()
                    .find(|range| range.begin <= symbol_address && symbol_address < range.end)
                {
                    end = end.min(range.end);
                }
                function_info_from_details(
                    &details,
                    symbol_address,
                    end,
                    start_address,
                    string_interner,
                )
            }
            _ => {
                // There's no function entry for this symbol, e.g. because it was
                // written in assembly. Use the line table, if it covers the function.
                let rows = line_rows_in_range(context, symbol_address, end);
                function_info_from_line_rows(
                    &String::from_utf8_lossy(symbol_name),
                    &rows,
                    symbol_address,
                    end,
                    start_address,
                    string_interner,
                )
            }
        }
    }

    pub fn lookup(
        &self,
        symbol_name: &[u8],
        offset_from_symbol: u32,
        string_interner: &mut SymbolMapStringInterner,
    ) -> Option<Vec<FrameDebugInfo>> {
        let symbol_address = self
            .symbol_addresses
            .get(symbol_name)
            .or_else(|| self.lookup_with_llvm_suffix_fallback(symbol_name))?;
        let address = symbol_address + offset_from_symbol as u64;
        get_frames(address, self.context.as_ref(), string_interner)
    }

    /// Fallback lookup for when the exact name match fails. ThinLTO / CGU
    /// partitioning adds a `.llvm.<hash>` suffix to promoted local symbols in
    /// .o files, but ld64 strips this suffix from stabs and the symbol table.
    /// If the exact match failed, scan all symbols for one whose name matches
    /// after stripping the suffix, following the same approach as dsymutil:
    /// <https://github.com/llvm/llvm-project/blob/270e7b497ec893a43e60a0db35f10c0153200e38/llvm/tools/dsymutil/MachODebugMapParser.cpp#L741-L752>
    fn lookup_with_llvm_suffix_fallback(&self, symbol_name: &[u8]) -> Option<&u64> {
        self.symbol_addresses.iter().find_map(|(name, addr)| {
            let suffix = name.strip_prefix(symbol_name)?;
            if suffix.starts_with(b".llvm.") {
                Some(addr)
            } else {
                None
            }
        })
    }
}

pub struct ExternalFileSymbolMap<F: FileContents + 'static>(
    Yoke<ExternalFileInnerWrapper<'static>, Box<ExternalFileOuter<F>>>,
);

impl<F: FileContents + 'static> ExternalFileSymbolMap<F> {
    pub fn new(file_path: &str, file: F) -> Result<Self, Error> {
        let outer = ExternalFileOuter::new(file_path, file);
        let inner = Yoke::try_attach_to_cart(
            Box::new(outer),
            |outer| -> Result<ExternalFileInnerWrapper<'_>, Error> {
                let inner = outer.make_inner()?;
                Ok(ExternalFileInnerWrapper(Box::new(inner)))
            },
        )?;
        Ok(Self(inner))
    }

    /// The string which identifies this external file. This is usually an absolute
    /// path.
    pub fn file_path(&self) -> &str {
        self.0.backing_cart().file_path()
    }

    /// Look up the source info of the function at `external_file_address`, which
    /// is `size` bytes long according to the debug map and starts at the relative
    /// address `start_address` in the referencing binary.
    pub(crate) fn lookup_function_info(
        &self,
        external_file_address: &ExternalFileAddressInFileRef,
        start_address: u32,
        size: u32,
        string_interner: &mut SymbolMapStringInterner,
    ) -> Option<FunctionInfo> {
        self.0.get().0.lookup_function_info(
            external_file_address,
            start_address,
            size,
            string_interner,
        )
    }

    /// Look up the debug info for the given [`ExternalFileAddressInFileRef`].
    pub fn lookup(
        &self,
        external_file_address: &ExternalFileAddressInFileRef,
        string_interner: &mut SymbolMapStringInterner,
    ) -> Option<Vec<FrameDebugInfo>> {
        self.0
            .get()
            .0
            .lookup(external_file_address, string_interner)
    }
}

/// State machine that fetches a single external object file and parses it into
/// an `ExternalFileSymbolMap`.
///
/// Mirrors `SymbolManager::load_external_file` without performing any I/O.
pub struct LoadExternalFile<FT: FileTypes> {
    external_file_path: String,
    state: LoadExternalFileState<FT>,
}

enum LoadExternalFileState<FT: FileTypes> {
    NeedFile { location: FT::FL },
    Done(Result<ExternalFileSymbolMap<FT::F>, Error>),
    Poisoned,
}

impl<FT: FileTypes> LoadExternalFile<FT> {
    pub fn new(debug_file_location: &FT::FL, external_file_path: &str) -> Result<Self, Error> {
        let location = debug_file_location
            .location_for_external_object_file(external_file_path)
            .ok_or(Error::FileLocationRefusedExternalObjectLocation)?;
        Ok(Self {
            external_file_path: external_file_path.to_owned(),
            state: LoadExternalFileState::NeedFile { location },
        })
    }

    pub fn finish(self) -> Result<ExternalFileSymbolMap<FT::F>, Error> {
        match self.state {
            LoadExternalFileState::Done(result) => result,
            _ => panic!("LoadExternalFile::finish called before reaching Done"),
        }
    }
}

impl<FT: FileTypes> NeedsFiles<FT> for LoadExternalFile<FT> {
    fn poll(&self) -> LoadStep<'_, FT::FL> {
        match &self.state {
            LoadExternalFileState::NeedFile { location } => LoadStep::NeedFile {
                location,
                required: true,
            },
            LoadExternalFileState::Done(_) => LoadStep::Done,
            LoadExternalFileState::Poisoned => unreachable!("invalid LoadExternalFile state"),
        }
    }

    fn provide(&mut self, result: Result<FT::F, FileLoadError>) {
        let _location = match std::mem::replace(&mut self.state, LoadExternalFileState::Poisoned) {
            LoadExternalFileState::NeedFile { location } => location,
            _ => panic!("LoadExternalFile::provide called when not awaiting a file"),
        };
        let parsed = match result {
            Ok(file) => ExternalFileSymbolMap::new(&self.external_file_path, file),
            Err(e) => Err(Error::OpenFile(self.external_file_path.clone(), e)),
        };
        self.state = LoadExternalFileState::Done(parsed);
    }
}
