//! Resumable, SHA-256 verified file downloads.
//!
//! Downloads are written to a sibling `.part` file and resumed with HTTP
//! `Range` requests when the server supports partial content. After the
//! transfer completes, the file is streamed through SHA-256 and verified
//! against the expected digest (when provided) before being atomically
//! renamed into place.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use sha2::{Digest, Sha256};

use crate::HubError;

/// Size of the streaming read buffer used for hashing (64 KiB).
const HASH_CHUNK_SIZE: usize = 64 * 1024;

/// Lifecycle stage of a download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadStage {
    /// Bytes are actively being transferred.
    Downloading,
    /// Transfer finished; the file is being hashed/verified.
    Verifying,
    /// Verification passed and the file is in its final location.
    Completed,
    /// The download was cancelled via the cancel flag.
    Cancelled,
    /// The download failed with an error.
    Failed,
}

/// Progress snapshot emitted during a download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadProgress {
    /// Bytes written so far (including any resumed prefix).
    pub downloaded_bytes: u64,
    /// Total expected size in bytes, if known from the server.
    pub total_bytes: Option<u64>,
    /// Current lifecycle stage.
    pub stage: DownloadStage,
    /// Error message when [`DownloadStage::Failed`].
    pub error: Option<String>,
}

/// Streams `path` through SHA-256 in 64 KiB chunks and returns the digest
/// as a lowercase hex string.
///
/// # Errors
///
/// Returns [`HubError::Io`] if the file cannot be opened or read.
pub fn sha256_file(path: &Path) -> Result<String, HubError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_CHUNK_SIZE];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        write!(hex, "{byte:02x}").map_err(|e| HubError::Io(std::io::Error::other(e)))?;
    }
    Ok(hex)
}

/// Builds the sibling `.part` path for `dest_path` (e.g. `model.gguf.part`).
fn part_path_for(dest_path: &Path) -> PathBuf {
    let mut os_str = dest_path.as_os_str().to_os_string();
    os_str.push(".part");
    PathBuf::from(os_str)
}

/// Builds the HTTP client, disabling proxy usage only for loopback URLs so
/// local test servers bypass Windows system proxies while real downloads
/// honor the system configuration.
fn build_client(url: &str) -> Result<reqwest::Client, HubError> {
    let mut builder = reqwest::Client::builder()
        .user_agent("basalt-ui/0.1")
        .timeout(Duration::from_secs(60));
    if url.starts_with("http://127.0.0.1") || url.starts_with("http://localhost") {
        builder = builder.no_proxy();
    }
    builder.build().map_err(|e| HubError::Http(e.to_string()))
}

