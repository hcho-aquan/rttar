//! 并行解压：按 skippable 索引 pread 各帧 → N 路并行 zstd 解压 → 按序还原 tar 流 → 两阶段属性回填。

use crate::error::{Error, Result};
use crate::format::{scan_frames, Crc32, Frame, Manifest};
use crate::meta::{self, EntryKind, PendingMeta, RestoreOptions};
use crate::pool::BufferPool;
use crate::tar_reader::{TarEntry, TarReader};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{
    mpsc::{sync_channel, SyncSender},
    Arc, Mutex,
};

#[derive(Debug, Clone)]
pub struct ExtractOptions {
    pub threads: usize,
    pub max_memory: usize,
    pub restore: RestoreOptions,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            threads: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4),
            max_memory: 2 * 1024 * 1024 * 1024,
            restore: RestoreOptions::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExtractStats {
    pub entries: u64,
    pub frames: u64,
    pub raw_bytes: u64,
    pub warnings: Vec<String>,
}

/// 从有序 raw channel 拉取字节的 `Read` 适配器。
pub struct ChannelReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl ChannelReader {
    fn new(rx: std::sync::mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            buf: Vec::new(),
            pos: 0,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(b) => {
                    self.buf = b;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// 并行解压产生的有序 tar 字节流 + 后台线程句柄。
pub struct TarStream {
    reader: Option<ChannelReader>,
    pub manifest: Manifest,
    workers: Vec<std::thread::JoinHandle<Result<()>>>,
    ordered: std::thread::JoinHandle<Result<(u64, u32)>>,
}

impl TarStream {
    /// 取出有序 tar 字节流读取器（只能取一次）。
    pub fn reader(&mut self) -> ChannelReader {
        self.reader.take().expect("reader taken twice")
    }

    /// 必须读完 `reader` 后再调用，等待所有后台线程并校验 CRC32。
    pub fn finish(self) -> Result<(u64, Manifest)> {
        for w in self.workers {
            w.join()
                .map_err(|_| Error::Pipeline("decompress worker panicked".into()))??;
        }
        let (total_raw, _) = self
            .ordered
            .join()
            .map_err(|_| Error::Pipeline("ordered thread panicked".into()))??;
        Ok((total_raw, self.manifest))
    }
}

/// 打开归档的并行解压 tar 流，供 `extract_archive` 与 `list_archive` 复用。
pub fn open_tar_stream(archive: &Path, threads: usize, max_memory: usize) -> Result<TarStream> {
    let mut scan = File::open(archive)?;
    let (frames, manifest) = scan_frames(&mut scan)?;
    drop(scan);

    let threads = threads.max(1);
    let queue_depth = threads * 2;
    let pool = Arc::new(BufferPool::new(max_memory));
    let file = Arc::new(File::open(archive)?);

    let (raw_tx, raw_rx) = sync_channel::<(u64, Vec<u8>)>(queue_depth);
    let (tar_tx, tar_rx) = sync_channel::<Vec<u8>>(queue_depth);

    let expected_crc = manifest.raw_crc32;
    let expected_raw = manifest.total_raw_size;
    let ordered = std::thread::spawn(move || -> Result<(u64, u32)> {
        let mut reorder: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut next_seq = 0u64;
        let mut crc = Crc32::new();
        let mut total = 0u64;
        for (seq, raw) in raw_rx {
            reorder.insert(seq, raw);
            while let Some(raw) = reorder.remove(&next_seq) {
                crc.update(&raw);
                total += raw.len() as u64;
                tar_tx
                    .send(raw)
                    .map_err(|_| Error::Pipeline("tar channel closed".into()))?;
                next_seq += 1;
            }
        }
        if !reorder.is_empty() {
            return Err(Error::Pipeline("out-of-order raw blocks at EOF".into()));
        }
        if total != expected_raw {
            return Err(Error::ManifestMismatch(format!(
                "raw bytes {total} != manifest {expected_raw}"
            )));
        }
        let actual = crc.finalize();
        if actual != expected_crc {
            return Err(Error::ChecksumMismatch {
                expected: expected_crc,
                actual,
            });
        }
        Ok((total, actual))
    });

    let next = Arc::new(AtomicUsize::new(0));
    let frames = Arc::new(frames);
    let mut workers = Vec::with_capacity(threads);
    for _ in 0..threads {
        let next = Arc::clone(&next);
        let frames = Arc::clone(&frames);
        let file = Arc::clone(&file);
        let tx = raw_tx.clone();
        let p = Arc::clone(&pool);
        workers.push(std::thread::spawn(move || -> Result<()> {
            let mut dec = zstd::bulk::Decompressor::new()?;
            loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                if idx >= frames.len() {
                    break;
                }
                let Frame {
                    offset,
                    compressed_size,
                    raw_size,
                } = frames[idx];
                let mut comp = p.take(compressed_size as usize);
                comp.resize(compressed_size as usize, 0);
                file.read_exact_at(&mut comp, offset)?;

                let mut raw = p.take(raw_size as usize);
                let written = dec.decompress_to_buffer(&comp, &mut raw)?;
                p.give(comp);
                if written != raw_size as usize {
                    return Err(Error::InvalidArchive(format!(
                        "frame {idx}: decompressed {written} != expected {raw_size}"
                    )));
                }
                raw.truncate(written);
                tx.send((idx as u64, raw))
                    .map_err(|_| Error::Pipeline("raw channel closed".into()))?;
            }
            Ok(())
        }));
    }
    drop(raw_tx);

    Ok(TarStream {
        reader: Some(ChannelReader::new(tar_rx)),
        manifest,
        workers,
        ordered,
    })
}

/// 列出归档内的条目路径。
pub fn list_archive(archive: &Path, threads: usize, max_memory: usize) -> Result<Vec<String>> {
    let mut stream = open_tar_stream(archive, threads, max_memory)?;
    let mut tr = TarReader::new(stream.reader());
    let mut names = Vec::new();
    while let Some(entry) = tr.next_entry()? {
        names.push(String::from_utf8_lossy(&entry.path).into_owned());
        tr.skip_data()?;
    }
    let (_, manifest) = stream.finish()?;
    if names.len() as u64 != manifest.entry_count {
        return Err(Error::EntryCountMismatch {
            expected: manifest.entry_count,
            actual: names.len() as u64,
        });
    }
    Ok(names)
}

/// 解压上下文：主线程顺序解析 tar 流，普通文件落盘分派给 worker 池并行执行。
struct ExtractCtx {
    dest: std::path::PathBuf,
    restore: RestoreOptions,
    /// 已验证无符号链接祖先并设为可写的父目录缓存（syscall 热点）。
    dir_cache: HashSet<std::path::PathBuf>,
    /// 并行文件写入任务通道。
    file_tx: SyncSender<(std::path::PathBuf, Vec<u8>)>,
    pool: Arc<BufferPool>,
    /// 硬链接延后到普通文件全部落盘后创建，保证目标已存在。
    hardlinks: Vec<(std::path::PathBuf, std::path::PathBuf)>,
}

/// 解压归档到 `dest`，返回条目与校验统计。
pub fn extract_archive(archive: &Path, dest: &Path, opts: &ExtractOptions) -> Result<ExtractStats> {
    let mut stream = open_tar_stream(archive, opts.threads, opts.max_memory)?;
    let manifest = stream.manifest.clone();
    let mut tr = TarReader::new(stream.reader());
    let mut pending_meta: Vec<PendingMeta> = Vec::new();
    let mut entry_count = 0u64;
    let mut warnings = Vec::new();

    std::fs::create_dir_all(dest)?;

    let threads = opts.threads.max(1);
    let pool = Arc::new(BufferPool::new(opts.max_memory));
    let (file_tx, file_rx) = sync_channel::<(std::path::PathBuf, Vec<u8>)>(threads * 2);
    let file_rx = Arc::new(Mutex::new(file_rx));

    // 文件落盘 worker：并行执行 File::create + write + flush（syscall 密集）。
    let mut writers = Vec::with_capacity(threads);
    for _ in 0..threads {
        let rx = Arc::clone(&file_rx);
        let p = Arc::clone(&pool);
        writers.push(std::thread::spawn(move || -> Result<()> {
            loop {
                let job = { rx.lock().unwrap_or_else(|e| e.into_inner()).recv() };
                let Ok((dest_path, buf)) = job else { break };
                let mut f = File::create(&dest_path)?;
                f.write_all(&buf)?;
                f.flush()?;
                p.give(buf);
            }
            Ok(())
        }));
    }
    drop(file_rx);

    let mut ctx = ExtractCtx {
        dest: dest.to_path_buf(),
        restore: opts.restore.clone(),
        dir_cache: HashSet::new(),
        file_tx,
        pool: Arc::clone(&pool),
        hardlinks: Vec::new(),
    };

    while let Some(entry) = tr.next_entry()? {
        let rel = meta::safe_rel_path(&entry.path)?;
        let dest_path = dest.join(&rel);
        let kind = entry.kind;
        let pm = PendingMeta {
            path: dest_path.clone(),
            mode: entry.mode,
            uid: entry.uid,
            gid: entry.gid,
            mtime_sec: entry.mtime_sec,
            mtime_nsec: entry.mtime_nsec,
            atime_sec: entry.atime_sec,
            atime_nsec: entry.atime_nsec,
            xattrs: entry.xattrs.clone(),
            bsd_flags: entry.bsd_flags,
            is_symlink: kind == EntryKind::Symlink,
            depth: rel.components().count(),
        };
        apply_entry(&mut tr, &entry, kind, &rel, &dest_path, &mut ctx)?;
        pending_meta.push(pm);
        entry_count += 1;
    }
    drop(tr);
    drop(ctx.file_tx);

    for w in writers {
        w.join()
            .map_err(|_| Error::Pipeline("file writer panicked".into()))??;
    }
    // 所有普通文件已落盘，此时创建硬链接安全。
    for (target_abs, dest_path) in &ctx.hardlinks {
        std::fs::hard_link(target_abs, dest_path)?;
    }

    let (total_raw, _) = stream.finish()?;

    if entry_count != manifest.entry_count {
        return Err(Error::EntryCountMismatch {
            expected: manifest.entry_count,
            actual: entry_count,
        });
    }

    // 两阶段：按路径深度倒序回填，保证父目录 mtime 与只读权限最后设置。
    // 同一深度的条目互不依赖，按深度分层并行回填，吃满多核 syscall 吞吐。
    if opts.restore.preserve_permissions
        || opts.restore.preserve_ownership
        || opts.restore.preserve_xattrs
    {
        pending_meta.sort_by_key(|a| std::cmp::Reverse(a.depth()));
        let threads = opts.threads.max(1);
        let restore = &opts.restore;
        let mut i = 0;
        while i < pending_meta.len() {
            let depth = pending_meta[i].depth();
            let mut j = i + 1;
            while j < pending_meta.len() && pending_meta[j].depth() == depth {
                j += 1;
            }
            let level = &pending_meta[i..j];
            let chunk = level.len().div_ceil(threads);
            let parts: Vec<Vec<String>> = std::thread::scope(|s| {
                let handles: Vec<_> = level
                    .chunks(chunk)
                    .map(|slice| {
                        s.spawn(move || {
                            let mut w = Vec::new();
                            for pm in slice {
                                w.extend(meta::apply_metadata(pm, restore));
                            }
                            w
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_default())
                    .collect()
            });
            for p in parts {
                warnings.extend(p);
            }
            i = j;
        }
    }

    Ok(ExtractStats {
        entries: entry_count,
        frames: manifest.frame_count as u64,
        raw_bytes: total_raw,
        warnings,
    })
}

/// 防止 Tar Slip：确保 `dest` 与 `target` 之间不存在符号链接祖先。
fn ensure_no_symlink_ancestor(dest: &Path, target: &Path) -> Result<()> {
    let Ok(rel) = target.strip_prefix(dest) else {
        return Err(Error::UnsafePath(target.display().to_string()));
    };
    let mut cur = dest.to_path_buf();
    for comp in rel.components() {
        cur.push(comp.as_os_str());
        if let Ok(m) = std::fs::symlink_metadata(&cur) {
            if m.file_type().is_symlink() {
                return Err(Error::UnsafePath(format!(
                    "symlink ancestor: {}",
                    cur.display()
                )));
            }
        }
    }
    Ok(())
}

fn apply_entry(
    tr: &mut TarReader<ChannelReader>,
    entry: &TarEntry,
    kind: EntryKind,
    rel: &Path,
    dest_path: &Path,
    ctx: &mut ExtractCtx,
) -> Result<()> {
    // 单次 symlink_metadata 同时判断存在性与类型（含悬空符号链接）。
    if let Ok(m) = std::fs::symlink_metadata(dest_path) {
        if !ctx.restore.overwrite {
            return Err(Error::InvalidArchive(format!(
                "refusing to overwrite existing {}",
                dest_path.display()
            )));
        }
        if m.file_type().is_dir() {
            std::fs::remove_dir_all(dest_path)?;
        } else {
            std::fs::remove_file(dest_path)?;
        }
        // 覆盖目录后，缓存中该路径及其子路径可能失效，清空以保证安全。
        ctx.dir_cache.clear();
    }
    if let Some(parent) = dest_path.parent() {
        if !ctx.dir_cache.contains(parent) {
            ensure_no_symlink_ancestor(&ctx.dest, parent)?;
            std::fs::create_dir_all(parent)?;
            // 先给目录可写权限，保证只读目录中的子项能创建；最终权限在回填阶段设置。
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
            ctx.dir_cache.insert(parent.to_path_buf());
        }
    }

    match kind {
        EntryKind::Dir => {
            std::fs::create_dir_all(dest_path)?;
            tr.skip_data()?;
        }
        EntryKind::File => {
            // 数据先从 tar 流读入池化缓冲，再交给 worker 并行落盘。
            let mut buf = ctx.pool.take(entry.size.min(1024 * 1024) as usize);
            tr.drain_data_to(&mut buf)?;
            ctx.file_tx
                .send((dest_path.to_path_buf(), buf))
                .map_err(|_| Error::Pipeline("file writer channel closed".into()))?;
        }
        EntryKind::Symlink => {
            let target = entry
                .link_target
                .as_deref()
                .ok_or_else(|| Error::InvalidArchive("symlink missing target".into()))?;
            let target = OsStr::from_bytes(target);
            std::os::unix::fs::symlink(target, dest_path)?;
            tr.skip_data()?;
        }
        EntryKind::Hardlink => {
            let target = entry
                .link_target
                .as_deref()
                .ok_or_else(|| Error::InvalidArchive("hardlink missing target".into()))?;
            let target_rel = meta::safe_rel_path(target)?;
            // hardlink 目标在归档中是相对于归档根的路径，因此基于 dest 解析；延后创建。
            let target_abs = ctx.dest.join(&target_rel);
            ctx.hardlinks.push((target_abs, dest_path.to_path_buf()));
            tr.skip_data()?;
        }
        EntryKind::Fifo => {
            let c = std::ffi::CString::new(dest_path.as_os_str().as_bytes())
                .map_err(|_| Error::UnsafePath(rel.display().to_string()))?;
            let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
            if rc != 0 {
                return Err(io::Error::last_os_error().into());
            }
            tr.skip_data()?;
        }
        EntryKind::CharDevice | EntryKind::BlockDevice => {
            let major = entry.dev_major;
            let minor = entry.dev_minor;
            let dev = ((major as u64) << 8) | (minor as u64);
            let mode = if kind == EntryKind::CharDevice {
                libc::S_IFCHR | 0o600
            } else {
                libc::S_IFBLK | 0o600
            };
            let c = std::ffi::CString::new(dest_path.as_os_str().as_bytes())
                .map_err(|_| Error::UnsafePath(rel.display().to_string()))?;
            let rc = unsafe { libc::mknod(c.as_ptr(), mode as libc::mode_t, dev as libc::dev_t) };
            if rc != 0 {
                return Err(io::Error::last_os_error().into());
            }
            tr.skip_data()?;
        }
    }
    Ok(())
}

/// 仅校验归档完整性（CRC32、条目数、总字节数、各帧解压），不写盘。
pub fn verify_archive(archive: &Path) -> Result<Manifest> {
    let mut scan = File::open(archive)?;
    let (frames, manifest) = scan_frames(&mut scan)?;
    drop(scan);

    let file = File::open(archive)?;
    let mut dec = zstd::bulk::Decompressor::new()?;
    let mut crc = Crc32::new();
    let mut total = 0u64;
    for (idx, frame) in frames.iter().enumerate() {
        let mut comp = vec![0u8; frame.compressed_size as usize];
        file.read_exact_at(&mut comp, frame.offset)?;
        let mut raw = vec![0u8; frame.raw_size as usize];
        let written = dec.decompress_to_buffer(&comp, &mut raw)?;
        if written != frame.raw_size as usize {
            return Err(Error::InvalidArchive(format!("frame {idx}: size mismatch")));
        }
        crc.update(&raw);
        total += written as u64;
    }
    if total != manifest.total_raw_size {
        return Err(Error::ManifestMismatch(format!(
            "raw bytes {total} != manifest {}",
            manifest.total_raw_size
        )));
    }
    let actual = crc.finalize();
    if actual != manifest.raw_crc32 {
        return Err(Error::ChecksumMismatch {
            expected: manifest.raw_crc32,
            actual,
        });
    }
    Ok(manifest)
}
