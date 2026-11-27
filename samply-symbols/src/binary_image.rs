use debugid::DebugId;
use linux_perf_data::jitdump::{JitDumpHeader, JitDumpReader};
use linux_perf_data::linux_perf_event_reader::RawData;
use object::read::pe::{ImageNtHeaders, ImageOptionalHeader, PeFile, PeFile32, PeFile64};
use object::{FileKind, Object, ReadRef};
use samply_debugid::{CodeId, ElfBuildId, PeCodeId};
use samply_object::{code_id_for_object, debug_id_for_object, relative_address_base};

use crate::error::Error;
use crate::jitdump::{self, debug_id_and_code_id_for_jitdump, JitDumpIndex};
use crate::macho::{self, DyldCacheFileData, DyldCacheLoad, MachOData, MachOFatArchiveMemberData};
use crate::sans_io::{LoadStep, NeedsFiles};
use crate::shared::{
    FileContents, FileContentsCursor, FileContentsWrapper, FileLoadError, FileTypes, LibraryInfo,
    MultiArchDisambiguator, RangeReadRef,
};

#[derive(thiserror::Error, Debug)]
pub enum CodeByteReadingError {
    #[error("The requested address was not found in any section in the binary.")]
    AddressNotFound,

    #[error("object parse error: {0}")]
    ObjectParseError(#[from] object::Error),

    #[error("Could not read the requested address range from the section (might be out of bounds or the section might not have any bytes in the file)")]
    ByteRangeNotInSection,

    #[error("Could not read the requested address range from the file: {0}")]
    FileIO(#[from] FileLoadError),
}

pub struct BinaryImage<F: FileContents + 'static> {
    inner: BinaryImageInner<F>,
    info: LibraryInfo,
}

impl<F: FileContents + 'static> BinaryImage<F> {
    fn new(
        inner: BinaryImageInner<F>,
        name: Option<String>,
        path: Option<String>,
    ) -> Result<Self, Error> {
        let info = inner.make_library_info(name, path)?;
        Ok(Self { inner, info })
    }

    pub fn library_info(&self) -> LibraryInfo {
        self.info.clone()
    }

    pub fn debug_name(&self) -> Option<&str> {
        self.info.debug_name.as_deref()
    }

    pub fn debug_id(&self) -> Option<DebugId> {
        self.info.debug_id
    }

    pub fn debug_path(&self) -> Option<&str> {
        self.info.debug_path.as_deref()
    }

    pub fn name(&self) -> Option<&str> {
        self.info.name.as_deref()
    }

    pub fn code_id(&self) -> Option<CodeId> {
        self.info.code_id.clone()
    }

    pub fn path(&self) -> Option<&str> {
        self.info.path.as_deref()
    }

    pub fn arch(&self) -> Option<&str> {
        self.info.arch.as_deref()
    }

    pub fn make_object(
        &self,
    ) -> Option<object::File<'_, RangeReadRef<'_, &'_ FileContentsWrapper<F>>>> {
        self.inner
            .make_object()
            .expect("We already parsed this before, why is it not parsing now?")
    }

    pub fn read_bytes_at_relative_address(
        &self,
        start_address: u32,
        size: u32,
    ) -> Result<&[u8], CodeByteReadingError> {
        self.inner
            .read_bytes_at_relative_address(start_address, size)
    }
}

enum BinaryImageInner<F: FileContents + 'static> {
    Normal(FileContentsWrapper<F>, FileKind),
    MemberOfFatArchive(MachOFatArchiveMemberData<F>, FileKind),
    MemberOfDyldSharedCache(DyldCacheFileData<F>),
    JitDump(FileContentsWrapper<F>, Box<JitDumpIndex>),
}

