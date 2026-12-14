//! # basalt-hub
//!
//! Model Hub discovery, VRAM/RAM fit estimation, and resumable SHA-256
//! verified downloads for Basalt UI.
//!
//! The crate is intentionally split into three focused modules:
//!
//! - [`vram`]: a pure, pre-download estimator that tells the UI whether a
//!   candidate model is likely to fit in VRAM, run tight, offload to RAM, or
//!   exceed both. It is informational only and never blocks launch.
//! - [`search`]: synchronous (and spawnable) discovery helpers for the
//!   HF Mirror, Hugging Face, and ModelScope hubs.
//! - [`download`]: resumable, range-aware file downloads with streaming
//!   SHA-256 verification and cooperative cancellation.
//!
//! All fallible operations surface errors through [`HubError`].

pub mod download;
pub mod manager;
pub mod runs;
pub mod search;
pub mod vram;

/// Errors produced by hub discovery, estimation, and download operations.
#[derive(Debug, thiserror::Error)]
pub enum HubError {
    /// An HTTP transport or status error reported by the underlying client.
    #[error("HTTP error: {0}")]
    Http(String),

    /// An I/O error (filesystem, sockets, runtime construction, ...).
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// A JSON parsing or serialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// The downloaded file's SHA-256 did not match the expected digest.
    #[error("checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch {
        /// The expected lowercase hex SHA-256 digest.
        expected: String,
        /// The actual lowercase hex SHA-256 digest computed from the file.
        actual: String,
    },

    /// The operation was cancelled cooperatively via the cancel flag.
    #[error("download cancelled")]
    Cancelled,

    /// The server returned a structurally unexpected response.
    #[error("invalid response: {0}")]
    InvalidResponse(String),
}

impl From<reqwest::Error> for HubError {
    fn from(err: reqwest::Error) -> Self {
        Self::Http(err.to_string())
    }
}
