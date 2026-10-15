use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use symsrv::{parse_nt_symbol_path, NtSymbolPathEntry};

/// The configuration of a [`SymbolManager`](crate::SymbolManager).
///
/// Allows specifying various sources of symbol files.
#[derive(Debug, Clone, Default)]
pub struct SymbolManagerConfig {
    pub(crate) redirect_paths: HashMap<PathBuf, PathBuf>,
    pub(crate) redirect_path_prefixes: Vec<(PathBuf, PathBuf)>,
    pub(crate) respect_nt_symbol_path: bool,
    pub(crate) default_nt_symbol_path: Option<String>,
    pub(crate) breakpad_directories_readonly: Vec<PathBuf>,
    pub(crate) breakpad_servers: Vec<(String, PathBuf)>,
    pub(crate) breakpad_symindex_cache_dir: Option<PathBuf>,
    pub(crate) breakpad_negative_cache_ttl: Option<Duration>,
    pub(crate) windows_servers: Vec<(String, PathBuf)>,
    pub(crate) use_debuginfod: bool,
    pub(crate) use_spotlight: bool,
    pub(crate) debuginfod_cache_dir_if_not_installed: Option<PathBuf>,
    pub(crate) debuginfod_servers: Vec<(String, PathBuf)>,
    pub(crate) extra_symbol_directories: Vec<PathBuf>,
    pub(crate) simpleperf_binary_cache_directories: Vec<PathBuf>,
    pub(crate) user_agent: Option<String>,
    pub(crate) jit_tier_frames: bool,
}

impl SymbolManagerConfig {
    /// Create a new `SymbolManagerConfig` in its default state.
    pub fn new() -> Self {
        Self::default()
    }

    /// For use in tests. Add a path which, when opened, opens a file at a different path instead.
    ///
    /// This can be used to test debug files which refer to other files on the file system with
    /// absolute paths, by redirecting those absolute paths to a path in the test fixtures directory.
    pub fn redirect_path_for_testing(
        mut self,
        redirect_path: impl Into<PathBuf>,
        dest_path: impl Into<PathBuf>,
    ) -> Self {
        self.redirect_paths
            .insert(redirect_path.into(), dest_path.into());
        self
    }

    /// Redirect all local file paths which start with `from_prefix` to the same
    /// relative path under `to_prefix`.
    ///
    /// This is useful when debug files refer to other files with absolute paths that
    /// were valid on a different machine, for example the object files referenced by
    /// a mach-O binary's debug map. Prefixes are matched by whole path components.
    pub fn redirect_path_prefix(
        mut self,
        from_prefix: impl Into<PathBuf>,
        to_prefix: impl Into<PathBuf>,
    ) -> Self {
        self.redirect_path_prefixes
            .push((from_prefix.into(), to_prefix.into()));
        self
    }

    /// Apply the redirects from [`SymbolManagerConfig::redirect_path_for_testing`] and
    /// [`SymbolManagerConfig::redirect_path_prefix`] to `path`.
    pub(crate) fn redirected_path(&self, path: &Path) -> PathBuf {
        if let Some(dest) = self.redirect_paths.get(path) {
            return dest.clone();
        }
        for (from_prefix, to_prefix) in &self.redirect_path_prefixes {
            if let Ok(rest) = path.strip_prefix(from_prefix) {
                return to_prefix.join(rest);
            }
        }
        path.to_owned()
    }

    /// Whether to import Windows symbol path configuration from the
    /// `_NT_SYMBOL_PATH` environment variable.
    pub fn respect_nt_symbol_path(mut self, respect: bool) -> Self {
        self.respect_nt_symbol_path = respect;
        self
    }

    /// Set a fallback value for the Windows symbol path which is used
    /// if `respect_nt_symbol_path` is false or if the `_NT_SYMBOL_PATH`
    /// environment variable is not set.
    ///
    /// Example: `"srv**https://msdl.microsoft.com/download/symbols"`
    pub fn default_nt_symbol_path(mut self, default_env_val: impl Into<String>) -> Self {
        self.default_nt_symbol_path = Some(default_env_val.into());
        self
    }

    pub(crate) fn effective_nt_symbol_path(&self) -> Option<Vec<NtSymbolPathEntry>> {
        let respected_env_value = if self.respect_nt_symbol_path {
            std::env::var("_NT_SYMBOL_PATH").ok()
        } else {
            None
        };
        let mut path = match (respected_env_value, &self.default_nt_symbol_path) {
            (Some(env_var), _) => Some(parse_nt_symbol_path(&env_var)),
            (None, Some(default)) => Some(parse_nt_symbol_path(default)),
            (None, None) => None,
        };
        for (base_url, cache_dir) in &self.windows_servers {
            path.get_or_insert_with(Default::default)
                .push(NtSymbolPathEntry::Chain {
                    dll: "symsrv.dll".to_string(),
                    cache_paths: vec![symsrv::CachePath::Path(cache_dir.clone())],
                    urls: vec![base_url.clone()],
                })
        }
        path
    }