impl<F: FileContents> BinaryImageInner<F> {
    fn make_library_info(
        &self,
        name: Option<String>,
        path: Option<String>,
    ) -> Result<LibraryInfo, Error> {
        let (debug_id, code_id, debug_path, debug_name, arch) = match self {
            BinaryImageInner::Normal(file, file_kind) => {
                let data = file.full_range();
                let object = object::File::parse(data)
                    .map_err(|e| Error::ObjectParseError(*file_kind, e))?;
                let debug_id = debug_id_for_object(&object);
                match file_kind {
                    FileKind::Pe32 | FileKind::Pe64 => {
                        let (code_id, debug_path, debug_name) =
                            if let Ok(pe) = PeFile64::parse(file) {
                                pe_info(&pe).into_tuple()
                            } else if let Ok(pe) = PeFile32::parse(file) {
                                pe_info(&pe).into_tuple()
                            } else {
                                (None, None, None)
                            };
                        let arch =
                            object_arch_to_string(object.architecture()).map(ToOwned::to_owned);
                        (debug_id, code_id, debug_path, debug_name, arch)
                    }
                    FileKind::MachO32 | FileKind::MachO64 => {
                        let macho_data = MachOData::new(file, 0, *file_kind == FileKind::MachO64);
                        let code_id = code_id_for_object(&object);
                        let arch = macho_data.get_arch().map(ToOwned::to_owned);
                        let (debug_path, debug_name) = (path.clone(), name.clone());
                        (debug_id, code_id, debug_path, debug_name, arch)
                    }
                    _ => {
                        let code_id = code_id_for_object(&object);
                        let (debug_path, debug_name) = (path.clone(), name.clone());
                        let arch =
                            object_arch_to_string(object.architecture()).map(ToOwned::to_owned);
                        (debug_id, code_id, debug_path, debug_name, arch)
                    }
                }
            }
            BinaryImageInner::MemberOfFatArchive(member, file_kind) => {
                let data = member.data();
                let object = object::File::parse(data)
                    .map_err(|e| Error::ObjectParseError(*file_kind, e))?;
                let debug_id = debug_id_for_object(&object);
                let code_id = code_id_for_object(&object);
                let (debug_path, debug_name) = (path.clone(), name.clone());
                let arch = member.arch();
                (debug_id, code_id, debug_path, debug_name, arch)
            }
            BinaryImageInner::MemberOfDyldSharedCache(dyld_cache_file_data) => {
                let (obj, macho_data) = dyld_cache_file_data.make_object()?.into_parts();
                let debug_id = debug_id_for_object(&obj);
                let code_id = code_id_for_object(&obj);
                let (debug_path, debug_name) = (path.clone(), name.clone());
                let arch = macho_data.get_arch().map(ToOwned::to_owned);
                (debug_id, code_id, debug_path, debug_name, arch)
            }
            BinaryImageInner::JitDump(file, _index) => {
                let header_bytes = file
                    .read_bytes_at(0, JitDumpHeader::SIZE as u64)
                    .map_err(|e| Error::FileReading(path.clone().unwrap_or_default(), e))?;
                let header = JitDumpHeader::parse(RawData::Single(header_bytes))
                    .map_err(Error::JitDumpParsing)?;
                let (debug_id, code_id_bytes) = debug_id_and_code_id_for_jitdump(
                    header.pid,
                    header.timestamp,
                    header.elf_machine_arch,
                );
                let code_id = CodeId::ElfBuildId(ElfBuildId::from_bytes(&code_id_bytes));
                let (debug_path, debug_name) = (path.clone(), name.clone());
                let arch =
                    elf_machine_arch_to_string(header.elf_machine_arch).map(ToOwned::to_owned);
                (Some(debug_id), Some(code_id), debug_path, debug_name, arch)
            }
        };
        let info = LibraryInfo {
            debug_id,
            debug_name,
            debug_path,
            name,
            code_id,
            path,
            arch,
        };
        Ok(info)
    }

