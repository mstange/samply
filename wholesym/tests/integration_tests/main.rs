use std::path::{Path, PathBuf};
use std::str::FromStr;

use debugid::DebugId;
use wholesym::{CodeId, FramesLookupResult, LookupAddress};

fn fixtures_dir() -> PathBuf {
    let this_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    this_dir.join("..").join("fixtures")
}

/// This is the example from the crate docs. Run it when you update the docs.
#[test]
#[ignore]
fn for_docs() {
    use wholesym::{SymbolManager, SymbolManagerConfig};

    async fn run() -> Result<(), wholesym::Error> {
        // let symbol_map = symbol_manager
        //     .load_symbol_map_for_binary_at_path(std::path::Path::new("/usr/bin/ls"), None)
        //     .await?;
        // let symbol_manager = SymbolManager::with_config(SymbolManagerConfig::default());

        let ls_dir = fixtures_dir().join("other").join("ls-linux");
        let ls_bin_path = ls_dir.join("ls");
        let config = SymbolManagerConfig::default()
            .redirect_path_for_testing(
                "/usr/lib/debug/.build-id/63/260a3e6e46db57abf718f6a3562c6eedccf269.debug",
                ls_dir.join("260a3e6e46db57abf718f6a3562c6eedccf269.debug"),
            )
            .redirect_path_for_testing(
                "/usr/lib/debug/.dwz/aarch64-linux-gnu/coreutils.debug",
                ls_dir.join("coreutils.debug"),
            );
        let symbol_manager = SymbolManager::with_config(config);

        let symbol_map = symbol_manager
            .load_symbol_map_for_binary_at_path(&ls_bin_path, None)
            .await?;
        println!("Looking up 0xd6f4 in /usr/bin/ls. Results:");
        if let Some(address_info) = symbol_map.lookup(LookupAddress::Relative(0xd6f4)).await {
            let symbol_name = symbol_map.resolve_symbol_name(address_info.symbol.name);
            println!("Symbol: {:#x} {}", address_info.symbol.address, symbol_name);
            if let Some(frames) = address_info.frames {
                for (i, frame) in frames.into_iter().enumerate() {
                    let function_handle = frame.function.unwrap();
                    let function = symbol_map.resolve_function_name(function_handle);

                    let file = symbol_map.resolve_source_file_path(frame.file_path.unwrap());
                    let path = file.display_path();
                    let line = frame.line_number.unwrap();
                    println!("  #{i:02} {function} at {path}:{line}");
                }
            }
        } else {
            println!("No symbol for 0xd6f4 was found.");
        }
        Ok(())
    }
    let _ = futures::executor::block_on(run());
}

#[test]
fn dll() {
    // Compute the LibraryInfo for mozglue.dll.
    let dll_path = fixtures_dir().join("win64-ci").join("mozglue.dll");
    let info = futures::executor::block_on(
        wholesym::SymbolManager::library_info_for_binary_at_path(&dll_path, None),
    )
    .unwrap();

    assert_eq!(info.name, Some("mozglue.dll".into()));
    assert_eq!(info.code_id, CodeId::from_str("5eba814695000").ok());
    assert_eq!(info.debug_name, Some("mozglue.pdb".into()));
    assert_eq!(
        info.debug_id,
        Some(DebugId::from_breakpad("63C609072D3499F64C4C44205044422E1").unwrap())
    );
    assert_eq!(
        info.debug_path,
        Some("/builds/worker/workspace/obj-build/mozglue/build/mozglue.pdb".into())
    );
    assert_eq!(info.arch.as_deref(), Some("x86_64"));
}

