//! 并行压缩：tar 流生成 → 定长分块 → 内存池复用 → N 路 zstd 压缩 → 按序写盘。
//!
//! 使用纯 std 线程 + 有界 `sync_channel`，无 async 运行时；阻塞 I/O 全在专用线程内。

use crate::error::{Error, Result};
use crate::format::{
    write_data_header, write_manifest_frame, Crc32, Manifest, MAX_FRAME_COMPRESSED,
};
use crate::meta::{self, EntryKind, ScanOptions};
use crate::pool::BufferPool;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::{mpsc::sync_channel, Arc, Mutex};

pub const DEFAULT_CHUNK_SIZE: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ArchiveOptions {
    pub level: i32,
    pub threads: usize,
    pub chunk_size: usize,
    pub max_memory: usize,
    pub scan: ScanOptions,
}

impl Default for ArchiveOptions {
    fn default() -> Self {
        Self {
            level: 3,
            threads: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4),
            chunk_size: DEFAULT_CHUNK_SIZE,
            max_memory: 2 * 1024 * 1024 * 1024,
            scan: ScanOptions::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ArchiveStats {
    pub entries: u64,
    pub frames: u64,
    pub raw_bytes: u64,
    pub compressed_bytes: u64,
    pub warnings: Vec<String>,
}

/// 把 tar 字节流切成定长 chunk 并送入有界通道，同时增量计算 CRC32。
struct ChunkSink {
    buf: Vec<u8>,
    chunk_size: usize,
    seq: u64,
    raw_tx: std::sync::mpsc::SyncSender<(u64, Vec<u8>)>,
    pool: Arc<BufferPool>,
    crc: Crc32,
    total_raw: u64,
    frame_raw_sizes: Vec<u32>,
}

impl ChunkSink {
    fn flush_chunk(&mut self) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let len = self.buf.len() as u64;
        if len > MAX_FRAME_COMPRESSED {
            return Err(Error::InvalidArchive(
                "chunk exceeds u32 frame limit".into(),
            ));
        }
        let full = std::mem::replace(&mut self.buf, self.pool.take(self.chunk_size));
        self.frame_raw_sizes.push(len as u32);
        self.raw_tx
            .send((self.seq, full))
            .map_err(|_| Error::Pipeline("raw channel closed".into()))?;
        self.seq += 1;
        Ok(())
    }
}

impl Write for ChunkSink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.crc.update(data);
        self.total_raw += data.len() as u64;
        let mut rest = data;
        while !rest.is_empty() {
            let space = self.chunk_size - self.buf.len();
            let take = rest.len().min(space);
            self.buf.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.buf.len() == self.chunk_size {
                self.flush_chunk().map_err(io::Error::other)?;
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 压缩单个输入目录/文件集合到 `.tar.zst` 容器。
pub fn create_archive(
    roots: &[PathBuf],
    output: &std::path::Path,
    opts: &ArchiveOptions,
) -> Result<ArchiveStats> {
    let entries = meta::scan_tree(roots, &opts.scan)?;
    let threads = opts.threads.max(1);
    let chunk_size = opts.chunk_size.max(512 * 1024);
    let queue_depth = threads * 2;
    let pool = Arc::new(BufferPool::new(opts.max_memory));

    let (raw_tx, raw_rx) = sync_channel::<(u64, Vec<u8>)>(queue_depth);
    let (comp_tx, comp_rx) = sync_channel::<(u64, Vec<u8>)>(queue_depth);
    let raw_rx = Arc::new(Mutex::new(raw_rx));

    // 写线程：按 seq 重排并顺序落盘，归还压缩缓冲到池。
    let writer_pool = Arc::clone(&pool);
    let out_path = output.to_path_buf();
    let writer = std::thread::spawn(move || -> Result<u64> {
        let file = File::create(&out_path)?;
        let mut w = BufWriter::with_capacity(chunk_size, file);
        let mut reorder: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut next_seq = 0u64;
        let mut compressed_bytes = 0u64;

        for item in comp_rx {
            let (seq, comp) = item;
            reorder.insert(seq, comp);
            while let Some(comp) = reorder.remove(&next_seq) {
                let len = comp.len() as u32;
                write_data_header(&mut w, len)?;
                w.write_all(&comp)?;
                compressed_bytes += 12 + len as u64;
                writer_pool.give(comp);
                next_seq += 1;
            }
        }
        if !reorder.is_empty() {
            return Err(Error::Pipeline("out-of-order frames left at EOF".into()));
        }
        w.flush()?;
        Ok(compressed_bytes)
    });

    // 压缩 worker：每个线程复用一个 zstd::bulk::Compressor 上下文。
    let level = opts.level;
    let mut workers = Vec::with_capacity(threads);
    for _ in 0..threads {
        let rx = Arc::clone(&raw_rx);
        let tx = comp_tx.clone();
        let p = Arc::clone(&pool);
        workers.push(std::thread::spawn(move || -> Result<()> {
            let mut compressor = zstd::bulk::Compressor::new(level)?;
            loop {
                let job = {
                    let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                    guard.recv()
                };
                let Ok((seq, raw)) = job else { break };
                let bound = zstd::compress_bound(raw.len());
                let mut out = p.take(bound);
                let written = compressor.compress_to_buffer(&raw, &mut out)?;
                out.truncate(written);
                p.give(raw);
                tx.send((seq, out))
                    .map_err(|_| Error::Pipeline("compressed channel closed".into()))?;
            }
            Ok(())
        }));
    }
    drop(comp_tx);

    // producer：单线程生成 tar 流并分块。
    let sink = ChunkSink {
        buf: pool.take(chunk_size),
        chunk_size,
        seq: 0,
        raw_tx,
        pool: Arc::clone(&pool),
        crc: Crc32::new(),
        total_raw: 0,
        frame_raw_sizes: Vec::new(),
    };
    let mut sink = sink;
    let mut entry_count = 0u64;
    for e in &entries {
        if e.kind == EntryKind::File {
            let f = File::open(&e.source_path)?;
            meta::write_entry(&mut sink, e, f)?;
        } else {
            meta::write_entry(&mut sink, e, io::empty())?;
        }
        entry_count += 1;
    }
    // 写入 tar 结束块（两个 512 字节全零块）。
    const ZEROS: [u8; 512] = [0u8; 512];
    sink.write_all(&ZEROS)?;
    sink.write_all(&ZEROS)?;
    sink.flush_chunk()?;
    let raw_crc32 = sink.crc.finalize();
    let total_raw = sink.total_raw;
    let frame_raw_sizes = std::mem::take(&mut sink.frame_raw_sizes);
    drop(sink);

    for w in workers {
        w.join()
            .map_err(|_| Error::Pipeline("compress worker panicked".into()))??;
    }
    let compressed_bytes = writer
        .join()
        .map_err(|_| Error::Pipeline("writer panicked".into()))??;

    let manifest = Manifest {
        version: 1,
        entry_count,
        total_raw_size: total_raw,
        frame_count: frame_raw_sizes.len() as u32,
        raw_crc32,
        frame_raw_sizes,
    };

    // 追加 manifest skippable frame（单写线程，无竞争）。
    let mut file = File::options().append(true).open(output)?;
    write_manifest_frame(&mut file, &manifest)?;
    file.flush()?;

    Ok(ArchiveStats {
        entries: entry_count,
        frames: manifest.frame_count as u64,
        raw_bytes: total_raw,
        compressed_bytes: compressed_bytes + 8 + manifest.encode().len() as u64,
        warnings: Vec::new(),
    })
}