    fn make_object(
        &self,
    ) -> Result<Option<object::File<'_, RangeReadRef<'_, &'_ FileContentsWrapper<F>>>>, Error> {
        match self {
            BinaryImageInner::Normal(file, file_kind) => {
                let obj = object::File::parse(file.full_range())
                    .map_err(|e| Error::ObjectParseError(*file_kind, e))?;
                Ok(Some(obj))
            }
            BinaryImageInner::MemberOfFatArchive(member, file_kind) => {
                let obj = object::File::parse(member.data())
                    .map_err(|e| Error::ObjectParseError(*file_kind, e))?;
                Ok(Some(obj))
            }
            BinaryImageInner::MemberOfDyldSharedCache(dyld_cache_file_data) => {
                let (obj, _) = dyld_cache_file_data.make_object()?.into_parts();
                Ok(Some(obj))
            }
            BinaryImageInner::JitDump(_file, _index) => Ok(None),
        }
    }

    /// Shortens the size as needed to fit in the section.
    pub fn read_bytes_at_relative_address(
        &self,
        start_address: u32,
        size: u32,
    ) -> Result<&[u8], CodeByteReadingError> {
        let object = match self.make_object().expect("We've succeeded before") {
            Some(obj) => obj,
            None => {
                // No object. This must be JITDUMP.
                if let BinaryImageInner::JitDump(data, index) = self {
                    let (entry_index, _symbol_address, offset_from_symbol) = index
                        .lookup_relative_address(start_address)
                        .ok_or(CodeByteReadingError::AddressNotFound)?;
                    let entry = &index.entries[entry_index];
                    let offset_from_symbol = u64::from(offset_from_symbol);
                    let symbol_code_bytes_len = entry.code_bytes_len;
                    let remaining_bytes_after_start_address =
                        symbol_code_bytes_len - offset_from_symbol;
                    let size = (size as u64).min(remaining_bytes_after_start_address);
                    let start_offset = entry.code_bytes_offset + offset_from_symbol;
                    return Ok(data.read_bytes_at(start_offset, size)?);
                } else {
                    panic!()
                }
            }
        };

        // Translate start_address from a "relative address" into an
        // SVMA ("stated virtual memory address").
        let image_base = relative_address_base(&object);
        let start_svma = image_base + u64::from(start_address);

        // Find the section and segment which contains our start_svma.
        use object::{ObjectSection, ObjectSegment};
        let (section, section_end_svma) = object
            .sections()
            .find_map(|section| {
                let section_start_svma = section.address();
                let section_end_svma = section_start_svma.checked_add(section.size())?;
                if !(section_start_svma..section_end_svma).contains(&start_svma) {
                    return None;
                }

                Some((section, section_end_svma))
            })
            .ok_or(CodeByteReadingError::AddressNotFound)?;

        let segment = object.segments().find(|segment| {
            let segment_start_svma = segment.address();
            if let Some(segment_end_svma) = segment_start_svma.checked_add(segment.size()) {
                (segment_start_svma..segment_end_svma).contains(&start_svma)
            } else {
                false
            }
        });

        let max_read_len = section_end_svma - start_svma;
        let read_len = u64::from(size).min(max_read_len);

        // Now read the instruction bytes from the file.
        let bytes = if let Some(segment) = segment {
            segment
                .data_range(start_svma, read_len)?
                .ok_or(CodeByteReadingError::ByteRangeNotInSection)?
        } else {
            // We don't have a segment, try reading via the section.
            // We hit this path with synthetic .so files created by `perf inject --jit`;
            // those only have sections, no segments (i.e. no ELF LOAD commands).
            // For regular files, we prefer to read the data via the segment, because
            // the segment is more likely to have correct file offset information.
            // Specifically, incorrect section file offset information was observed in
            // the arm64e dyld cache on macOS 13.0.1, FB11929250.
            section
                .data_range(start_svma, read_len)?
                .ok_or(CodeByteReadingError::ByteRangeNotInSection)?
        };
        Ok(bytes)
    }
}

struct PeInfo {
    code_id: CodeId,
    pdb_path: Option<String>,
    pdb_name: Option<String>,
}

impl PeInfo {
    pub fn into_tuple(self) -> (Option<CodeId>, Option<String>, Option<String>) {
        (Some(self.code_id), self.pdb_path, self.pdb_name)
    }
}

