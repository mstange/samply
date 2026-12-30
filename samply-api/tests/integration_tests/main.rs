use std::fs::File;
use std::path::PathBuf;

pub use samply_api::debugid::DebugId;
use samply_api::samply_symbols;
use samply_symbols::{
    Error, FileLoadResult, FileLocation, FileTypes, LibraryInfo, LoadBinary, LoadSourceFile,
    LoadStep, LoadSymbolMap, MultiArchDisambiguator, NeedsFiles, SourceFilePath, SymbolMapLoadStep,
};

enum CandidatePathInfo {
    SingleFile(FileLocationType),
    InDyldCache {
        dyld_cache_path: FileLocationType,
        dylib_path: String,
    },
}

#[derive(serde_derive::Serialize)]
pub struct QueryApiJsonResult(samply_api::QueryApiJsonResult<FileResolver>);

pub fn query_api(
    request_url: &str,
    request_json: &str,
    symbol_directory: PathBuf,
) -> QueryApiJsonResult {
    let helper = FileResolver { symbol_directory };
    let mut state = match samply_api::Api::build_query::<FileResolver>(request_url, request_json) {
        Ok(s) => s,
        Err(e) => return QueryApiJsonResult(samply_api::QueryApiJsonResult::Err(e)),
    };
    use samply_api::ApiStep;
    loop {
        match state.poll() {
            ApiStep::Done => break,
            ApiStep::NeedSymbolMap(info) => {
                let result = load_symbol_map_for_library_info(&helper, &info);
                state.provide_symbol_map(result);
            }
            ApiStep::NeedBinary(info) => {
                let result = load_binary_for_library_info(&helper, &info);
                state.provide_binary(result);
            }
            ApiStep::NeedSourceFile {
                debug_file,
                source_file_path,
            } => {
                let path = SourceFilePath::RawPath(source_file_path.into());
                match LoadSourceFile::<FileResolver>::new(&debug_file, &path) {
                    Ok(mut sm) => {
                        drive_inner(&mut sm, &helper, |sm| sm.poll(), |sm, r| sm.provide(r));
                        state.provide_source_file(sm.finish());
                    }
                    Err(e) => state.provide_source_file(Err(e)),
                }
            }
            ApiStep::NeedFile { location, .. } => {
                let result = helper.load_file(location);
                state.provide_file(result);
            }
        }
    }
    QueryApiJsonResult(state.finish())
}

fn load_symbol_map_for_library_info(
    helper: &FileResolver,
    info: &LibraryInfo,
) -> Result<samply_symbols::SymbolMap<FileResolver>, Error> {
    let debug_id = info
        .debug_id
        .ok_or(Error::NotEnoughInformationToIdentifySymbolMap)?;
    let candidates = helper.get_candidate_paths_for_debug_file(info);

    let mut errors: Vec<Error> = Vec::new();
    for candidate in candidates {
        let mut sm = match candidate {
            CandidatePathInfo::SingleFile(fl) => LoadSymbolMap::<FileResolver>::new(
                fl,
                Some(MultiArchDisambiguator::DebugId(debug_id)),
            ),
            CandidatePathInfo::InDyldCache {
                dyld_cache_path,
                dylib_path,
            } => LoadSymbolMap::<FileResolver>::for_dyld_cache(dyld_cache_path, dylib_path),
        };
        drive_load_symbol_map(&mut sm, helper);
        match sm.finish() {
            Ok(sm) if sm.debug_id() == debug_id => return Ok(sm),
            Ok(sm) => errors.push(Error::UnmatchedDebugId(sm.debug_id(), debug_id)),
            Err(e) => errors.push(e),
        }
    }
    Err(match errors.len() {
        0 => Error::NoCandidatePathForDebugFile(Box::new(info.clone())),
        1 => errors.pop().unwrap(),
        _ => Error::NoSuccessfulCandidate(errors),
    })
}

