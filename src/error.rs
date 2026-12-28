//! 库层结构化错误，使用 `thiserror` 并保留 source 链。
//! 入口层（`main.rs`）用 `anyhow` 补充上下文并决定退出码。

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid archive: {0}")]
    InvalidArchive(String),

    #[error("unsupported archive format: {0}")]
    UnsupportedFormat(String),

    #[error("unsafe entry path: {0}")]
    UnsafePath(String),

    #[error("manifest mismatch: {0}")]
    ManifestMismatch(String),

    #[error("checksum mismatch: expected {expected:08x}, got {actual:08x}")]
    ChecksumMismatch { expected: u32, actual: u32 },

    #[error("entry count mismatch: expected {expected}, got {actual}")]
    EntryCountMismatch { expected: u64, actual: u64 },

    #[error("zstd error: {0}")]
    Zstd(#[from] zstd::Error),

    #[error("failed to read metadata of {path}: {source}")]
    Metadata {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to read extended attributes of {path}: {source}")]
    Xattr {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("worker thread panicked or channel closed: {0}")]
    Pipeline(String),

    #[error("attribute restore warning for {path}: {message}")]
    AttributeRestore { path: PathBuf, message: String },
}

pub type Result<T> = std::result::Result<T, Error>;