fn pe_info<'a, Pe: ImageNtHeaders, R: ReadRef<'a>>(pe: &PeFile<'a, Pe, R>) -> PeInfo {
    // The code identifier consists of the `time_date_stamp` field id the COFF header, followed by
    // the `size_of_image` field in the optional header. If the optional PE header is not present,
    // this identifier is `None`.
    let header = pe.nt_headers();
    let timestamp = header
        .file_header()
        .time_date_stamp
        .get(object::LittleEndian);
    let image_size = header.optional_header().size_of_image();
    let code_id = CodeId::PeCodeId(PeCodeId {
        timestamp,
        image_size,
    });

    let pdb_path: Option<String> = pe.pdb_info().ok().and_then(|pdb_info| {
        let pdb_path = std::str::from_utf8(pdb_info?.path()).ok()?;
        Some(pdb_path.to_string())
    });

    let pdb_name = pdb_path
        .as_deref()
        .map(|pdb_path| match pdb_path.rsplit_once(['/', '\\']) {
            Some((_base, file_name)) => file_name.to_string(),
            None => pdb_path.to_string(),
        });

    PeInfo {
        code_id,
        pdb_path,
        pdb_name,
    }
}

fn object_arch_to_string(arch: object::Architecture) -> Option<&'static str> {
    let s = match arch {
        object::Architecture::Arm => "arm",
        object::Architecture::Aarch64 => "arm64",
        object::Architecture::I386 => "x86",
        object::Architecture::X86_64 => "x86_64",
        object::Architecture::LoongArch64 => "loongarch64",
        _ => return None,
    };
    Some(s)
}

fn elf_machine_arch_to_string(elf_machine_arch: u32) -> Option<&'static str> {
    let s = match object::elf::Machine(elf_machine_arch as u16) {
        object::elf::EM_ARM => "arm",
        object::elf::EM_AARCH64 => "arm64",
        object::elf::EM_386 => "x86",
        object::elf::EM_X86_64 => "x86_64",
        object::elf::EM_LOONGARCH => "loongarch64",
        _ => return None,
    };
    Some(s)
}

/// State machine for `SymbolManager::load_binary*`. Loads a single primary file
/// (or a dyld cache + subcaches) and produces a [`BinaryImage`].
pub struct LoadBinary<FT: FileTypes> {
    state: LoadBinaryState<FT>,
}

enum LoadBinaryState<FT: FileTypes> {
    AwaitingPrimary {
        file_location: FT::FL,
        name: Option<String>,
        path: Option<String>,
        disambiguator: Option<MultiArchDisambiguator>,
        pending: FT::FL,
    },
    DyldCache {
        sm: DyldCacheLoad<FT>,
        dylib_path: String,
    },
    Done(Result<BinaryImage<FT::F>, Error>),
    Poisoned,
}

impl<FT: FileTypes> LoadBinary<FT> {
    /// Construct a state machine for loading a binary from a single file path.
    pub fn new(
        file_location: FT::FL,
        name: Option<String>,
        path: Option<String>,
        disambiguator: Option<MultiArchDisambiguator>,
    ) -> Self {
        let pending = file_location.clone();
        Self {
            state: LoadBinaryState::AwaitingPrimary {
                file_location,
                name,
                path,
                disambiguator,
                pending,
            },
        }
    }

    /// Construct a state machine for loading a binary that lives inside a dyld
    /// shared cache.
    pub fn for_dyld_cache(dyld_cache_path: FT::FL, dylib_path: String) -> Self {
        let sm = DyldCacheLoad::<FT>::new(dyld_cache_path, dylib_path.clone());
        Self {
            state: LoadBinaryState::DyldCache { sm, dylib_path },
        }
    }

    pub fn finish(self) -> Result<BinaryImage<FT::F>, Error> {
        match self.state {
            LoadBinaryState::Done(result) => result,
            _ => panic!("LoadBinary::finish called before reaching Done"),
        }
    }
}