fn drive_load_symbol_map(sm: &mut LoadSymbolMap<FileResolver>, helper: &FileResolver) {
    loop {
        match sm.poll() {
            SymbolMapLoadStep::NeedFile { location, .. } => {
                let location = location.clone();
                let result = helper.load_file(location);
                sm.provide(result);
            }
            SymbolMapLoadStep::NeedDebugLinkCandidates { .. } => {
                sm.provide_candidates(Vec::new());
            }
            SymbolMapLoadStep::NeedSupplementaryCandidates { .. } => {
                sm.provide_candidates(Vec::new());
            }
            SymbolMapLoadStep::Done => return,
        }
    }
}

fn load_binary_for_library_info(
    helper: &FileResolver,
    info: &LibraryInfo,
) -> Result<samply_symbols::BinaryImage<<FileResolver as FileTypes>::F>, Error> {
    if info.code_id.is_none() && (info.debug_name.is_none() || info.debug_id.is_none()) {
        return Err(Error::NotEnoughInformationToIdentifyBinary);
    }

    let candidates = helper.get_candidate_paths_for_binary(info);
    let disambiguator = match (&info.debug_id, &info.arch) {
        (Some(debug_id), _) => Some(MultiArchDisambiguator::DebugId(*debug_id)),
        (None, Some(arch)) => Some(MultiArchDisambiguator::Arch(arch.clone())),
        (None, None) => None,
    };

    let mut last_err: Option<Error> = None;
    for candidate in candidates {
        let mut sm = match candidate {
            CandidatePathInfo::SingleFile(fl) => {
                LoadBinary::<FileResolver>::new(fl, info.name.clone(), None, disambiguator.clone())
            }
            CandidatePathInfo::InDyldCache {
                dyld_cache_path,
                dylib_path,
            } => LoadBinary::<FileResolver>::for_dyld_cache(dyld_cache_path, dylib_path),
        };
        drive_inner(&mut sm, helper, |sm| sm.poll(), |sm, r| sm.provide(r));
        match sm.finish() {
            Ok(image) => match (info.debug_id, info.code_id.as_ref()) {
                (Some(expected_debug_id), _) => {
                    if image.debug_id() == Some(expected_debug_id) {
                        return Ok(image);
                    }
                    last_err = Some(Error::UnmatchedDebugIdOptional(
                        expected_debug_id,
                        image.debug_id(),
                    ));
                }
                (None, Some(expected_code_id)) => {
                    if image.code_id().as_ref() == Some(expected_code_id) {
                        return Ok(image);
                    }
                    last_err = Some(Error::UnmatchedCodeId(
                        expected_code_id.clone(),
                        image.code_id(),
                    ));
                }
                (None, None) => return Ok(image),
            },
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .unwrap_or_else(|| Error::NoCandidatePathForBinary(info.debug_name.clone(), info.debug_id)))
}

fn drive_inner<S, P, V>(sm: &mut S, helper: &FileResolver, mut poll: P, mut provide: V)
where
    P: FnMut(&S) -> LoadStep<'_, FileLocationType>,
    V: FnMut(&mut S, Result<<FileResolver as FileTypes>::F, samply_symbols::FileLoadError>),
{
    loop {
        match poll(sm) {
            LoadStep::NeedFile { location, .. } => {
                let location = location.clone();
                let result = helper.load_file(location);
                provide(sm, result);
            }
            LoadStep::Done => return,
        }
    }
}

struct FileResolver {
    symbol_directory: PathBuf,
}

impl FileResolver {
    fn load_file(&self, location: FileLocationType) -> FileLoadResult<<Self as FileTypes>::F> {
        let mut path = location.0;

        if !path.starts_with(&self.symbol_directory) {
            if let Some(filename) = path.file_name() {
                let redirected_path = self.symbol_directory.join(filename);
                if std::fs::metadata(&redirected_path).is_ok() {
                    eprintln!("Redirecting {:?} to {:?}", path, redirected_path);
                    path = redirected_path;
                }
            }
        }

        eprintln!("Reading file {:?}", path);
        let file = File::open(&path)?;
        Ok(unsafe { memmap2::MmapOptions::new().map(&file)? })
    }

    fn get_candidate_paths_for_debug_file(
        &self,
        library_info: &LibraryInfo,
    ) -> Vec<CandidatePathInfo> {
        let debug_name = match library_info.debug_name.as_deref() {
            Some(debug_name) => debug_name,
            None => return Vec::new(),
        };

        let mut paths = vec![];

        // Check .so.dbg files in the symbol directory.
        if debug_name.ends_with(".so") {
            let debug_debug_name = format!("{debug_name}.dbg");
            paths.push(CandidatePathInfo::SingleFile(FileLocationType(
                self.symbol_directory.join(debug_debug_name),
            )));
        }

        // And dSYM packages.
        if !debug_name.ends_with(".pdb") {
            paths.push(CandidatePathInfo::SingleFile(FileLocationType(
                self.symbol_directory
                    .join(format!("{debug_name}.dSYM"))
                    .join("Contents")
                    .join("Resources")
                    .join("DWARF")
                    .join(debug_name),
            )));
        }

        // Finally, the file itself.
        paths.push(CandidatePathInfo::SingleFile(FileLocationType(
            self.symbol_directory.join(debug_name),
        )));

        // For macOS system libraries, also consult the dyld shared cache.
        if self.symbol_directory.starts_with("/usr/")
            || self.symbol_directory.starts_with("/System/")
        {
            if let Some(dylib_path) = self.symbol_directory.join(debug_name).to_str() {
                paths.extend(dyld_shared_cache_candidates(dylib_path.to_string()));
            }
        }

        paths
    }

    fn get_candidate_paths_for_binary(&self, library_info: &LibraryInfo) -> Vec<CandidatePathInfo> {
        let name = match library_info.name.as_deref() {
            Some(name) => name,
            None => return Vec::new(),
        };

        let mut paths = vec![];

        // Start with the file itself.
        paths.push(CandidatePathInfo::SingleFile(FileLocationType(
            self.symbol_directory.join(name),
        )));

        // For macOS system libraries, also consult the dyld shared cache.
        if self.symbol_directory.starts_with("/usr/")
            || self.symbol_directory.starts_with("/System/")
        {
            if let Some(dylib_path) = self.symbol_directory.join(name).to_str() {
                paths.extend(dyld_shared_cache_candidates(dylib_path.to_string()));
            }
        }

        paths
    }
}

fn dyld_shared_cache_candidates(dylib_path: String) -> impl Iterator<Item = CandidatePathInfo> {
    [
        "/System/Library/dyld/dyld_shared_cache_arm64e",
        "/System/Library/dyld/dyld_shared_cache_x86_64h",
        "/System/Library/dyld/dyld_shared_cache_x86_64",
    ]
    .into_iter()
    .map(move |p| CandidatePathInfo::InDyldCache {
        dyld_cache_path: FileLocationType::new(p),
        dylib_path: dylib_path.clone(),
    })
}

impl FileTypes for FileResolver {
    type F = memmap2::Mmap;
    type FL = FileLocationType;
}

#[derive(Clone)]
struct FileLocationType(PathBuf);

impl FileLocationType {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }
}

