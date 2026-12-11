//! Streaming audio reader that downloads while playing.
//!
//! Implements a Read + Seek trait that blocks when data isn't yet downloaded.

use anyhow::{Context, Result, bail};
use reqwest::Client;
use std::fs::{File, OpenOptions};
use std::io::{Error, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::watch::Sender;
use tokio::task::AbortHandle;

static STREAM_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DownloadStatus {
    #[default]
    InProgress,
    Done,
    Error,
}

#[derive(Default)]
struct StreamingProgress {
    /// How many bytes have been written to the temp file.
    downloaded: u64,
    /// Total content length (0 if unknown until download finishes).
    total: u64,
    /// Download lifecycle status.
    status: DownloadStatus,
    /// Error message when `status == DownloadStatus::Error`.
    error: Option<String>,
}

struct StreamingState {
    progress: Mutex<StreamingProgress>,
    condvar: Condvar,
}

impl StreamingState {
    fn new() -> Self {
        Self {
            progress: Mutex::new(StreamingProgress::default()),
            condvar: Condvar::new(),
        }
    }

    fn lock_progress(&self) -> MutexGuard<'_, StreamingProgress> {
        self.progress.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A streaming reader that downloads data while allowing reads.
/// Blocks on read()/seek() when the requested position hasn't been downloaded yet.
pub struct StreamingReader {
    /// Shared state between the reader and downloader.
    state: Arc<StreamingState>,
    /// Dedicated read handle on the temp file (independent cursor from writer).
    file: File,
    /// Unique temp path for cleanup on drop.
    tmp_path: PathBuf,
    /// Handle to cancel background writer on drop.
    writer: AbortHandle,
}

impl Drop for StreamingReader {
    fn drop(&mut self) {
        self.writer.abort();

        // Clean up temp file if download did not complete and rename.
        let status = self.state.lock_progress().status;
        if status != DownloadStatus::Done {
            let _ = std::fs::remove_file(&self.tmp_path);
        }
    }
}

fn make_unique_tmp_path(cache_path: &Path) -> PathBuf {
    let seq = STREAM_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = cache_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("stream");
    let tmp_name = format!("{}.part.{}.{}", file_name, pid, seq);
    cache_path.with_file_name(tmp_name)
}

impl StreamingReader {
    /// Create a new streaming reader, starting the background download.
    /// Progress updates are sent to `progress_tx` via a watch channel.
    pub async fn new(
        http: &reqwest::Client,
        url: &str,
        cache_path: PathBuf,
        cookie: Option<&str>,
        progress_tx: Sender<(u64, u64)>,
    ) -> Result<Self> {
        let state = Arc::new(StreamingState::new());

        if let Some(parent) = cache_path.parent() {
            std::fs::create_dir_all(parent).context("create streaming cache dir")?;
        }
        let tmp_path = make_unique_tmp_path(&cache_path);
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .truncate(true)
            .open(&tmp_path)
            .context("create streaming temp file")?;

        let download = download_streaming(
            http.clone(),
            url.to_string(),
            tmp_path.clone(),
            cache_path,
            state.clone(),
            cookie.map(|s| s.to_string()),
            progress_tx,
        );

        let state_clone = state.clone();
        let hnd = tokio::spawn(async move {
            if let Err(e) = download.await {
                let mut prog = state.lock_progress();
                prog.error = Some(e.to_string());
                prog.status = DownloadStatus::Error;
                state.condvar.notify_all();
            }
        });

        Ok(Self {
            state: state_clone,
            file,
            tmp_path,
            writer: hnd.abort_handle(),
        })
    }

    pub fn tmp_path(&self) -> PathBuf {
        self.tmp_path.clone()
    }

    /// Wait until at least one byte at `pos` is available, or download completes/fails.
    fn wait_for_position(&self, pos: u64) -> std::io::Result<()> {
        let mut prog = self.state.lock_progress();
        loop {
            match prog.status {
                DownloadStatus::Done => return Ok(()),
                DownloadStatus::Error => {
                    let msg = prog
                        .error
                        .clone()
                        .unwrap_or_else(|| "download failed".to_string());
                    return Err(Error::other(msg));
                }
                DownloadStatus::InProgress => {
                    if pos < prog.downloaded {
                        return Ok(());
                    }
                    prog = self
                        .state
                        .condvar
                        .wait_timeout(prog, Duration::from_secs(1))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            }
        }
    }

    /// Wait until `target_pos` is within downloaded bounds (for Seek).
    fn wait_until_downloaded(&self, target_pos: u64) -> std::io::Result<()> {
        let mut prog = self.state.lock_progress();
        loop {
            match prog.status {
                DownloadStatus::Done => return Ok(()),
                DownloadStatus::Error => {
                    let msg = prog
                        .error
                        .clone()
                        .unwrap_or_else(|| "download failed".to_string());
                    return Err(Error::other(msg));
                }
                DownloadStatus::InProgress => {
                    if target_pos <= prog.downloaded {
                        return Ok(());
                    }
                    prog = self
                        .state
                        .condvar
                        .wait_timeout(prog, Duration::from_secs(1))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            }
        }
    }

    /// Wait until total length is known (either from Content-Length or completion).
    fn wait_for_total_size(&self) -> std::io::Result<u64> {
        let mut prog = self.state.lock_progress();
        loop {
            match prog.status {
                DownloadStatus::Done => return Ok(prog.downloaded),
                DownloadStatus::Error => {
                    let msg = prog
                        .error
                        .clone()
                        .unwrap_or_else(|| "download failed".to_string());
                    return Err(Error::other(msg));
                }
                DownloadStatus::InProgress => {
                    if prog.total > 0 {
                        return Ok(prog.total);
                    }
                    prog = self
                        .state
                        .condvar
                        .wait_timeout(prog, Duration::from_secs(1))
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            }
        }
    }
}

impl Read for StreamingReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let pos = self.file.stream_position()?;
        self.wait_for_position(pos)?;
        self.file.read(buf)
    }
}

impl Seek for StreamingReader {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let new_pos = match pos {
            SeekFrom::Start(p) => p,
            SeekFrom::End(offset) => {
                let total = self.wait_for_total_size()?;
                let target = total as i128 + offset as i128;
                if target < 0 {
                    return Err(Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "invalid seek to a negative position",
                    ));
                }
                target as u64
            }
            SeekFrom::Current(offset) => {
                let current = self.file.stream_position()?;
                let target = current as i128 + offset as i128;
                if target < 0 {
                    return Err(Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "invalid seek to a negative position",
                    ));
                }
                target as u64
            }
        };

        self.wait_until_downloaded(new_pos)?;
        self.file.seek(SeekFrom::Start(new_pos))
    }
}