impl<FT: FileTypes> NeedsFiles<FT> for LoadBinary<FT> {
    fn poll(&self) -> LoadStep<'_, FT::FL> {
        match &self.state {
            LoadBinaryState::AwaitingPrimary { pending, .. } => LoadStep::NeedFile {
                location: pending,
                required: true,
            },
            LoadBinaryState::DyldCache { sm, .. } => sm.poll(),
            LoadBinaryState::Done(_) => LoadStep::Done,
            LoadBinaryState::Poisoned => unreachable!("invalid LoadBinary state"),
        }
    }

    fn provide(&mut self, result: Result<FT::F, FileLoadError>) {
        let state = std::mem::replace(&mut self.state, LoadBinaryState::Poisoned);
        match state {
            LoadBinaryState::AwaitingPrimary {
                file_location,
                name,
                path,
                disambiguator,
                pending,
            } => {
                let file = match result {
                    Ok(f) => f,
                    Err(e) => {
                        self.state =
                            LoadBinaryState::Done(Err(Error::OpenFile(pending.to_string(), e)));
                        return;
                    }
                };
                let _ = file_location;
                self.state = LoadBinaryState::Done(build_binary_image::<FT>(
                    FileContentsWrapper::new(file),
                    name,
                    path,
                    disambiguator,
                ));
            }
            LoadBinaryState::DyldCache { mut sm, dylib_path } => {
                sm.provide(result);
                match sm.poll() {
                    LoadStep::Done => {
                        self.state = LoadBinaryState::Done(sm.finish().and_then(|file_data| {
                            let inner = BinaryImageInner::MemberOfDyldSharedCache(file_data);
                            let name = match dylib_path.rfind('/') {
                                Some(idx) => dylib_path[idx + 1..].to_owned(),
                                None => dylib_path.clone(),
                            };
                            BinaryImage::new(inner, Some(name), Some(dylib_path))
                        }));
                    }
                    _ => {
                        self.state = LoadBinaryState::DyldCache { sm, dylib_path };
                    }
                }
            }
            LoadBinaryState::Done(_) | LoadBinaryState::Poisoned => {
                panic!("LoadBinary::provide called when not awaiting a file")
            }
        }
    }
}

fn build_binary_image<FT: FileTypes>(
    file_contents: FileContentsWrapper<FT::F>,
    name: Option<String>,
    path: Option<String>,
    disambiguator: Option<MultiArchDisambiguator>,
) -> Result<BinaryImage<FT::F>, Error> {
    let file_kind = match FileKind::parse(&file_contents) {
        Ok(file_kind) => file_kind,
        Err(_) if jitdump::is_jitdump_file(&file_contents) => {
            let cursor = FileContentsCursor::new(&file_contents);
            let reader = JitDumpReader::new(cursor)?;
            let index = JitDumpIndex::from_reader(reader).map_err(Error::JitDumpFileReading)?;
            let inner = BinaryImageInner::JitDump(file_contents, Box::new(index));
            return BinaryImage::new(inner, name, path);
        }
        Err(_) => {
            return Err(Error::InvalidInputError("Unrecognized file"));
        }
    };
    let inner = match file_kind {
        FileKind::Elf32
        | FileKind::Elf64
        | FileKind::MachO32
        | FileKind::MachO64
        | FileKind::Pe32
        | FileKind::Pe64 => BinaryImageInner::Normal(file_contents, file_kind),
        FileKind::MachOFat32 | FileKind::MachOFat64 => {
            let member = macho::get_fat_archive_member(&file_contents, file_kind, disambiguator)?;
            let (offset, size) = member.offset_and_size;
            let arch = member.arch;
            let data = macho::MachOFatArchiveMemberData::new(file_contents, offset, size, arch);
            BinaryImageInner::MemberOfFatArchive(data, file_kind)
        }
        _ => {
            return Err(Error::InvalidInputError(
                "Input was Archive, Coff or Wasm format, which are unsupported for now",
            ))
        }
    };
    BinaryImage::new(inner, name, path)
}