impl std::fmt::Display for FileLocationType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.to_string_lossy().fmt(f)
    }
}

impl FileLocation for FileLocationType {
    fn location_for_dyld_subcache(&self, suffix: &str) -> Option<Self> {
        let mut filename = self.0.file_name().unwrap().to_owned();
        filename.push(suffix);
        Some(Self(self.0.with_file_name(filename)))
    }

    fn location_for_external_object_file(&self, object_file: &str) -> Option<Self> {
        Some(Self(object_file.into()))
    }

    fn location_for_pdb_from_binary(&self, _pdb_path_in_binary: &str) -> Option<Self> {
        // Don't allow getting the pdb via the binary in this test.
        // There's a test below which wants to check if we can get symbols from
        // the symbol table of the "mozglue.dll" binary, and it doesn't have an easy
        // way to prohibit getting symbols from the "mozglue.pdb" next to it.
        // Also, `pdb_path_in_binary` has backslashes in it, so if we just convert it
        // to a path we get different behavior on Windows vs Unix.
        None
    }

    fn location_for_source_file(&self, source_file_path: &str) -> Option<Self> {
        Some(Self(source_file_path.into()))
    }

    fn location_for_breakpad_symindex(&self) -> Option<Self> {
        Some(Self(self.0.with_extension("symindex")))
    }