#[test]
fn exe() {
    // Compute the LibraryInfo for firefox.exe.
    let exe_path = fixtures_dir().join("win64-local").join("firefox.exe");
    let info = futures::executor::block_on(
        wholesym::SymbolManager::library_info_for_binary_at_path(&exe_path, None),
    )
    .unwrap();

    assert_eq!(info.name, Some("firefox.exe".into()));
    assert_eq!(
        info.code_id,
        Some(CodeId::from_str("5EBAD356a1000").unwrap())
    );
    assert_eq!(info.debug_name, Some("firefox.pdb".into()));
    assert_eq!(
        info.debug_id,
        Some(DebugId::from_breakpad("8A913DE821D9DE764C4C44205044422E1").unwrap())
    );
    assert_eq!(
        info.debug_path,
        Some("c:\\mozilla-source\\obj-m-opt\\browser\\app\\firefox.pdb".into())
    );
    assert_eq!(info.arch.as_deref(), Some("x86_64"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn dwz_symbolication() {
    let ls_dir = fixtures_dir().join("other").join("ls-linux");
    let ls_bin_path = ls_dir.join("ls");
    let config = wholesym::SymbolManagerConfig::default()
        .redirect_path_for_testing(
            "/usr/lib/debug/.build-id/63/260a3e6e46db57abf718f6a3562c6eedccf269.debug",
            ls_dir.join("260a3e6e46db57abf718f6a3562c6eedccf269.debug"),
        )
        .redirect_path_for_testing(
            "/usr/lib/debug/.dwz/aarch64-linux-gnu/coreutils.debug",
            ls_dir.join("coreutils.debug"),
        );
    let symbol_manager = wholesym::SymbolManager::with_config(config);
    let symbol_map = symbol_manager
        .load_symbol_map_for_binary_at_path(&ls_bin_path, None)
        .await
        .unwrap();

    assert_eq!(
        symbol_map.debug_id(),
        DebugId::from_breakpad("3E0A2663466E57DBABF718F6A3562C6E0").unwrap()
    );

    let sym = symbol_map
        .lookup_sync(LookupAddress::Relative(0xd6f4))
        .unwrap();

    let frames = match &sym.frames {
        Some(FramesLookupResult::Available(frames)) => frames,
        _ => panic!("failed to obtain debug info"),
    };

    // Check information coming from the symbol table:
    assert_eq!(
        symbol_map.resolve_symbol_name(sym.symbol.name),
        "gobble_file.constprop.0"
    );
    assert_eq!(sym.symbol.address, 0xd5d4);
    assert_eq!(sym.symbol.size, Some(0xebc));

    // Check information coming from the debug info found via build ID:
    assert_eq!(
        symbol_map
            .resolve_source_file_path(frames[0].file_path.unwrap())
            .raw_path(),
        "./src/ls.c"
    );
    assert_eq!(
        symbol_map
            .resolve_source_file_path(frames[1].file_path.unwrap())
            .raw_path(),
        "./src/ls.c"
    );

    // Check information coming from the supplementary file (coreutils.debug), found via absolute path in the debugaltlink:
    assert_eq!(
        symbol_map.resolve_function_name(frames[0].function.unwrap()),
        "do_lstat"
    );
    assert_eq!(
        symbol_map.resolve_function_name(frames[1].function.unwrap()),
        "gobble_file"
    );
}

mod simple_example {
    use std::pin::Pin;

    use futures::Future;

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct TestAddressInfo<'a> {
        symbol: (&'a str, u32, u32),
        frames: &'a [(&'a str, &'a str, u32)],
    }

    async fn test_address<F: FnOnce(TestAddressInfo)>(
        symbol_map: &wholesym::SymbolMap,
        relative_address: u32,
        f: F,
    ) {
        let address_info = symbol_map
            .lookup(LookupAddress::Relative(relative_address))
            .await
            .unwrap();
        let symbol_name = symbol_map.resolve_symbol_name(address_info.symbol.name);
        let frames = address_info.frames.unwrap();
        let test_frames: Vec<_> = frames
            .iter()
            .map(|frame| {
                let function_name = symbol_map.resolve_function_name(frame.function.unwrap());
                (
                    function_name.into_owned(),
                    symbol_map
                        .resolve_source_file_path(frame.file_path.unwrap())
                        .raw_path()
                        .to_owned(),
                    frame.line_number.unwrap(),
                )
            })
            .collect();
        let test_frames: Vec<_> = test_frames
            .iter()
            .map(|(f, p, l)| (f.as_str(), p.as_str(), *l))
            .collect();
        let test_address_info = TestAddressInfo {
            symbol: (
                &symbol_name,
                address_info.symbol.address,
                address_info.symbol.size.unwrap(),
            ),
            frames: &test_frames,
        };
        f(test_address_info);
    }

    async fn run_single_test<
        F: FnOnce(&wholesym::SymbolMap) -> Pin<Box<dyn Future<Output = ()> + '_>>,
    >(
        bin_path: &Path,
        redirect_paths: &[(&str, PathBuf)],
        expected_debug_id: DebugId,
        test_fn: F,
    ) {
        let mut config = wholesym::SymbolManagerConfig::default();
        for (s, path) in redirect_paths {
            config = config.redirect_path_for_testing(s, path);
        }
        let symbol_manager = wholesym::SymbolManager::with_config(config);
        let symbol_map = symbol_manager
            .load_symbol_map_for_binary_at_path(bin_path, None)
            .await
            .unwrap();

        assert_eq!(symbol_map.debug_id(), expected_debug_id);
        test_fn(&symbol_map).await;
    }

    async fn linux_simple_example_test_fn(symbol_map: &wholesym::SymbolMap) {
        test_address(symbol_map, 0xb14, |t| {
            assert_eq!(
                t,
                TestAddressInfo {
                    symbol: ("file1_func2(int)", 0xafc, 0x2c),
                    frames: &[
                        (
                            "file1_func3(int, int)",
                            "/home/ubuntu/code/samply/fixtures/other/simple-example/src/file1.h",
                            5,
                        ),
                        (
                            "file1_func2(int)",
                            "/home/ubuntu/code/samply/fixtures/other/simple-example/src/file1.cpp",
                            13,
                        ),
                    ],
                }
            )
        })
        .await;

        test_address(symbol_map, 0xb98, |t| {
            assert_eq!(
                t,
                TestAddressInfo {
                    symbol: ("file2_func1(int)", 0xb74, 0x38),
                    frames: &[
                        (
                            "file2_func3(int, int)",
                            "/home/ubuntu/code/samply/fixtures/other/simple-example/src/file2.h",
                            5,
                        ),
                        (
                            "file2_func2(int)",
                            "/home/ubuntu/code/samply/fixtures/other/simple-example/src/file2.cpp",
                            11,
                        ),
                        (
                            "file2_func1(int)",
                            "/home/ubuntu/code/samply/fixtures/other/simple-example/src/file2.cpp",
                            7,
                        ),
                    ],
                }
            )
        })
        .await;
    }

    #[tokio::test]
    async fn run_test_regular_debuglink() {
        let regular_debuglink_dir =
            fixtures_dir().join("other/simple-example/out/regular-debuglink");
        run_single_test(
            &regular_debuglink_dir.join("main"),
            &[],
            DebugId::from_breakpad("0C3E1D589F360C231BC06257AD3D38270").unwrap(),
            |sm| Box::pin(linux_simple_example_test_fn(sm)),
        )
        .await;
    }

    #[tokio::test]
    async fn run_test_with_dwo() {
        let dwo_obj_dir = fixtures_dir().join("other/simple-example/out/with-dwo");
        run_single_test(
            &dwo_obj_dir.join("main"),
            &[
                (
                    "/home/ubuntu/code/samply/fixtures/other/simple-example/out/with-dwo/file1.dwo",
                    dwo_obj_dir.join("file1.dwo"),
                ),
                (
                    "/home/ubuntu/code/samply/fixtures/other/simple-example/out/with-dwo/file2.dwo",
                    dwo_obj_dir.join("file2.dwo"),
                ),
            ],
            DebugId::from_breakpad("64EC1ADF3B4779940896B95FEDD58FB20").unwrap(),
            |sm| Box::pin(linux_simple_example_test_fn(sm)),
        )
        .await;
    }

    #[tokio::test]
    async fn run_test_with_dwp() {
        let dwp_obj_dir = fixtures_dir().join("other/simple-example/out/with-dwp");
        run_single_test(
            &dwp_obj_dir.join("main"),
            &[],
            DebugId::from_breakpad("AA203F622728BC24591A89512845E0900").unwrap(),
            |sm| Box::pin(linux_simple_example_test_fn(sm)),
        )
        .await;
    }

    #[tokio::test]
    async fn run_test_dwp_debuglink() {
        let dwp_debuglink_obj_dir = fixtures_dir().join("other/simple-example/out/dwp-debuglink");
        run_single_test(
            &dwp_debuglink_obj_dir.join("main"),
            &[],
            DebugId::from_breakpad("057C5D3DF90D23FDE7A32D40698479AC0").unwrap(),
            |sm| Box::pin(linux_simple_example_test_fn(sm)),
        )
        .await;
    }

    async fn mac_simple_example_test_fn(symbol_map: &wholesym::SymbolMap) {
        test_address(symbol_map, 0x3ac0, |t| {
            assert_eq!(
                t,
                TestAddressInfo {
                    symbol: ("file1_func1(int)", 0x3a7c, 0x60),
                    frames: &[
                        (
                            "file1_func2(int)",
                            "/Users/mstange/code/samply/fixtures/other/simple-example/src/file1.cpp",
                            13,
                        ),
                        (
                            "file1_func1(int)",
                            "/Users/mstange/code/samply/fixtures/other/simple-example/src/file1.cpp",
                            9,
                        ),
                    ],
                }
            )
        })
        .await;

        test_address(symbol_map, 0x3b30, |t| {
            assert_eq!(
                t,
                TestAddressInfo {
                    symbol: ("file2_func1(int)", 0x3b08, 0x3c),
                    frames: &[
                        (
                            "file2_func3(int, int)",
                            "/Users/mstange/code/samply/fixtures/other/simple-example/src/file2.h",
                            5,
                        ),
                        (
                            "file2_func2(int)",
                            "/Users/mstange/code/samply/fixtures/other/simple-example/src/file2.cpp",
                            11,
                        ),
                        (
                            "file2_func1(int)",
                            "/Users/mstange/code/samply/fixtures/other/simple-example/src/file2.cpp",
                            7,
                        ),
                    ],
                }
            )
        })
        .await;
    }

    #[tokio::test]
    async fn run_test_mac_oso() {
        let mac_oso_dir = fixtures_dir().join("other/simple-example/out/mac-oso");
        run_single_test(
            &mac_oso_dir.join("main"),
            &[(
                "/Users/mstange/code/samply/fixtures/other/simple-example/out/mac-oso/file1.o",
                mac_oso_dir.join("file1.o"),
            ), (
                "/Users/mstange/code/samply/fixtures/other/simple-example/out/mac-oso/libfile23.a",
                mac_oso_dir.join("libfile23.a"),
            )],
            DebugId::from_breakpad("FF78692C66BD35DB9476D5060EA5BD830").unwrap(),
            |sm| Box::pin(mac_simple_example_test_fn(sm))
        )
        .await;
    }

    #[tokio::test]
    async fn run_test_mac_dsym() {
        let mac_dsym_dir = fixtures_dir().join("other/simple-example/out/mac-dsym");
        run_single_test(
            &mac_dsym_dir.join("main"),
            &[(
                "/Users/mstange/code/samply/fixtures/other/simple-example/out/mac-dsym/main.dSYM/Contents/Resources/DWARF/main",
                mac_dsym_dir.join("main.dSYM/Contents/Resources/DWARF/main"),
            )],
            DebugId::from_breakpad("CF441AF5BB7E35678D44451D69214D920").unwrap(),
            |sm| Box::pin(mac_simple_example_test_fn(sm))
        )
        .await;
    }

    /// Built with `-mllvm=-dwarf-linkage-names=Abstract`, like local Firefox builds.
    /// See fixtures/other/abstract-linkage-names/src/main.cpp.
    ///
    /// The DWARF's concrete subprogram DIE for `ns::Widget::Update` has no
    /// DW_AT_linkage_name, so all addr2line can report for it is `DW_AT_name`,
    /// which is just "Update". We recover the full name from the symbol table
    /// instead. The inline frames are unaffected: their abstract DIEs do still
    /// have linkage names.
    async fn abstract_linkage_names_test_fn(symbol_map: &wholesym::SymbolMap) {
        const SRC: &str =
            "/Users/mstange/code/samply/fixtures/other/abstract-linkage-names/src/main.cpp";
        const UPDATE: &str = "ns::Widget::Update(ns::Inner&, ns::Holder<int> const&) const";

        // Inside ns::Widget::Update, at an address where ns::Widget::Scale is
        // inlined.
        test_address(symbol_map, 0x364, |t| {
            assert_eq!(
                t,
                TestAddressInfo {
                    symbol: (UPDATE, 0x360, 0x18),
                    frames: &[("ns::Widget::Scale(int) const", SRC, 41), (UPDATE, SRC, 55),],
                }
            )
        })
        .await;

        // The first instruction of ns::Widget::Update, where ns::Holder<int>::Get
        // is inlined. `-gsimple-template-names` means the DWARF spells the
        // template argument out in DW_TAG_template_type_parameter children rather
        // than in DW_AT_name, so the "<int>" here can only come from a linkage
        // name (inline frame) or from the symbol table (outer frame).
        test_address(symbol_map, 0x360, |t| {
            assert_eq!(
                t,
                TestAddressInfo {
                    symbol: (UPDATE, 0x360, 0x18),
                    frames: &[("ns::Holder<int>::Get() const", SRC, 30), (UPDATE, SRC, 55),],
                }
            )
        })
        .await;

        // An unmangled C name, to check we don't mangle up the simple case.
        test_address(symbol_map, 0x378, |t| {
            assert_eq!(
                t,
                TestAddressInfo {
                    symbol: ("main", 0x378, 0x30),
                    frames: &[("main", SRC, 61)],
                }
            )
        })
        .await;
    }

    #[tokio::test]
    async fn run_test_abstract_linkage_names_mac_oso() {
        let dir = fixtures_dir().join("other/abstract-linkage-names/out/mac-oso");
        run_single_test(
            &dir.join("main"),
            &[(
                "/Users/mstange/code/samply/fixtures/other/abstract-linkage-names/out/mac-oso/main.o",
                dir.join("main.o"),
            )],
            DebugId::from_breakpad("BF287EBE9ED331B4885319FF923CDBC20").unwrap(),
            |sm| Box::pin(abstract_linkage_names_test_fn(sm))
        )
        .await;
    }

    #[tokio::test]
    async fn run_test_abstract_linkage_names_mac_dsym() {
        let dir = fixtures_dir().join("other/abstract-linkage-names/out/mac-dsym");
        run_single_test(
            &dir.join("main"),
            &[(
                "/Users/mstange/code/samply/fixtures/other/abstract-linkage-names/out/mac-dsym/main.dSYM/Contents/Resources/DWARF/main",
                dir.join("main.dSYM/Contents/Resources/DWARF/main"),
            )],
            DebugId::from_breakpad("BF287EBE9ED331B4885319FF923CDBC20").unwrap(),
            |sm| Box::pin(abstract_linkage_names_test_fn(sm))
        )
        .await;
    }
}

mod function_info {
    use wholesym::MultiArchDisambiguator;

    use super::*;

    /// A function from `SymbolMap::lookup_function_info`, with the inline stack of
    /// each code range formatted as "function@file_name:line", outermost first.
    #[derive(Debug)]
    struct TestFunction {
        start_address: u32,
        size: u32,
        /// The name of the symbol at the function start, if any.
        symbol_name: Option<String>,
        stacks: Vec<(u32, String)>,
    }

    impl TestFunction {
        /// The inline stack for the code range containing `offset`.
        fn stack_at(&self, offset: u32) -> &str {
            let index = self.stacks.partition_point(|(o, _)| *o <= offset) - 1;
            &self.stacks[index].1
        }
    }

    fn file_name(path: &str) -> &str {
        path.rsplit('/').next().unwrap()
    }

    async fn load_symbol_map(
        bin_path: &Path,
        redirect_prefixes: &[(&str, PathBuf)],
        disambiguator: Option<MultiArchDisambiguator>,
    ) -> wholesym::SymbolMap {
        let mut config = wholesym::SymbolManagerConfig::default();
        for (from, to) in redirect_prefixes {
            config = config.redirect_path_prefix(from, to);
        }
        let symbol_manager = wholesym::SymbolManager::with_config(config);
        symbol_manager
            .load_symbol_map_for_binary_at_path(bin_path, disambiguator)
            .await
            .unwrap()
    }

    async fn get_all_function_info(
        bin_path: &Path,
        redirect_prefixes: &[(&str, PathBuf)],
        disambiguator: Option<MultiArchDisambiguator>,
    ) -> Vec<TestFunction> {
        let symbol_map = load_symbol_map(bin_path, redirect_prefixes, disambiguator).await;
        collect_function_info(&symbol_map).await
    }

    /// Look up the function info for every symbol, like a consumer which wants
    /// the source info of all functions would.
    async fn collect_function_info(symbol_map: &wholesym::SymbolMap) -> Vec<TestFunction> {
        let symbols: Vec<(u32, String)> = symbol_map
            .iter_symbols()
            .map(|(address, name)| (address, name.into_owned()))
            .collect();
        let mut functions: Vec<TestFunction> = Vec::new();
        for (address, symbol_name) in symbols {
            let Some(info) = symbol_map
                .lookup_function_info(LookupAddress::Relative(address))
                .await
            else {
                continue;
            };
            if functions
                .iter()
                .any(|f| f.start_address == info.start_address)
            {
                continue;
            }
            let stacks = info
                .code_ranges
                .iter()
                .map(|range| {
                    let mut frames = Vec::new();
                    let mut position = range.source_position;
                    while let Some(index) = position {
                        let pos = &info.source_positions[index as usize];
                        let function_name = pos
                            .function_name
                            .map(|handle| symbol_map.resolve_function_name(handle).into_owned());
                        let file = pos.file.map(|handle| {
                            symbol_map
                                .resolve_source_file_path(handle)
                                .raw_path()
                                .to_owned()
                        });
                        frames.push(format!(
                            "{}@{}:{}",
                            function_name.as_deref().unwrap_or("?"),
                            file_name(file.as_deref().unwrap_or("?")),
                            pos.line.unwrap_or(0)
                        ));
                        position = pos.parent;
                    }
                    frames.reverse();
                    (range.offset, frames.join(" > "))
                })
                .collect();
            functions.push(TestFunction {
                start_address: info.start_address,
                size: info.size,
                symbol_name: (info.start_address == address).then_some(symbol_name),
                stacks,
            });
        }
        functions.sort_by_key(|f| f.start_address);
        functions
    }

    fn function_at(functions: &[TestFunction], start_address: u32) -> &TestFunction {
        functions
            .iter()
            .find(|f| f.start_address == start_address)
            .unwrap_or_else(|| panic!("no function at {start_address:#x}"))
    }

    fn simple_example_redirect() -> Vec<(&'static str, PathBuf)> {
        vec![("/Users/mstange/code/samply/fixtures", fixtures_dir())]
    }

    fn check_simple_example(functions: &[TestFunction]) {
        let f = function_at(functions, 0x3b08);
        assert_eq!(f.size, 0x3c);
        assert_eq!(f.symbol_name.as_deref(), Some("__Z11file2_func1i"));
        assert_eq!(
            f.stack_at(0x3b30 - 0x3b08),
            "_Z11file2_func1i@file2.cpp:7 > _Z11file2_func2i@file2.cpp:11 > _Z11file2_func3ii@file2.h:5"
        );
        let f = function_at(functions, 0x3a7c);
        assert_eq!(
            f.stack_at(0x3ac0 - 0x3a7c),
            "_Z11file1_func1i@file1.cpp:9 > _Z11file1_func2i@file1.cpp:13"
        );
    }

    /// The debug info is in .o files and in members of the archive libfile23.a.
    #[tokio::test]
    async fn mac_oso_simple_example() {
        let functions = get_all_function_info(
            &fixtures_dir().join("other/simple-example/out/mac-oso/main"),
            &simple_example_redirect(),
            None,
        )
        .await;
        check_simple_example(&functions);
        // Every function except ___clang_call_terminate has debug info.
        let names: Vec<_> = functions
            .iter()
            .map(|f| f.symbol_name.as_deref().unwrap())
            .collect();
        assert!(!names.contains(&"___clang_call_terminate"), "{names:?}");
        assert!(names.contains(&"_main"), "{names:?}");
    }

    /// The debug info is in the dSYM.
    #[tokio::test]
    async fn mac_dsym_simple_example() {
        let functions = get_all_function_info(
            &fixtures_dir().join("other/simple-example/out/mac-dsym/main"),
            &[],
            None,
        )
        .await;
        check_simple_example(&functions);
    }

    /// The DWARF only has the unqualified name for the out-of-line function, so the
    /// symbol name is needed to get the full name.
    #[tokio::test]
    async fn mac_oso_abstract_linkage_names() {
        let functions = get_all_function_info(
            &fixtures_dir().join("other/abstract-linkage-names/out/mac-oso/main"),
            &[("/Users/mstange/code/samply/fixtures", fixtures_dir())],
            None,
        )
        .await;
        let f = function_at(&functions, 0x360);
        assert_eq!(f.size, 0x18);
        assert_eq!(
            f.symbol_name.as_deref(),
            Some("__ZNK2ns6Widget6UpdateERNS_5InnerERKNS_6HolderIiEE")
        );
        assert_eq!(
            f.stack_at(0x0),
            "Update@main.cpp:55 > _ZNK2ns6HolderIiE3GetEv@main.cpp:30"
        );
        assert_eq!(
            f.stack_at(0x4),
            "Update@main.cpp:55 > _ZNK2ns6Widget5ScaleEi@main.cpp:41"
        );
        assert_eq!(f.stack_at(0x14), "Update@main.cpp:56");
    }

    fn check_linux_simple_example(functions: &[TestFunction]) {
        assert_eq!(functions.len(), 11);
        let f = function_at(functions, 0xb74);
        assert_eq!(f.symbol_name.as_deref(), Some("_Z11file2_func1i"));
        assert!(
            f.stacks.iter().any(|(_, stack)| stack
                == "_Z11file2_func1i@file2.cpp:7 > _Z11file2_func2i@file2.cpp:11 > _Z11file2_func3ii@file2.h:5"),
            "{:?}",
            f.stacks
        );
    }

    /// The baseline for the split DWARF tests below: the same program without
    /// split DWARF.
    #[tokio::test]
    async fn linux_regular_debuglink() {
        let functions = get_all_function_info(
            &fixtures_dir().join("other/simple-example/out/regular-debuglink/main"),
            &[],
            None,
        )
        .await;
        check_linux_simple_example(&functions);
    }

    /// Split DWARF, with the DWO units in a .dwp file next to the binary.
    #[tokio::test]
    async fn linux_with_dwp() {
        let functions = get_all_function_info(
            &fixtures_dir().join("other/simple-example/out/with-dwp/main"),
            &[],
            None,
        )
        .await;
        check_linux_simple_example(&functions);
    }

    /// Split DWARF, with the DWO units in separate .dwo files. After getting the
    /// function info, frame lookups which need the .dwo files still work.
    #[tokio::test]
    async fn linux_with_dwo() {
        let symbol_map = load_symbol_map(
            &fixtures_dir().join("other/simple-example/out/with-dwo/main"),
            &[("/home/ubuntu/code/samply/fixtures", fixtures_dir())],
            None,
        )
        .await;
        let functions = collect_function_info(&symbol_map).await;
        check_linux_simple_example(&functions);

        // Look up an address in the innermost inlined call. This needs the DWO
        // unit, which must not have been marked as unavailable.
        let f = function_at(&functions, 0xb74);
        let (offset, _) = f
            .stacks
            .iter()
            .find(|(_, stack)| stack.ends_with("_Z11file2_func3ii@file2.h:5"))
            .unwrap();
        let address_info = symbol_map
            .lookup(LookupAddress::Relative(0xb74 + offset))
            .await
            .unwrap();
        let frames: Vec<_> = address_info
            .frames
            .unwrap()
            .iter()
            .map(|frame| {
                symbol_map
                    .resolve_function_name(frame.function.unwrap())
                    .into_owned()
            })
            .collect();
        assert_eq!(
            frames,
            vec![
                "file2_func3(int, int)",
                "file2_func2(int)",
                "file2_func1(int)"
            ]
        );
    }

    /// Functions written in assembly have line information but no function entry
    /// in the DWARF. Their source info comes from the line table.
    #[tokio::test]
    async fn mac_oso_assembly() {
        let functions = get_all_function_info(
            &fixtures_dir().join("other/macho-asm/out/mac-oso/main"),
            &[(
                "/Users/mstange/mozilla-source/samply-dump/fixtures",
                fixtures_dir(),
            )],
            None,
        )
        .await;
        let f = function_at(&functions, 0x33c);
        assert_eq!(f.symbol_name.as_deref(), Some("_asm_add_one"));
        assert_eq!(f.size, 0x8);
        assert_eq!(
            f.stacks,
            vec![
                (0x0, "_asm_add_one@asm.s:7".to_string()),
                (0x4, "_asm_add_one@asm.s:8".to_string()),
            ]
        );
        let f = function_at(&functions, 0x344);
        assert_eq!(f.stack_at(0x8), "_asm_double@asm.s:15");
        assert_eq!(
            function_at(&functions, 0x328).stack_at(0x0),
            "main@main.c:4"
        );
    }

    /// dsymutil drops the line table of the assembly file, so the dSYM has no
    /// source info for the assembly functions.
    #[tokio::test]
    async fn mac_dsym_assembly() {
        let functions = get_all_function_info(
            &fixtures_dir().join("other/macho-asm/out/mac-dsym/main"),
            &[],
            None,
        )
        .await;
        let starts: Vec<_> = functions.iter().map(|f| f.start_address).collect();
        assert_eq!(starts, vec![0x328]);
    }

    /// The same for an ELF binary with the DWARF in the binary itself.
    #[tokio::test]
    async fn elf_assembly() {
        let functions =
            get_all_function_info(&fixtures_dir().join("other/elf-asm/out/main"), &[], None).await;
        let summary: Vec<_> = functions
            .iter()
            .map(|f| (f.start_address, f.size, f.symbol_name.as_deref().unwrap()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (0x1120, 0xe, "compute"),
                (0x1130, 0x22, "_start"),
                (0x1154, 0x4, "asm_add_one"),
                (0x1158, 0x5, "asm_double"),
            ]
        );
        let f = function_at(&functions, 0x1158);
        assert_eq!(
            f.stacks,
            vec![
                (0x0, "asm_double@asm.s:14".to_string()),
                (0x2, "asm_double@asm.s:15".to_string()),
                (0x4, "asm_double@asm.s:16".to_string()),
            ]
        );
        assert_eq!(
            function_at(&functions, 0x1120).stack_at(0x0),
            "compute@start.c:4"
        );
    }
}