    /// Add a directory to search for breakpad symbol files.
    ///
    /// The first-added directory will be searched first. Directories added here
    /// are only used for reading.
    pub fn breakpad_symbol_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.breakpad_directories_readonly.push(dir.into());
        self
    }

    /// Add a server to search for breakpad symbol files, along with a local cache directory.
    ///
    /// This method can be called multiple times; the servers and caches will be tried in the order of those calls.
    pub fn breakpad_symbol_server(
        mut self,
        base_url: impl Into<String>,
        cache_dir: impl Into<PathBuf>,
    ) -> Self {
        self.breakpad_servers
            .push((base_url.into(), cache_dir.into()));
        self
    }

    /// Set a directory to cache symindex files in. These files are created while
    /// downloading sym files from Breakpad symbol servers, and when opening existing
    /// sym files without a corresponding symindex file.
    ///
    /// Only one directory of this type can be set. This directory is used for both
    /// reading and writing.
    pub fn breakpad_symindex_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.breakpad_symindex_cache_dir = Some(dir.into());
        self
    }

    /// Set the TTL for the in-memory negative cache for breakpad symbol server lookups.
    ///
    /// When set, paths for which all servers returned 404 are remembered in memory, and
    /// subsequent requests for the same path within the TTL return "not found" immediately
    /// without contacting the servers. Paths that failed with transient errors (5xx, 429,
    /// network failures) are never cached.
    ///
    /// By default no negative caching is performed.
    pub fn breakpad_negative_cache_ttl(mut self, ttl: Duration) -> Self {
        self.breakpad_negative_cache_ttl = Some(ttl);
        self
    }

    /// Add a server to search for Windows symbol files (pdb / exe / dll), along with a local cache directory.
    ///
    /// This method can be called multiple times; the servers and caches will be tried in the order of those calls.
    pub fn windows_symbol_server(
        mut self,
        base_url: impl Into<String>,
        cache_dir: impl Into<PathBuf>,
    ) -> Self {
        self.windows_servers
            .push((base_url.into(), cache_dir.into()));
        self
    }

    /// Whether debuginfod should be used, i.e. whether the servers in the `DEBUGINFOD_URLS`
    /// environment variable should be queried. Defaults to `false`, even if
    /// `DEBUGINFOD_URLS` is set.
    ///
    /// If `debuginfod-find` is found in `$PATH`, it is used for the requests, and it
    /// manages its own cache. Otherwise, wholesym's built-in client is used, which only
    /// queries the `DEBUGINFOD_URLS` servers if a cache directory has been specified with
    /// `debuginfod_cache_dir_if_not_installed`.
    pub fn use_debuginfod(mut self, flag: bool) -> Self {
        self.use_debuginfod = flag;
        self
    }

    /// If `use_debuginfod` is set, and debuginfod is not installed (e.g. on non-Linux), use this directory as a cache directory.
    pub fn debuginfod_cache_dir_if_not_installed(mut self, cache_dir: impl Into<PathBuf>) -> Self {
        self.debuginfod_cache_dir_if_not_installed = Some(cache_dir.into());
        self
    }

    /// Add a server to search for ELF debuginfo and executable files, along with a local cache directory.
    /// These servers are only consulted if `use_debuginfod` is set. They are queried in
    /// addition to the servers in the `DEBUGINFOD_URLS` environment variable.
    ///
    /// This method can be called multiple times. If `debuginfod-find` is found in `$PATH`,
    /// it queries all servers in parallel and ignores `cache_dir`, because it manages
    /// its own cache. Otherwise, wholesym's built-in client tries the servers from
    /// `DEBUGINFOD_URLS` first and then these servers in the order of those calls.
    pub fn extra_debuginfod_server(
        mut self,
        base_url: impl Into<String>,
        cache_dir: impl Into<PathBuf>,
    ) -> Self {
        self.debuginfod_servers
            .push((base_url.into(), cache_dir.into()));
        self
    }

    /// Whether symbolication of jitdump files reports a frame for the JIT code below
    /// each script function frame, such as a JS function. That frame has the raw
    /// name of the JIT code, which usually names the tier, for example
    /// "JSC-DFG: f#abc". It is repeated below every inlined function. Defaults to
    /// `false`, which only reports the script function frames.
    pub fn jit_tier_frames(mut self, jit_tier_frames: bool) -> Self {
        self.jit_tier_frames = jit_tier_frames;
        self
    }

    /// Whether to use the macOS Spotlight service (`mdfind`) to look up the location
    /// of dSYM files based on a mach-O UUID. Ignored on non-macOS.
    pub fn use_spotlight(mut self, use_spotlight: bool) -> Self {
        self.use_spotlight = use_spotlight;
        self
    }

    /// Add an additional directory that may contain symbol files.
    /// We will check "\<dir\>/\<binaryname\>" and "\<dir\>/\<debug_name\>".
    pub fn extra_symbol_directory(mut self, dir: impl Into<PathBuf>) -> Self {
        self.extra_symbol_directories.push(dir.into());
        self
    }

    /// Add a simpleperf "binary_cache" directory which will be checked for symbols.
    ///
    /// The simpleperf scripts pull files from the Android device into this directory.
    pub fn simpleperf_binary_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.simpleperf_binary_cache_directories.push(dir.into());
        self
    }

    /// Set the `User-Agent` header sent with all HTTP download requests.
    ///
    /// If not set, reqwest's default `User-Agent` is used.
    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = Some(user_agent.into());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirected_paths() {
        let config = SymbolManagerConfig::new()
            .redirect_path_for_testing("/a/exact.o", "/b/other.o")
            .redirect_path_prefix("/build/obj", "/home/user/obj");
        let redirected = |path: &str| config.redirected_path(Path::new(path));
        assert_eq!(redirected("/a/exact.o"), Path::new("/b/other.o"));
        assert_eq!(
            redirected("/build/obj/dir/file.o"),
            Path::new("/home/user/obj/dir/file.o")
        );
        // Prefixes only match whole path components.
        assert_eq!(
            redirected("/build/objdir/file.o"),
            Path::new("/build/objdir/file.o")
        );
        assert_eq!(redirected("/other/file.o"), Path::new("/other/file.o"));
    }
}
