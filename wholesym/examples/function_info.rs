//! Prints the full source info of the function at each symbol in a binary.
//!
//! Usage: cargo run --example function_info -- <binary> [--debug-id <id>] [<from-prefix>=<to-prefix>]...
//!
//! For universal binaries, `--debug-id` selects the slice.
use std::collections::HashSet;
use std::path::Path;

use wholesym::{
    FunctionInfo, LookupAddress, MultiArchDisambiguator, SymbolManager, SymbolManagerConfig,
    SymbolMap,
};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .expect("usage: function_info <binary> [<from>=<to>]...");
    let mut config = SymbolManagerConfig::new();
    let mut disambiguator = None;
    while let Some(arg) = args.next() {
        if arg == "--debug-id" {
            let debug_id = args.next().expect("expected a debug ID after --debug-id");
            let debug_id = debug_id.parse().expect("invalid debug ID");
            disambiguator = Some(MultiArchDisambiguator::DebugId(debug_id));
            continue;
        }
        let (from, to) = arg.split_once('=').expect("expected <from>=<to>");
        config = config.redirect_path_prefix(from, to);
    }
    let symbol_manager = SymbolManager::with_config(config);
    let symbol_map = symbol_manager
        .load_symbol_map_for_binary_at_path(Path::new(&path), disambiguator)
        .await
        .unwrap();
    let symbols: Vec<(u32, String)> = symbol_map
        .iter_symbols()
        .map(|(address, name)| (address, name.into_owned()))
        .collect();
    let mut seen_starts = HashSet::new();
    for (address, symbol_name) in symbols {
        let Some(info) = symbol_map
            .lookup_function_info(LookupAddress::Relative(address))
            .await
        else {
            continue;
        };
        if !seen_starts.insert(info.start_address) {
            continue;
        }
        let symbol_name = (info.start_address == address).then_some(symbol_name.as_str());
        print_function(&symbol_map, &info, symbol_name);
    }
}

fn print_function(symbol_map: &SymbolMap, info: &FunctionInfo, symbol_name: Option<&str>) {
    println!(
        "{:#x} size {:#x} {}",
        info.start_address,
        info.size,
        symbol_name.unwrap_or("<no symbol>")
    );
    for (index, pos) in info.source_positions.iter().enumerate() {
        let function_name = pos
            .function_name
            .map(|handle| symbol_map.resolve_function_name(handle));
        let file = pos
            .file
            .map(|handle| symbol_map.resolve_source_file_path(handle));
        println!(
            "  pos {index} parent {:?} {} {}:{}",
            pos.parent,
            function_name.as_deref().unwrap_or("?"),
            file.as_ref().map_or("?", |file| file.raw_path()),
            pos.line.unwrap_or(0)
        );
    }
    for range in &info.code_ranges {
        println!("  +{:#x} -> {:?}", range.offset, range.source_position);
    }
}