    fn location_for_dwo(&self, _comp_dir: &str, _path: &str) -> Option<Self> {
        None // TODO
    }

    fn location_for_dwp(&self) -> Option<Self> {
        let mut s = self.0.as_os_str().to_os_string();
        s.push(".dwp");
        Some(Self(s.into()))
    }
}

fn fixtures_dir() -> PathBuf {
    let this_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    this_dir.join("..").join("fixtures")
}

/// Runs a query and returns the JSON response.
///
/// The response is turned into a `serde_json::Value` so that object keys end up
/// in a deterministic (sorted) order even where the response is serialized from
/// a `HashMap`.
///
/// The `insta::assert_json_snapshot!` calls need to stay in the test functions
/// themselves; insta derives the snapshot name from the name of the function
/// which contains the assertion.
fn query_api_json(
    request_url: &str,
    request_json: &str,
    symbol_directory: PathBuf,
) -> serde_json::Value {
    let output = crate::query_api(request_url, request_json, symbol_directory);
    serde_json::to_value(&output).expect("response must serialize")
}

#[test]
fn win64_local_v5_snapshot_1() {
    // This gets the symbols from the DLL exports, not from the PDB.
    let response = query_api_json(
        "/symbolicate/v5",
        r#"{
                "memoryMap": [
                  [
                    "mozglue.dll",
                    "B3CC644ECC086E044C4C44205044422E1"
                  ]
                ],
                "stacks": [
                  [
                    [0, 214644]
                  ]
                ]
              }"#,
        fixtures_dir().join("win64-local"),
    );

    insta::assert_json_snapshot!(response);
}

#[test]
fn win64_ci_v5_snapshot() {
    let response = query_api_json(
        "/symbolicate/v5",
        r#"{
                "memoryMap": [
                  [
                    "firefox.pdb",
                    "AA152DEB2D9B76084C4C44205044422E1"
                  ],
                  [
                    "mozglue.pdb",
                    "63C609072D3499F64C4C44205044422E1"
                  ]
                ],
                "stacks": [
                  [
                    [0, 204776],
                    [0, 129423],
                    [0, 244290],
                    [0, 244219],
                    [1, 244290],
                    [1, 244219],
                    [1, 237799]
                  ]
                ]
              }"#,
        fixtures_dir().join("win64-ci"),
    );

    insta::assert_json_snapshot!(response);
}

#[test]
fn android32_v5_local() {
    let response = query_api_json(
        "/symbolicate/v5",
        r#"{
                "memoryMap": [
                  [
                    "libmozglue.so",
                    "0CE47B7C29F27CED55C41233B93EBA450"
                  ]
                ],
                "stacks": [
                  [
                    [0, 247618],
                    [0, 685896],
                    [0, 686768]
                  ]
                ]
              }"#,
        fixtures_dir().join("android32-local"),
    );

    insta::assert_json_snapshot!(response);
}

#[test]
fn stripped_macos() {
    // The address 232505 (0x38c39) is inside the __stub_helper section.
    // It should not be considered part of the last function in the __text section.
    // Returning no symbol at all for it is better than returning fun_384d0.
    // (0x384d0 being the start address of the last function in __text)
    let response = query_api_json(
        "/symbolicate/v5",
        r#"{
                "memoryMap": [
                  [
                    "libsoftokn3.dylib",
                    "F7DE6E25737B3B1885A5079DC41D77B40"
                  ]
                ],
                "stacks": [
                  [
                    [0, 230071],
                    [0, 232505]
                  ]
                ]
              }"#,
        fixtures_dir().join("macos-ci"),
    );

    insta::assert_json_snapshot!(response);
}