/// Downloads `url` into `dest_path`, resuming from an existing `.part`
/// file when possible and verifying the result against `expected_sha256`.
///
/// Progress is reported through `on_progress`; the transfer aborts with
/// [`HubError::Cancelled`] when `cancel` is set. The `.part` file is kept
/// on failure/cancellation so a later call can resume.
///
/// # Errors
///
/// Returns [`HubError::Http`] on transport failures, [`HubError::Io`] on
/// filesystem errors, [`HubError::InvalidResponse`] for unexpected HTTP
/// statuses, [`HubError::Cancelled`] when cancellation is requested, and
/// [`HubError::ChecksumMismatch`] when the digest does not match.
#[expect(
    clippy::too_many_lines,
    reason = "sequential resumable download, SHA-256 verification, and atomic rename flow"
)]
pub fn download_file_resumable<F>(
    url: &str,
    dest_path: &Path,
    expected_sha256: Option<&str>,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<PathBuf, HubError>
where
    F: FnMut(DownloadProgress),
{
    if let Some(parent) = dest_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let part_path = part_path_for(dest_path);
    let existing_len = fs::metadata(&part_path).map_or(0, |m| m.len());
    if existing_len > 0 {
        log::info!(
            "http download resume: dest={} existing_part_bytes={}",
            dest_path.display(),
            existing_len
        );
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = rt.block_on(async {
        let client = build_client(url)?;
        let mut request = client.get(url);
        if existing_len > 0 {
            request = request.header("Range", format!("bytes={existing_len}-"));
        }
        let resp = request
            .send()
            .await
            .map_err(|e| HubError::Http(e.to_string()))?;
        let status = resp.status();

        let (start_offset, append) = if status == reqwest::StatusCode::PARTIAL_CONTENT {
            (existing_len, true)
        } else if status == reqwest::StatusCode::OK {
            (0u64, false)
        } else {
            return Err(HubError::InvalidResponse(format!(
                "unexpected status {status}"
            )));
        };

        let total_bytes = resp
            .content_length()
            .map(|len| len.saturating_add(start_offset));
        if append {
            log::info!(
                "http download resumed with Range: dest={} start_offset={} total_bytes={:?}",
                dest_path.display(),
                start_offset,
                total_bytes
            );
        } else if existing_len > 0 {
            log::warn!(
                "http download server ignored Range: dest={} discarded_part_bytes={} restarting_from=0",
                dest_path.display(),
                existing_len
            );
        } else {
            log::debug!(
                "http download started: dest={} total_bytes={:?}",
                dest_path.display(),
                total_bytes
            );
        }

        let mut file = if append {
            OpenOptions::new().append(true).open(&part_path)?
        } else {
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&part_path)?
        };

        let mut stream = resp.bytes_stream();
        let mut downloaded = start_offset;
        while let Some(chunk_result) = stream.next().await {
            if cancel.load(Ordering::Relaxed) {
                return Err(HubError::Cancelled);
            }
            let chunk = chunk_result.map_err(|e| HubError::Http(e.to_string()))?;
            file.write_all(&chunk)?;
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            on_progress(DownloadProgress {
                downloaded_bytes: downloaded,
                total_bytes,
                stage: DownloadStage::Downloading,
                error: None,
            });
        }
        file.flush()?;
        drop(file);

        on_progress(DownloadProgress {
            downloaded_bytes: downloaded,
            total_bytes,
            stage: DownloadStage::Verifying,
            error: None,
        });

        if let Some(expected) = expected_sha256 {
            let actual = sha256_file(&part_path)?;
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(HubError::ChecksumMismatch {
                    expected: expected.to_owned(),
                    actual,
                });
            }
        }

        // On Windows, rename fails if the destination exists; remove it first.
        if dest_path.exists() {
            fs::remove_file(dest_path)?;
        }
        fs::rename(&part_path, dest_path)?;
        log::info!(
            "http download completed: dest={} bytes={}",
            dest_path.display(),
            downloaded
        );

        on_progress(DownloadProgress {
            downloaded_bytes: downloaded,
            total_bytes,
            stage: DownloadStage::Completed,
            error: None,
        });

        Ok::<(), HubError>(())
    });

    match result {
        Ok(()) => Ok(dest_path.to_path_buf()),
        Err(err) => {
            match &err {
                HubError::Cancelled => log::info!(
                    "http download cancelled; partial kept for resume: dest={}",
                    dest_path.display()
                ),
                _ => log::warn!(
                    "http download failed; partial kept for resume: dest={} error={err}",
                    dest_path.display()
                ),
            }
            let stage = match &err {
                HubError::Cancelled => DownloadStage::Cancelled,
                _ => DownloadStage::Failed,
            };
            on_progress(DownloadProgress {
                downloaded_bytes: 0,
                total_bytes: None,
                stage,
                error: Some(err.to_string()),
            });
            Err(err)
        }
    }
}

