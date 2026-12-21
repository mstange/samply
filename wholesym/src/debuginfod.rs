use std::collections::{btree_map, BTreeMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::AsyncBufReadExt;

use crate::downloader::{Downloader, DownloaderObserver};
use crate::DownloadError;

const OFFICIAL_DEBUGINFOD_BINARY: &str = "debuginfod-find";

pub struct DebuginfodDownloader(DebuginfodDownloaderInner);

#[derive(Clone)]
pub enum DebuginfodRequestType {
    Debuginfo,
    Executable,
    Source(String),
}
impl DebuginfodRequestType {
    fn subcommand(&self) -> &'static str {
        match self {
            DebuginfodRequestType::Debuginfo => "debuginfo",
            DebuginfodRequestType::Executable => "executable",
            DebuginfodRequestType::Source(_) => "source",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DebuginfodError {
    #[error("Unknown debuginfod error: {0}")]
    UnknownDebuginfodError(String),
}

enum DebuginfodDownloaderInner {
    #[allow(unused)]
    Official(OfficialDebuginfodDownloader),
    Manual(ManualDebuginfodDownloader),
}

impl DebuginfodDownloader {
    pub fn new(
        debuginfod_cache_dir_if_not_installed: Option<PathBuf>,
        mut servers_and_caches: Vec<(String, PathBuf)>,
        downloader: Option<Arc<Downloader>>,
    ) -> Self {
        // Use status() rather than spawn() so that we wait for the child to exit.
        // Otherwise it would stay around as a zombie process until samply exits.
        let is_debuginfod_installed = std::process::Command::new(OFFICIAL_DEBUGINFOD_BINARY)
            .arg("--version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        let mut debuginfod_urls: Vec<String> = std::env::var("DEBUGINFOD_URLS")
            .unwrap_or_default()
            .split_ascii_whitespace()
            .flat_map(String::from_str)
            .collect();

        if is_debuginfod_installed {
            for (server, _) in servers_and_caches {
                if !debuginfod_urls.contains(&server) {
                    debuginfod_urls.push(server);
                }
            }
            return Self(DebuginfodDownloaderInner::Official(
                OfficialDebuginfodDownloader {
                    all_urls: debuginfod_urls,
                    observer: None,
                },
            ));
        }

        if let Some(cache_dir) = debuginfod_cache_dir_if_not_installed {
            if !debuginfod_urls.is_empty() {
                let mut servers_from_env = Vec::new();
                for url in debuginfod_urls {
                    servers_from_env.push((url.to_string(), cache_dir.clone()));
                }
                let extra_servers = std::mem::replace(&mut servers_and_caches, servers_from_env);
                servers_and_caches.extend(extra_servers);
            }
        }

        Self(DebuginfodDownloaderInner::Manual(
            ManualDebuginfodDownloader {
                servers_and_caches,
                observer: None,
                downloader: downloader.unwrap_or_default(),
            },
        ))
    }

    #[allow(unused)]
    pub async fn get_file_only_cached(
        &self,
        buildid: &str,
        file_type: DebuginfodRequestType,
    ) -> Option<PathBuf> {
        match &self.0 {
            DebuginfodDownloaderInner::Official(official) => {
                official.get_file_only_cached(buildid, file_type).await
            }
            DebuginfodDownloaderInner::Manual(manual) => {
                manual.get_file_only_cached(buildid, file_type).await
            }
        }
    }

    pub async fn get_file(
        &self,
        buildid: &str,
        file_type: DebuginfodRequestType,
    ) -> Option<PathBuf> {
        match &self.0 {
            DebuginfodDownloaderInner::Official(official) => {
                official.get_file(buildid, file_type).await
            }
            DebuginfodDownloaderInner::Manual(manual) => manual.get_file(buildid, file_type).await,
        }
    }

    /// Set the observer for this downloader.
    ///
    /// The observer can be used for logging, displaying progress bars, informing
    /// automatic expiration of cached files, and so on.
    ///
    /// See the [`DownloaderObserver`] trait for more information.
    pub fn set_observer(&mut self, observer: Option<Arc<dyn DownloaderObserver>>) {
        match &mut self.0 {
            DebuginfodDownloaderInner::Official(official) => official.set_observer(observer),
            DebuginfodDownloaderInner::Manual(manual) => manual.set_observer(observer),
        }
    }
}

/// Uses debuginfod-find on the shell
struct OfficialDebuginfodDownloader {
    all_urls: Vec<String>,
    observer: Option<Arc<dyn DownloaderObserver>>,
}

impl OfficialDebuginfodDownloader {
    pub fn set_observer(&mut self, observer: Option<Arc<dyn DownloaderObserver>>) {
        self.observer = observer;
    }

    pub async fn get_file_only_cached(
        &self,
        _buildid: &str,
        _file_type: DebuginfodRequestType,
    ) -> Option<PathBuf> {
        None // TODO: debuginfod-find doesn't seem to have a 'get cached without fetch' option, skip it.
    }

    pub async fn get_file(
        &self,
        buildid: &str,
        file_type: DebuginfodRequestType,
    ) -> Option<PathBuf> {
        if self.all_urls.is_empty() {
            // Without any server URLs, debuginfod-find fails without even
            // checking its cache. Don't bother spawning it.
            return None;
        }

        let mut cmd = tokio::process::Command::new(OFFICIAL_DEBUGINFOD_BINARY);
        cmd.env("DEBUGINFOD_URLS", self.all_urls.join(" "));

        // Kill debuginfod-find if the returned future is dropped, so that
        // canceled requests also cancel the download.
        cmd.kill_on_drop(true);

        if self.observer.is_some() {
            cmd.arg("-vv"); // need verbose output for reporting to observer
        }
        cmd.arg(file_type.subcommand()).arg(buildid);
        if let DebuginfodRequestType::Source(source_file) = &file_type {
            cmd.arg(source_file);
        }

        cmd.stdin(Stdio::null()).stdout(Stdio::piped());
        // Only capture stderr if we parse it. If nobody reads from the pipe,
        // debuginfod-find could block once the pipe buffer is full.
        cmd.stderr(if self.observer.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });

        let mut child = cmd.spawn().ok()?;

        // Parse the verbose output in a separate task. If this future is dropped,
        // the child is killed, the task sees the end of stderr, and it reports
        // the outstanding downloads as canceled.
        let stderr_task = match (child.stderr.take(), self.observer.clone()) {
            (Some(stderr), Some(observer)) => Some(tokio::spawn(report_debuginfod_find_progress(
                stderr, observer,
            ))),
            _ => None,
        };

        let output = child.wait_with_output().await;
        if let Some(stderr_task) = stderr_task {
            // Wait for the task so that the observer has seen all events by the time we return.
            let _ = stderr_task.await;
        }
        let output = output.ok()?;
        if !output.status.success() {
            return None;
        }

        // On success, debuginfod-find prints the path to the cached file.
        let stdout = String::from_utf8(output.stdout).ok()?;
        let path = stdout.lines().next()?;
        if path.is_empty() {
            return None;
        }
        Some(PathBuf::from(path))
    }
}

/// The observer state of one of the URLs which debuginfod-find queries in parallel.
struct DebuginfodFindDownload {
    download_id: u64,
    start: Instant,
    state: DebuginfodFindDownloadState,
}

enum DebuginfodFindDownloadState {
    Connecting,
    Started {
        time_until_headers: Duration,
    },
    /// The observer has received the one terminal call for this download.
    Finished,
}

/// Parses the stderr output of `debuginfod-find -vv` and turns it into observer calls.
///
/// The output format is not a stable API. The patterns below were written against
/// elfutils 0.190. Lines which we don't recognize are ignored. Any download which
/// has not finished when stderr is closed is reported as canceled, so that the
/// observer gets exactly one terminal call for each download.
///
/// Example output for a successful download:
///
/// ```text
/// debuginfod_find_debuginfo 2f47d490170763b8b8e0064675d234bfede6c1db
/// server urls "https://debuginfod.ubuntu.com"
/// checking build-id
/// checking cache dir /home/user/.cache/debuginfod_client
/// using timeout 90
/// init server 0 https://debuginfod.ubuntu.com/buildid
/// url 0 https://debuginfod.ubuntu.com/buildid/2f47d490170763b8b8e0064675d234bfede6c1db/debuginfo
/// query 1 urls in parallel
/// Progress 1 / 0
/// header HTTP/2 200
/// header x-debuginfod-size: 119528
/// committed to url 0
/// server response No error
/// got file from server
/// found /home/user/.cache/debuginfod_client/2f47d490170763b8b8e0064675d234bfede6c1db/debuginfo (fd=5)
/// ```
///
/// Failed requests print `url <index> <error message>`, for example
/// `url 0 The requested URL returned error: 404` or
/// `url 0 Could not resolve host: example.invalid`.
async fn report_debuginfod_find_progress(
    stderr: impl tokio::io::AsyncRead + Unpin,
    observer: Arc<dyn DownloaderObserver>,
) {
    let mut buildid = None;
    let mut cache_dir = None;
    // Keyed by the URL index. A map rather than a Vec, so that a huge index in
    // the output can't make us allocate a huge Vec.
    let mut downloads: BTreeMap<usize, DebuginfodFindDownload> = BTreeMap::new();
    let mut committed_index = None;
    let mut uncompressed_size = None;
    let mut bytes_so_far = 0;

    let mut lines = tokio::io::BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            [command, id, ..] if command.starts_with("debuginfod_find_") => {
                buildid = Some(id.to_string());
            }
            ["checking", "cache", "dir", ..] => {
                cache_dir = line.strip_prefix("checking cache dir ").map(PathBuf::from);
            }
            ["query", _, "urls", "in", "parallel"] => {
                // The file was not in the cache.
                if let (Some(cache_dir), Some(buildid)) = (&cache_dir, &buildid) {
                    observer.on_file_missed(&cache_dir.join(buildid));
                }
            }
            ["found", ..] if committed_index.is_none() => {
                // The file was found in the cache. The line looks like
                // "found /path/to/file (fd=5)".
                if let Some(rest) = line.strip_prefix("found ") {
                    let path = rest.rsplit_once(" (fd=").map_or(rest, |(path, _)| path);
                    observer.on_file_accessed(Path::new(path));
                }
            }
            ["url", index, ..] => {
                let Ok(index) = index.parse::<usize>() else {
                    continue;
                };
                let Some(message) = line.splitn(3, ' ').nth(2) else {
                    continue;
                };
                match downloads.entry(index) {
                    btree_map::Entry::Vacant(entry) => {
                        // The first line for each index announces the URL.
                        let download_id = crate::downloader::next_download_id();
                        observer.on_new_download_before_connect(download_id, message);
                        entry.insert(DebuginfodFindDownload {
                            download_id,
                            start: Instant::now(),
                            state: DebuginfodFindDownloadState::Connecting,
                        });
                    }
                    btree_map::Entry::Occupied(mut entry) => {
                        let download = entry.get_mut();
                        // Any later line for this index is an error message.
                        if !matches!(download.state, DebuginfodFindDownloadState::Finished) {
                            download.state = DebuginfodFindDownloadState::Finished;
                            observer.on_download_failed(
                                download.download_id,
                                download_error_from_message(message),
                            );
                        }
                    }
                }
            }
            ["committed", "to", "url", index] => {
                let Ok(index) = index.parse::<usize>() else {
                    continue;
                };
                committed_index = Some(index);
                // debuginfod-find stops querying the other servers.
                for (&i, download) in downloads.iter_mut() {
                    if !matches!(download.state, DebuginfodFindDownloadState::Connecting) {
                        continue;
                    }
                    if i == index {
                        download.state = DebuginfodFindDownloadState::Started {
                            time_until_headers: download.start.elapsed(),
                        };
                        observer.on_download_started(download.download_id);
                    } else {
                        download.state = DebuginfodFindDownloadState::Finished;
                        observer.on_download_canceled(download.download_id);
                    }
                }
            }
            ["header", name, value] if name.eq_ignore_ascii_case("x-debuginfod-size:") => {
                if let Ok(size) = value.parse::<u64>() {
                    uncompressed_size = Some(size);
                }
            }
            ["Progress", bytes, "/", total_bytes] => {
                // Progress lines are also printed before any server has been committed to.
                // We can only attribute them to a download after the commit.
                let Some(download) = committed_index.and_then(|i| downloads.get(&i)) else {
                    continue;
                };
                let (Ok(bytes), Ok(total_bytes)) = (bytes.parse::<u64>(), total_bytes.parse())
                else {
                    continue;
                };
                bytes_so_far = bytes;
                // A total of 0 means that the size is unknown.
                let total_bytes = Some(total_bytes).filter(|&total| total != 0);
                observer.on_download_progress(download.download_id, bytes, total_bytes);
            }
            ["got", "file", "from", "server"] => {
                let Some(download) = committed_index.and_then(|i| downloads.get_mut(&i)) else {
                    continue;
                };
                if let DebuginfodFindDownloadState::Started { time_until_headers } = download.state
                {
                    download.state = DebuginfodFindDownloadState::Finished;
                    observer.on_download_completed(
                        download.download_id,
                        uncompressed_size.unwrap_or(bytes_so_far),
                        time_until_headers,
                        download.start.elapsed(),
                    );
                }
            }
            ["Server", "query", "failed:", ..] => {
                // The overall request failed. Report every download which hasn't
                // finished yet as failed.
                let message = line.strip_prefix("Server query failed: ").unwrap_or(&line);
                for download in downloads.values_mut() {
                    if !matches!(download.state, DebuginfodFindDownloadState::Finished) {
                        download.state = DebuginfodFindDownloadState::Finished;
                        observer.on_download_failed(
                            download.download_id,
                            download_error_from_message(message),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    // stderr was closed. This happens when debuginfod-find exits, or when it was
    // killed because the request was dropped.
    for download in downloads.into_values() {
        if !matches!(download.state, DebuginfodFindDownloadState::Finished) {
            observer.on_download_canceled(download.download_id);
        }
    }
}

fn download_error_from_message(message: &str) -> DownloadError {
    if let Some(status) = message
        .strip_prefix("The requested URL returned error: ")
        .and_then(|status| status.trim().parse::<u16>().ok())
    {
        return DownloadError::StatusError(status);
    }
    DownloadError::Other(Box::new(DebuginfodError::UnknownDebuginfodError(
        message.to_string(),
    )))
}

/// A `debuginfod` client, used on non-Linux platforms or on Linux if debuginfod is not installed.
///
/// Does not use the official debuginfod's cache directory because the cache directory structure is not a stable API.
struct ManualDebuginfodDownloader {
    servers_and_caches: Vec<(String, PathBuf)>,
    observer: Option<Arc<dyn DownloaderObserver>>,
    downloader: Arc<Downloader>,
}

impl ManualDebuginfodDownloader {
    pub fn set_observer(&mut self, observer: Option<Arc<dyn DownloaderObserver>>) {
        self.observer = observer;
    }

    /// Return whether a file is found at `path`, and notify the observer if not.
    async fn check_file_exists(&self, path: &Path) -> bool {
        let file_exists = matches!(tokio::fs::metadata(path).await, Ok(meta) if meta.is_file());
        if !file_exists {
            if let Some(observer) = self.observer.as_deref() {
                observer.on_file_missed(path);
            }
        }
        file_exists
    }

    pub async fn get_file_only_cached(
        &self,
        buildid: &str,
        file_type: DebuginfodRequestType,
    ) -> Option<PathBuf> {
        if matches!(file_type, DebuginfodRequestType::Source(_)) {
            // Source files are not supported yet, see get_file.
            return None;
        }
        for (_server_base_url, cache_dir) in &self.servers_and_caches {
            let cached_file_path = cache_dir.join(buildid).join(file_type.subcommand());
            if self.check_file_exists(&cached_file_path).await {
                if let Some(observer) = self.observer.as_deref() {
                    observer.on_file_accessed(&cached_file_path);
                }
                return Some(cached_file_path);
            }
        }
        None
    }

    pub async fn get_file(
        &self,
        buildid: &str,
        file_type: DebuginfodRequestType,
    ) -> Option<PathBuf> {
        if matches!(file_type, DebuginfodRequestType::Source(_)) {
            // Source files are not supported yet. This would need a cache path
            // for each source file, and URLs that match what debuginfod servers
            // expect: source paths can contain "../" segments and characters
            // like "?" or "#" which need escaping.
            return None;
        }
        if let Some(f) = self.get_file_only_cached(buildid, file_type.clone()).await {
            return Some(f);
        }

        for (server_base_url, cache_dir) in &self.servers_and_caches {
            if let Some(file) = self
                .get_file_from_server(buildid, file_type.clone(), server_base_url, cache_dir)
                .await
            {
                return Some(file);
            }
        }
        None
    }

    async fn get_file_from_server(
        &self,
        buildid: &str,
        file_type: DebuginfodRequestType,
        server_base_url: &str,
        cache_dir: &Path,
    ) -> Option<PathBuf> {
        let subcommand = file_type.subcommand();
        let dest_path = cache_dir.join(buildid).join(subcommand);
        let server_base_url = server_base_url.trim_end_matches('/');
        let url = format!("{server_base_url}/buildid/{buildid}/{subcommand}");

        let download = self
            .downloader
            .initiate_download(&url, self.observer.clone())
            .await
            .ok()?;
        download.download_to_file(&dest_path).await.ok()?;

        Some(dest_path)
    }
}

#[cfg(test)]
mod debuginfod_find_progress_tests {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::report_debuginfod_find_progress;
    use crate::downloader::DownloaderObserver;
    use crate::DownloadError;

    /// Records observer calls. Download ids are replaced by their order of
    /// appearance, because the real ids come from a global counter.
    #[derive(Default)]
    struct RecordingObserver {
        events: Mutex<Vec<String>>,
        ids: Mutex<HashMap<u64, usize>>,
    }

    impl RecordingObserver {
        fn id(&self, download_id: u64) -> usize {
            let mut ids = self.ids.lock().unwrap();
            let next = ids.len();
            *ids.entry(download_id).or_insert(next)
        }
        fn push(&self, event: String) {
            self.events.lock().unwrap().push(event);
        }
    }

    impl DownloaderObserver for RecordingObserver {
        fn on_new_download_before_connect(&self, download_id: u64, url: &str) {
            let id = self.id(download_id);
            self.push(format!("new {id} {url}"));
        }
        fn on_download_started(&self, download_id: u64) {
            let id = self.id(download_id);
            self.push(format!("started {id}"));
        }
        fn on_download_progress(&self, download_id: u64, bytes: u64, total: Option<u64>) {
            let id = self.id(download_id);
            self.push(format!("progress {id} {bytes} {total:?}"));
        }
        fn on_download_completed(
            &self,
            download_id: u64,
            uncompressed_size_in_bytes: u64,
            _time_until_headers: Duration,
            _time_until_completed: Duration,
        ) {
            let id = self.id(download_id);
            self.push(format!("completed {id} {uncompressed_size_in_bytes}"));
        }
        fn on_download_failed(&self, download_id: u64, reason: DownloadError) {
            let id = self.id(download_id);
            let reason = match reason {
                DownloadError::StatusError(status) => format!("status {status}"),
                _ => "other".to_string(),
            };
            self.push(format!("failed {id} {reason}"));
        }
        fn on_download_canceled(&self, download_id: u64) {
            let id = self.id(download_id);
            self.push(format!("canceled {id}"));
        }
        fn on_file_created(&self, path: &Path, _size_in_bytes: u64) {
            self.push(format!("created {}", path.display()));
        }
        fn on_file_accessed(&self, path: &Path) {
            self.push(format!("accessed {}", path.display()));
        }
        fn on_file_missed(&self, path: &Path) {
            self.push(format!("missed {}", path.display()));
        }
    }

    async fn events_for(stderr: &str) -> Vec<String> {
        let observer = Arc::new(RecordingObserver::default());
        report_debuginfod_find_progress(stderr.as_bytes(), observer.clone()).await;
        let events = observer.events.lock().unwrap().clone();
        events
    }

    #[tokio::test]
    async fn successful_download() {
        let events = events_for(
            "debuginfod_find_debuginfo 2f47
checking cache dir /cache
url 0 https://a.example/buildid/2f47/debuginfo
query 1 urls in parallel
Progress 1 / 0
header x-debuginfod-size: 119528
committed to url 0
Progress 50000 / 100000
got file from server
found /cache/2f47/debuginfo (fd=5)
",
        )
        .await;
        assert_eq!(
            events,
            [
                "new 0 https://a.example/buildid/2f47/debuginfo",
                "missed /cache/2f47",
                "started 0",
                "progress 0 50000 Some(100000)",
                "completed 0 119528",
            ]
        );
    }

    #[tokio::test]
    async fn other_servers_are_canceled_on_commit() {
        let events = events_for(
            "url 0 https://a.example/x
url 1 https://b.example/x
committed to url 1
got file from server
",
        )
        .await;
        assert_eq!(
            events,
            [
                "new 0 https://a.example/x",
                "new 1 https://b.example/x",
                "canceled 0",
                "started 1",
                "completed 1 0",
            ]
        );
    }

    #[tokio::test]
    async fn failures_and_unfinished_downloads() {
        let events = events_for(
            "url 0 https://a.example/x
url 0 The requested URL returned error: 404
url 1 https://b.example/x
",
        )
        .await;
        // Download 1 never finished, so it's canceled when stderr closes.
        assert_eq!(
            events,
            [
                "new 0 https://a.example/x",
                "failed 0 status 404",
                "new 1 https://b.example/x",
                "canceled 1",
            ]
        );
    }

    #[tokio::test]
    async fn huge_url_index() {
        let events = events_for(&format!("url {} https://a.example/x\n", usize::MAX)).await;
        assert_eq!(events, ["new 0 https://a.example/x", "canceled 0"]);
    }
}