#[test]
fn win_exe() {
    // The address 158574 (0x26b6e) is inside a leaf function which does not
    // allocate any stack space. These functions don't require unwind info, and
    // consequently are not listed in the .pdata section.
    // This address should not be considered to be part of the closest function
    // with unwind info; it is better to treat it as an unknown address than to
    // lump it in with the placeholder function fun_26ab0.
    // The actual function containing 0x26b6e starts at 0x26b60 and ends at 0x26b7d
    // but we currently don't know how to obtain this information from the exe.
    let response = query_api_json(
        "/symbolicate/v5",
        r#"{
                "memoryMap": [
                  [
                    "updater.exe",
                    "5C08299576CB004F4C4C44205044422E1"
                  ]
                ],
                "stacks": [
                  [
                    [0, 27799],
                    [0, 158574]
                  ]
                ]
              }"#,
        fixtures_dir().join("win64-local"),
    );

    insta::assert_json_snapshot!(response);
}

#[test]
fn asm_with_continue() {
    // This tests the following:
    //  - Basic disassembly test for arm32 thumb mode
    //  - Checks that the continueUntilFunctionEnd property is respected
    //  - Checks that the `startAddress` in the result is `0x51fd0`, i.e. rounded
    //    down from the given `0x51fd1` to the actual start of the instruction
    //    at that location.

    // The start address is given as 0x51fd1 and not 0x51fd0 because the symbol
    // address is 0x51fd1 (with the thumb bit set), so 0x51fd0 would return the
    // wrong symbol, and compute the wrong function end address, and not continue
    // disassembling far enough.
    // This is not a great situation but I'm not sure how to handle this case.
    let response = query_api_json(
        "/asm/v1",
        r#"{
            "name": "libmozglue.so",
            "codeId": "7c7be40cf229ed7c55c41233b93eba456dcbc082",
            "debugName": "libmozglue.so",
            "debugId": "0CE47B7C29F27CED55C41233B93EBA450",
            "startAddress": "0x51fd1",
            "size": "0x8",
            "continueUntilFunctionEnd": true
        }"#,
        fixtures_dir().join("android32-local"),
    );

    insta::assert_json_snapshot!(response);
}

#[test]
fn asm_arm32_thumb_branches() {
    // Checks the computed targets of the following types of relative branches:
    //  - `bl` to another Thumb function, whose symbol address has the thumb bit set
    //  - `blx` to an ARM mode PLT stub, from an address which is not 4-byte aligned
    //  - 16-bit unconditional `b` within the function
    // 16-bit conditional `b` and 32-bit unconditional `b` are covered by `asm_with_continue`.
    let response = query_api_json(
        "/asm/v1",
        r#"{
            "name": "libmozglue.so",
            "codeId": "7c7be40cf229ed7c55c41233b93eba456dcbc082",
            "debugName": "libmozglue.so",
            "debugId": "0CE47B7C29F27CED55C41233B93EBA450",
            "startAddress": "0xf8c5d",
            "size": "0x32"
        }"#,
        fixtures_dir().join("android32-local"),
    );

    insta::assert_json_snapshot!(response);
}

#[test]
fn asm_x86_64() {
    let response = query_api_json(
        "/asm/v1",
        r#"{
            "name": "firefox.exe",
            "debugName": "firefox.pdb",
            "debugId": "8A913DE821D9DE764C4C44205044422E1",
            "startAddress": "0x17a20",
            "size": "0x3a"
        }"#,
        fixtures_dir().join("win64-local"),
    );

    insta::assert_json_snapshot!(response);
}

#[test]
fn asm_arm64() {
    let response = query_api_json(
        "/asm/v1",
        r#"{
            "name": "libmozglue.dylib",
            "debugName": "libmozglue.dylib",
            "debugId": "4C4C44F955553144A1E167ACCB9D173C0",
            "startAddress": "0x973c",
            "size": "0xe8"
        }"#,
        fixtures_dir().join("macos-arm64-local"),
    );

    insta::assert_json_snapshot!(response);
}