/// Spawns a background resumable download, delivering progress snapshots
/// through `on_progress`. The final result is logged; cancellation and
/// errors are also reported via the progress callback.
pub fn spawn_download_file<F>(
    url: String,
    dest_path: PathBuf,
    expected_sha256: Option<String>,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) where
    F: FnMut(DownloadProgress) + Send + 'static,
{
    std::thread::spawn(move || {
        match download_file_resumable(
            &url,
            &dest_path,
            expected_sha256.as_deref(),
            cancel,
            &mut on_progress,
        ) {
            Ok(path) => log::info!("download complete: {}", path.display()),
            Err(err) => log::warn!("download failed for {url}: {err}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener as StdTcpListener;

    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// Computes the expected lowercase hex SHA-256 of `payload`.
    fn expected_sha(payload: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(payload);
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            write!(hex, "{byte:02x}").unwrap();
        }
        hex
    }

    /// Spawns a minimal mock HTTP server on a loopback port that serves
    /// `payload`, honoring `Range: bytes=N-` with 206 Partial Content.
    /// Returns the base URL and a join handle for the server thread.
    fn spawn_mock_server(payload: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
        let std_listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let addr = std_listener.local_addr().unwrap();
        std_listener.set_nonblocking(true).unwrap();

        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let tokio_listener = TcpListener::from_std(std_listener).unwrap();
                if let Ok((mut socket, _)) = tokio_listener.accept().await {
                    // Read request headers up to the blank line.
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = socket.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        head.extend_from_slice(&buf[..n]);
                        if head.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let head_str = String::from_utf8_lossy(&head);
                    let range_start = head_str
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            if name.eq_ignore_ascii_case("range") {
                                value
                                    .trim()
                                    .strip_prefix("bytes=")?
                                    .split('-')
                                    .next()
                                    .and_then(|s| s.trim().parse::<usize>().ok())
                            } else {
                                None
                            }
                        })
                        .unwrap_or(usize::MAX);

                    let (status, body): (&str, &[u8]) = if range_start == usize::MAX {
                        ("200 OK", &payload)
                    } else if range_start < payload.len() {
                        ("206 Partial Content", &payload[range_start..])
                    } else {
                        ("416 Range Not Satisfiable", &[])
                    };
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(body).await;
                    let _ = socket.flush().await;
                    let _ = socket.shutdown().await;
                }
            });
        });

        (format!("http://{addr}/model.gguf"), handle)
    }

    /// `sha256_file` matches a known digest for a temp file.
    #[test]
    fn hashes_file_correctly() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("blob.bin");
        let payload = b"basalt-ui hub test payload".to_vec();
        fs::write(&path, &payload).unwrap();
        assert_eq!(sha256_file(&path).unwrap(), expected_sha(&payload));
    }

    /// A fresh download (no `.part`) completes and verifies against the
    /// expected SHA-256.
    #[test]
    fn fresh_download_with_checksum() {
        let payload: Vec<u8> = (0..500_000u32).map(|i| (i % 251) as u8).collect();
        let (url, server) = spawn_mock_server(payload.clone());
        let dir = TempDir::new().unwrap();
        let dest = dir.path().join("models").join("model.gguf");

        let cancel = Arc::new(AtomicBool::new(false));
        let mut last_stage = None;
        let result =
            download_file_resumable(&url, &dest, Some(&expected_sha(&payload)), cancel, |p| {
                last_stage = Some(p.stage);
            });

        assert!(result.is_ok(), "download failed: {result:?}");
        assert_eq!(result.unwrap(), dest);
        assert_eq!(fs::read(&dest).unwrap(), payload);
        assert_eq!(last_stage, Some(DownloadStage::Completed));
        assert!(!part_path_for(&dest).exists());
        server.join().unwrap();
    }

    /// A pre-existing `.part` prefix is resumed via 206 Partial Content
    /// and the assembled file verifies correctly.
    #[test]
    fn resumes_from_part_file() {
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 199) as u8).collect();
        let (url, server) = spawn_mock_server(payload.clone());
        let dir = TempDir::new().unwrap();
        let dest = dir.path().join("model.gguf");
        let part = part_path_for(&dest);

        let prefix_len = 123_456;
        fs::write(&part, &payload[..prefix_len]).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let mut max_seen = 0u64;
        let result =
            download_file_resumable(&url, &dest, Some(&expected_sha(&payload)), cancel, |p| {
                max_seen = max_seen.max(p.downloaded_bytes);
            });

        assert!(result.is_ok(), "resume failed: {result:?}");
        assert_eq!(fs::read(&dest).unwrap(), payload);
        assert_eq!(max_seen, payload.len() as u64);
        server.join().unwrap();
    }

    /// A wrong expected digest yields `HubError::ChecksumMismatch` and
    /// leaves the `.part` file in place.
    #[test]
    fn checksum_mismatch_is_reported() {
        let payload = b"some model bytes".to_vec();
        let (url, server) = spawn_mock_server(payload);
        let dir = TempDir::new().unwrap();
        let dest = dir.path().join("model.gguf");

        let cancel = Arc::new(AtomicBool::new(false));
        let result = download_file_resumable(&url, &dest, Some(&"0".repeat(64)), cancel, |_| {});

        match result {
            Err(HubError::ChecksumMismatch { expected, actual }) => {
                assert_eq!(expected, "0".repeat(64));
                assert_eq!(actual.len(), 64);
            }
            other => panic!("expected ChecksumMismatch, got {other:?}"),
        }
        assert!(!dest.exists());
        assert!(part_path_for(&dest).exists());
        server.join().unwrap();
    }
}