async fn download_streaming(
    http: Client,
    url: String,
    tmp_path: PathBuf,
    cache_path: PathBuf,
    state: Arc<StreamingState>,
    cookie: Option<String>,
    progress_tx: Sender<(u64, u64)>,
) -> Result<()> {
    let mut request = http.get(url);
    if let Some(cookie) = cookie {
        request = request.header("Cookie", cookie);
    }
    let response = request.send().await.context("send streaming request")?;
    let mut response = response
        .error_for_status()
        .context("streaming response status")?;

    let expected_total = response.content_length().unwrap_or(0);
    {
        let mut prog = state.lock_progress();
        prog.total = expected_total;
        state.condvar.notify_all();
    }

    let mut file = OpenOptions::new()
        .append(true)
        .open(&tmp_path)
        .context("open streaming temp file for write")?;

    let mut downloaded: u64 = 0;

    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(e) => bail!("download chunk error: {}", e),
        };

        if chunk.is_empty() {
            continue;
        }

        file.write_all(&chunk).context("write streaming chunk")?;
        file.flush().context("flush streaming chunk")?;

        downloaded = downloaded.saturating_add(chunk.len() as u64);
        {
            let mut prog = state.lock_progress();
            prog.downloaded = downloaded;
            let _ = progress_tx.send((downloaded, prog.total));
            state.condvar.notify_all();
        }
    }

    if downloaded == 0 {
        bail!("downloaded audio stream is empty");
    }
    if expected_total > 0 && downloaded < expected_total {
        bail!(
            "incomplete audio download: got {} of {} bytes",
            downloaded,
            expected_total
        );
    }

    drop(file);
    std::fs::rename(&tmp_path, &cache_path).context("rename streaming temp file")?;

    {
        let mut prog = state.lock_progress();
        prog.downloaded = downloaded;
        prog.total = downloaded;
        prog.status = DownloadStatus::Done;
        let _ = progress_tx.send((downloaded, downloaded));
        state.condvar.notify_all();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unique_tmp_path_differs_per_call() {
        let base = PathBuf::from("/tmp/12345__exhigh.audio");
        let p1 = make_unique_tmp_path(&base);
        let p2 = make_unique_tmp_path(&base);
        assert_ne!(p1, p2);
        assert_eq!(p1.parent(), base.parent());
    }

    #[test]
    fn test_streaming_reader_wait_wakes_on_completion_and_end_seek() {
        let dir = std::env::temp_dir().join(format!("tune_stream_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tmp_path = dir.join("sample.part");
        let payload = b"hello-streaming-audio-bytes";
        std::fs::write(&tmp_path, payload).unwrap();

        let state = Arc::new(StreamingState::new());
        {
            let mut prog = state.lock_progress();
            prog.downloaded = payload.len() as u64;
            prog.total = 0; // simulate chunked response without Content-Length
            prog.status = DownloadStatus::Done;
        }

        let file = File::open(&tmp_path).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let hnd = rt.spawn(async {});
        let mut reader = StreamingReader {
            state,
            file,
            tmp_path: tmp_path.clone(),
            writer: hnd.abort_handle(),
        };

        // SeekFrom::End(0) should return downloaded length even when Content-Length was 0.
        let end_pos = reader.seek(SeekFrom::End(0)).unwrap();
        assert_eq!(end_pos, payload.len() as u64);

        // SeekFrom::Start(0) and read back full payload.
        reader.seek(SeekFrom::Start(0)).unwrap();
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, payload);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
