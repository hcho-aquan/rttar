//! 入口层：clap 解析 + anyhow 补上下文 + 退出码决定。

mod cli;

use anyhow::{Context, Result};
use clap::Parser;
use cli::{Cli, Command};
use rttar::archive::{create_archive, ArchiveOptions};
use rttar::extract::{extract_archive, list_archive, verify_archive, ExtractOptions};
use rttar::meta::{RestoreOptions, ScanOptions};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

fn auto_threads(n: usize) -> usize {
    if n == 0 {
        std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(4)
    } else {
        n
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Create(a) => {
            if let Some(dir) = &a.directory {
                std::env::set_current_dir(dir)
                    .with_context(|| format!("切换目录失败: {}", dir.display()))?;
            }
            let mut roots: Vec<PathBuf> = a.inputs.clone();
            if roots.is_empty() {
                roots.push(PathBuf::from("."));
            }
            let opts = ArchiveOptions {
                level: a.level,
                threads: auto_threads(a.threads),
                chunk_size: a.chunk_mib * 1024 * 1024,
                max_memory: a.memory_mib * 1024 * 1024,
                scan: ScanOptions {
                    xattrs: !a.no_xattrs,
                    bsd_flags: true,
                },
            };
            let stats = create_archive(&roots, &a.file, &opts)
                .with_context(|| format!("创建归档失败: {}", a.file.display()))?;
            println!(
                "created {} | entries={} frames={} raw={} MiB compressed={} MiB",
                a.file.display(),
                stats.entries,
                stats.frames,
                stats.raw_bytes / (1024 * 1024),
                stats.compressed_bytes / (1024 * 1024)
            );
        }
        Command::Extract(a) => {
            let opts = ExtractOptions {
                threads: auto_threads(a.threads),
                max_memory: a.memory_mib * 1024 * 1024,
                restore: RestoreOptions {
                    preserve_permissions: !a.no_permissions,
                    preserve_ownership: !a.no_ownership,
                    strict_ownership: a.strict_ownership,
                    preserve_xattrs: !a.no_xattrs,
                    preserve_suid: a.preserve_suid,
                    include_system_xattrs: a.include_system_xattrs,
                    overwrite: !a.no_overwrite,
                },
            };
            let stats = extract_archive(&a.file, &a.directory, &opts)
                .with_context(|| format!("解包失败: {}", a.file.display()))?;
            println!(
                "extracted {} | entries={} frames={} raw={} MiB",
                a.directory.display(),
                stats.entries,
                stats.frames,
                stats.raw_bytes / (1024 * 1024)
            );
            // 大规模归档中同一类系统保护属性（如 com.apple.provenance）会重复失败，
            // 按消息去重计数，避免刷屏。
            let mut grouped: BTreeMap<&str, usize> = BTreeMap::new();
            for w in &stats.warnings {
                *grouped.entry(w.as_str()).or_insert(0) += 1;
            }
            for (w, n) in grouped {
                if n == 1 {
                    eprintln!("warn: {w}");
                } else {
                    eprintln!("warn: {w} (×{n})");
                }
            }
        }
        Command::List(a) => {
            let names = list_archive(&a.file, auto_threads(0), 512 * 1024 * 1024)
                .with_context(|| format!("列出归档失败: {}", a.file.display()))?;
            let mut out = std::io::BufWriter::new(std::io::stdout().lock());
            for name in names {
                if writeln!(out, "{name}").is_err() {
                    break;
                }
            }
            let _ = out.flush();
        }
        Command::Verify(a) => {
            let manifest = verify_archive(&a.file)
                .with_context(|| format!("校验失败: {}", a.file.display()))?;
            println!(
                "ok | entries={} frames={} raw={} bytes crc32={:08x}",
                manifest.entry_count,
                manifest.frame_count,
                manifest.total_raw_size,
                manifest.raw_crc32
            );
        }
    }
    Ok(())
}
