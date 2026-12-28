//! rttar：面向 macOS/Linux 的多线程、属性保真归档工具。
//!
//! 容器格式为 `.tar.zst`（pzstd 兼容 skippable frame 索引），支持 zstd 解压器
//! 按帧并行解压，并完整保留 POSIX 权限、属主、纳秒时间戳、xattr、硬/软链接等属性。

pub mod archive;
pub mod error;
pub mod extract;
pub mod format;
pub mod meta;
pub mod pool;
pub mod tar_reader;

pub use archive::{create_archive, ArchiveOptions, ArchiveStats};
pub use error::{Error, Result};
pub use extract::{extract_archive, verify_archive, ExtractOptions, ExtractStats};
