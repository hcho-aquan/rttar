//! 元数据保真：扫描、PAX 合规 tar 发射、以及 two-phase 属性回填。
//!
//! 归档侧自写 PAX + USTAR 头，完全控制 PAX 记录顺序、纳秒时间戳与二进制 xattr；
//! 解压侧用 `tar` crate 读取以兼容 GNU/PAX 各种变体。

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

pub const XATTR_PREFIX: &str = "SCHILY.xattr.";
pub const ENCODED_XATTR_PREFIX: &str = "RTTAR.xattr.";
pub const BSD_FLAGS_KEY: &str = "RTTAR.bsdflags";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Hardlink,
    Fifo,
    CharDevice,
    BlockDevice,
}

impl EntryKind {
    pub fn typeflag(self) -> u8 {
        match self {
            Self::File => b'0',
            Self::Dir => b'5',
            Self::Symlink => b'2',
            Self::Hardlink => b'1',
            Self::Fifo => b'6',
            Self::CharDevice => b'3',
            Self::BlockDevice => b'4',
        }
    }

    pub fn from_typeflag(b: u8) -> Option<Self> {
        match b {
            b'0' | 0 => Some(Self::File),
            b'5' => Some(Self::Dir),
            b'2' => Some(Self::Symlink),
            b'1' => Some(Self::Hardlink),
            b'6' => Some(Self::Fifo),
            b'3' => Some(Self::CharDevice),
            b'4' => Some(Self::BlockDevice),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EntryMeta {
    /// 归档内相对路径。
    pub archive_path: PathBuf,
    /// 磁盘上的源路径（读取内容用）。
    pub source_path: PathBuf,
    pub kind: EntryKind,
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub atime_sec: i64,
    pub atime_nsec: u32,
    /// symlink 的目标路径，或 hardlink 指向的归档内路径。
    pub link_target: Option<Vec<u8>>,
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    pub bsd_flags: Option<u32>,
    pub dev_major: u32,
    pub dev_minor: u32,
}

/// 扫描选项。
#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// 是否采集扩展属性。
    pub xattrs: bool,
    /// 是否采集 BSD flags（macOS）。
    pub bsd_flags: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            xattrs: true,
            bsd_flags: true,
        }
    }
}

/// 规范化输入路径为归档相对路径：统一取末级名称作为归档根。
/// 例如 `./dir`、`../../../project/go/src`、`/abs/path/src` 均归档为 `src/...`，
/// 绝不把 `..` 写入归档条目，避免解压侧 Tar Slip 校验失败。
fn archive_name_for(path: &Path) -> PathBuf {
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for c in full.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(s) => normalized.push(s),
            Component::RootDir | Component::Prefix(_) => normalized.push(c.as_os_str()),
        }
    }
    normalized
        .file_name()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("root"))
}

/// 递归扫描输入路径树，返回按条目顺序排列的元数据列表。
/// 任一条目 stat 失败都会作为错误返回，绝不静默跳过。
pub fn scan_tree(roots: &[PathBuf], opts: &ScanOptions) -> Result<Vec<EntryMeta>> {
    let mut out = Vec::new();
    let mut hardlinks: HashMap<(u64, u64), Vec<u8>> = HashMap::new();
    for root in roots {
        scan_one(
            root,
            &archive_name_for(root),
            opts,
            &mut hardlinks,
            &mut out,
        )?;
    }
    Ok(out)
}

fn scan_one(
    source: &Path,
    archive_path: &Path,
    opts: &ScanOptions,
    hardlinks: &mut HashMap<(u64, u64), Vec<u8>>,
    out: &mut Vec<EntryMeta>,
) -> Result<()> {
    let meta = std::fs::symlink_metadata(source).map_err(|err| Error::Metadata {
        path: source.to_path_buf(),
        source: err,
    })?;
    let ft = meta.file_type();
    let name = archive_path.as_os_str().as_bytes().to_vec();

    let (kind, link_target, size) = if ft.is_symlink() {
        let target = std::fs::read_link(source).map_err(|err| Error::Metadata {
            path: source.to_path_buf(),
            source: err,
        })?;
        (
            EntryKind::Symlink,
            Some(target.as_os_str().as_bytes().to_vec()),
            0u64,
        )
    } else if ft.is_dir() {
        (EntryKind::Dir, None, 0u64)
    } else if ft.is_file() {
        let key = (meta.dev(), meta.ino());
        if meta.nlink() > 1 {
            if let Some(first) = hardlinks.get(&key) {
                (EntryKind::Hardlink, Some(first.clone()), 0u64)
            } else {
                hardlinks.insert(key, name.clone());
                (EntryKind::File, None, meta.size())
            }
        } else {
            (EntryKind::File, None, meta.size())
        }
    } else if ft.is_fifo() {
        (EntryKind::Fifo, None, 0u64)
    } else if ft.is_char_device() {
        (EntryKind::CharDevice, None, 0u64)
    } else if ft.is_block_device() {
        (EntryKind::BlockDevice, None, 0u64)
    } else {
        // socket 等无法跨主机恢复的类型：跳过但显式报告，避免静默漏文件。
        return Err(Error::InvalidArchive(format!(
            "unsupported file type for {}: socket or unknown",
            source.display()
        )));
    };

    let xattrs = if opts.xattrs {
        collect_xattrs(source)?
    } else {
        Vec::new()
    };
    let bsd_flags = if opts.bsd_flags {
        read_bsd_flags(source)
    } else {
        None
    };

    // rdev 在 Linux / macOS 上都是 u64，64 位低位取 dev major/minor。
    let rdev = meta.rdev();
    let dev_major = ((rdev >> 8) & 0x00FF_FFFF) as u32;
    let dev_minor = ((rdev & 0xFF) | ((rdev >> 32) & !0xFF)) as u32;

    out.push(EntryMeta {
        archive_path: archive_path.to_path_buf(),
        source_path: source.to_path_buf(),
        kind,
        mode: meta.mode() & 0o7777,
        uid: meta.uid() as u64,
        gid: meta.gid() as u64,
        size,
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec() as u32,
        atime_sec: meta.atime(),
        atime_nsec: meta.atime_nsec() as u32,
        link_target,
        xattrs,
        bsd_flags,
        dev_major,
        dev_minor,
    });

    if ft.is_dir() {
        let mut entries: Vec<(OsString, PathBuf)> = Vec::new();
        let rd = std::fs::read_dir(source).map_err(|err| Error::Metadata {
            path: source.to_path_buf(),
            source: err,
        })?;
        for item in rd {
            let item = item.map_err(|err| Error::Metadata {
                path: source.to_path_buf(),
                source: err,
            })?;
            let fname = item.file_name();
            let child_src = source.join(&fname);
            entries.push((fname, child_src));
        }
        entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        for (_, child_src) in entries {
            let child_arc = archive_path.join(child_src.file_name().unwrap());
            scan_one(&child_src, &child_arc, opts, hardlinks, out)?;
        }
    }
    Ok(())
}

fn collect_xattrs(path: &Path) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let names = xattr::list(path).map_err(|source| Error::Xattr {
        path: path.to_path_buf(),
        source,
    })?;
    let mut out = Vec::new();
    for name in names {
        let n = name.as_bytes().to_vec();
        match xattr::get(path, &name) {
            Ok(Some(v)) => out.push((n, v)),
            Ok(None) => {}
            Err(source) => {
                return Err(Error::Xattr {
                    path: path.to_path_buf(),
                    source,
                })
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

#[cfg(target_os = "macos")]
fn read_bsd_flags(path: &Path) -> Option<u32> {
    use std::ffi::CString;
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::lstat(c.as_ptr(), &mut st) };
    (rc == 0).then_some(st.st_flags)
}

#[cfg(not(target_os = "macos"))]
fn read_bsd_flags(_path: &Path) -> Option<u32> {
    None
}

// ---------------------------------------------------------------------------
// PAX + USTAR 发射器
// ---------------------------------------------------------------------------

fn pax_record(key: &[u8], value: &[u8]) -> Vec<u8> {
    // 记录格式："<len> <key>=<value>\n"，len 为整条记录字节数。
    let rest = 3 + key.len() + value.len();
    let mut len_len = 1usize;
    let mut max_len = 10usize;
    while rest + len_len >= max_len {
        len_len += 1;
        max_len *= 10;
    }
    let total = rest + len_len;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(total.to_string().as_bytes());
    out.push(b' ');
    out.extend_from_slice(key);
    out.push(b'=');
    out.extend_from_slice(value);
    out.push(b'\n');
    debug_assert_eq!(out.len(), total);
    out
}

fn encode_xattr_name(name: &[u8]) -> (String, Vec<u8>) {
    if let Ok(s) = std::str::from_utf8(name) {
        if s.chars()
            .all(|c| (' '..='~').contains(&c) && c != '%' && c != '=' && c != '\n')
        {
            return (format!("{XATTR_PREFIX}{s}"), Vec::new());
        }
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut enc = String::with_capacity(name.len() * 3);
    for &b in name {
        enc.push('%');
        enc.push(HEX[(b >> 4) as usize] as char);
        enc.push(HEX[(b & 0xF) as usize] as char);
    }
    (format!("{ENCODED_XATTR_PREFIX}{enc}"), name.to_vec())
}

fn format_pax_time(sec: i64, nsec: u32) -> Vec<u8> {
    if nsec == 0 {
        sec.to_string().into_bytes()
    } else {
        format!("{sec}.{nsec:09}").into_bytes()
    }
}

fn write_octal(field: &mut [u8], value: u64) {
    let max = (1u64 << (field.len() * 3)) - 1;
    let v = value.min(max);
    let s = format!("{v:0width$o}", width = field.len() - 1);
    field[..s.len()].copy_from_slice(s.as_bytes());
    field[s.len()] = 0;
}

fn make_ustar_header(meta: &EntryMeta, pax_len: usize) -> [u8; 512] {
    let mut h = [0u8; 512];
    // name：USTAR 回退名，取归档路径前 99 字节的 lossy ASCII 安全形式；
    // 真实的完整路径在 PAX `path` 中，GNU tar / bsdtar 均优先采用 PAX。
    let name_bytes = meta.archive_path.as_os_str().as_bytes();
    let fallback_len = name_bytes.len().min(99);
    let mut fallback: Vec<u8> = name_bytes[..fallback_len]
        .iter()
        .map(|&b| if (0x20..=0x7E).contains(&b) { b } else { b'_' })
        .collect();
    if fallback.is_empty() {
        fallback.push(b'.');
    }
    h[0..fallback.len()].copy_from_slice(&fallback);

    write_octal(&mut h[100..108], (meta.mode & 0o7777) as u64);
    write_octal(&mut h[108..116], meta.uid);
    write_octal(&mut h[116..124], meta.gid);
    write_octal(&mut h[124..136], meta.size);
    write_octal(&mut h[136..148], meta.mtime_sec.max(0) as u64);
    h[148..156].fill(b' ');
    h[156] = meta.kind.typeflag();

    if let Some(target) = &meta.link_target {
        let n = target.len().min(100);
        h[157..157 + n].copy_from_slice(&target[..n]);
    }

    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    write_octal(&mut h[329..337], meta.dev_major as u64);
    write_octal(&mut h[337..345], meta.dev_minor as u64);

    // PAX 扩展头自身需要一个 typeflag='x' 的 USTAR 头。
    if pax_len > 0 {
        h[156] = b'x';
        write_octal(&mut h[124..136], pax_len as u64);
    }

    let sum: u64 = h.iter().map(|&b| b as u64).sum();
    let chk = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(chk.as_bytes());
    h
}

fn build_pax_data(meta: &EntryMeta) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(&pax_record(
        b"path",
        meta.archive_path.as_os_str().as_bytes(),
    ));
    if let Some(target) = &meta.link_target {
        data.extend_from_slice(&pax_record(b"linkpath", target));
    }
    data.extend_from_slice(&pax_record(
        b"mtime",
        &format_pax_time(meta.mtime_sec, meta.mtime_nsec),
    ));
    data.extend_from_slice(&pax_record(
        b"atime",
        &format_pax_time(meta.atime_sec, meta.atime_nsec),
    ));
    if meta.uid > 0o7777_7777 {
        data.extend_from_slice(&pax_record(b"uid", meta.uid.to_string().as_bytes()));
    }
    if meta.gid > 0o7777_7777 {
        data.extend_from_slice(&pax_record(b"gid", meta.gid.to_string().as_bytes()));
    }
    if meta.size >= 0o777_7777_7777 {
        data.extend_from_slice(&pax_record(b"size", meta.size.to_string().as_bytes()));
    }
    for (name, value) in &meta.xattrs {
        let (key, _) = encode_xattr_name(name);
        data.extend_from_slice(&pax_record(key.as_bytes(), value));
    }
    if let Some(flags) = meta.bsd_flags {
        if flags != 0 {
            data.extend_from_slice(&pax_record(
                BSD_FLAGS_KEY.as_bytes(),
                flags.to_string().as_bytes(),
            ));
        }
    }
    data
}

/// 写一个完整 tar 条目（PAX 扩展头 + USTAR 头 + 流式数据 + 512 对齐填充）。
/// 文件内容从 `data` 流式读取，避免把超大文件一次性载入内存。
pub fn write_entry<W: Write, R: std::io::Read>(w: &mut W, meta: &EntryMeta, data: R) -> Result<()> {
    let pax = build_pax_data(meta);
    if !pax.is_empty() {
        let padded = (pax.len() + 511) & !511;
        w.write_all(&make_ustar_header(meta, pax.len()))?;
        w.write_all(&pax)?;
        if padded > pax.len() {
            const ZEROS: [u8; 512] = [0u8; 512];
            w.write_all(&ZEROS[..padded - pax.len()])?;
        }
    }
    w.write_all(&make_ustar_header(meta, 0))?;
    if meta.kind == EntryKind::File {
        let written = std::io::copy(&mut data.take(meta.size), w)?;
        if written != meta.size {
            return Err(Error::InvalidArchive(format!(
                "short read for {}: expected {} bytes, got {written}",
                meta.archive_path.display(),
                meta.size
            )));
        }
        let pad = (512 - (meta.size % 512)) % 512;
        if pad > 0 {
            const ZEROS: [u8; 512] = [0u8; 512];
            w.write_all(&ZEROS[..pad as usize])?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 解压侧：路径安全校验 + 两阶段属性回填
// ---------------------------------------------------------------------------

/// 校验归档路径安全，返回相对目标目录的安全路径。
/// 兼容 GNU tar：剥离前导 `..`（如旧版归档的 `../../../project/go/src`），
/// 但严格拒绝绝对路径与路径中段的 `..`，杜绝 Tar Slip 逃逸出目标目录。
pub fn safe_rel_path(raw: &[u8]) -> Result<PathBuf> {
    if raw.is_empty() {
        return Err(Error::UnsafePath("empty path".into()));
    }
    let s = OsStr::from_bytes(raw);
    let p = Path::new(s);
    let mut out = PathBuf::new();
    let mut leading = true;
    for c in p.components() {
        match c {
            Component::Normal(part) => {
                out.push(part);
                leading = false;
            }
            Component::CurDir => {}
            Component::ParentDir if leading => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Error::UnsafePath(format!("{:?}", s)));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(Error::UnsafePath(format!("{:?}", s)));
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct PendingMeta {
    pub path: PathBuf,
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub atime_sec: i64,
    pub atime_nsec: u32,
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    pub bsd_flags: Option<u32>,
    pub is_symlink: bool,
    pub depth: usize,
}

impl PendingMeta {
    pub fn depth(&self) -> usize {
        self.depth
    }
}

/// 解析单条 PAX 键值对（mtime/atime/xattr/bsdflags）。
pub fn parse_pax_kv(key: &[u8], value: &[u8], pending: &mut PendingMeta) {
    if key == b"mtime" {
        if let Some((s, n)) = parse_pax_time(value) {
            pending.mtime_sec = s;
            pending.mtime_nsec = n;
        }
    } else if key == b"atime" {
        if let Some((s, n)) = parse_pax_time(value) {
            pending.atime_sec = s;
            pending.atime_nsec = n;
        }
    } else if key.starts_with(XATTR_PREFIX.as_bytes()) {
        pending
            .xattrs
            .push((key[XATTR_PREFIX.len()..].to_vec(), value.to_vec()));
    } else if key.starts_with(ENCODED_XATTR_PREFIX.as_bytes()) {
        let encoded = &key[ENCODED_XATTR_PREFIX.len()..];
        if let Some(name) = decode_percent(encoded) {
            pending.xattrs.push((name, value.to_vec()));
        }
    } else if key == BSD_FLAGS_KEY.as_bytes() {
        if let Ok(s) = std::str::from_utf8(value) {
            pending.bsd_flags = s.parse().ok();
        }
    }
}

/// 解析原始 PAX 数据（形如 `key=value\n` 行）。
pub fn parse_pax(extensions: &[u8], pending: &mut PendingMeta) {
    for record in extensions.split(|&b| b == b'\n') {
        if record.is_empty() {
            continue;
        }
        if let Some(eq) = record.iter().position(|&b| b == b'=') {
            parse_pax_kv(&record[..eq], &record[eq + 1..], pending);
        }
    }
}

fn parse_pax_time(value: &[u8]) -> Option<(i64, u32)> {
    let s = std::str::from_utf8(value).ok()?;
    let (sec_str, frac_str) = match s.split_once('.') {
        Some((a, b)) => (a, b),
        None => (s, ""),
    };
    let sec: i64 = sec_str.parse().ok()?;
    let mut nsec = 0u32;
    if !frac_str.is_empty() && frac_str.len() <= 9 && frac_str.bytes().all(|b| b.is_ascii_digit()) {
        nsec = frac_str.parse::<u32>().ok()?;
        for _ in frac_str.len()..9 {
            nsec *= 10;
        }
    }
    Some((sec, nsec))
}

fn decode_percent(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' {
            if i + 2 >= input.len() {
                return None;
            }
            let hi = (input[i + 1] as char).to_digit(16)?;
            let lo = (input[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    Some(out)
}

/// 当前进程是否为 root（缓存一次，避免每条元数据重复 geteuid）。
pub fn is_root() -> bool {
    static ROOT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ROOT.get_or_init(|| unsafe { libc::geteuid() == 0 })
}

/// 回填单条元数据；权限、xattr、时间戳分阶段应用。
pub fn apply_metadata(p: &PendingMeta, opts: &RestoreOptions) -> Vec<String> {
    let mut warnings = Vec::new();
    let cpath = match std::ffi::CString::new(p.path.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => {
            warnings.push("path contains NUL".into());
            return warnings;
        }
    };

    // 1) 权限：默认掩码掉 suid/sgid 以避免提权风险。
    if !p.is_symlink {
        let mode = if opts.preserve_suid {
            p.mode
        } else {
            p.mode & !0o6000
        };
        let rc = unsafe { libc::chmod(cpath.as_ptr(), mode as libc::mode_t) };
        if rc != 0 {
            warnings.push(format!(
                "chmod {:o}: {}",
                mode,
                std::io::Error::last_os_error()
            ));
        }
    }

    // 2) 属主：非 root 无法 chown，跳过以免每条产生一次失败 syscall。
    if opts.preserve_ownership {
        if is_root() {
            let rc =
                unsafe { libc::lchown(cpath.as_ptr(), p.uid as libc::uid_t, p.gid as libc::gid_t) };
            if rc != 0 && opts.strict_ownership {
                warnings.push(format!("lchown: {}", std::io::Error::last_os_error()));
            }
        } else if opts.strict_ownership {
            warnings.push("lchown requires root".into());
        }
    }

    // 3) 扩展属性（跳过安全敏感命名空间，除非显式允许）。
    if opts.preserve_xattrs {
        for (name, value) in &p.xattrs {
            if !opts.include_system_xattrs
                && (name.starts_with(b"security.") || name.starts_with(b"system."))
            {
                continue;
            }
            // macOS SIP 保护的系统属性，用户态永远无法写入，直接跳过以省去大量失败 syscall。
            #[cfg(target_os = "macos")]
            if matches!(
                name.as_slice(),
                b"com.apple.provenance" | b"com.apple.quarantine" | b"com.apple.macl"
            ) {
                continue;
            }
            if let Err(e) = xattr::set(&p.path, OsStr::from_bytes(name), value) {
                warnings.push(format!("xattr {}: {e}", String::from_utf8_lossy(name)));
            }
        }
    }

    // 4) BSD flags（macOS）。
    if let Some(flags) = p.bsd_flags {
        apply_bsd_flags(&cpath, flags, &mut warnings);
    }

    // 5) 时间戳：纳秒精度，symlink 用 AT_SYMLINK_NOFOLLOW。
    let ts = [
        libc::timespec {
            tv_sec: p.atime_sec as _,
            tv_nsec: p.atime_nsec as libc::c_long,
        },
        libc::timespec {
            tv_sec: p.mtime_sec as _,
            tv_nsec: p.mtime_nsec as libc::c_long,
        },
    ];
    let flags = if p.is_symlink {
        libc::AT_SYMLINK_NOFOLLOW
    } else {
        0
    };
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), ts.as_ptr(), flags) };
    if rc != 0 {
        warnings.push(format!("utimensat: {}", std::io::Error::last_os_error()));
    }
    warnings
}

#[cfg(target_os = "macos")]
fn apply_bsd_flags(cpath: &std::ffi::CString, flags: u32, warnings: &mut Vec<String>) {
    let rc = unsafe { libc::chflags(cpath.as_ptr(), flags) };
    if rc != 0 {
        warnings.push(format!("chflags: {}", std::io::Error::last_os_error()));
    }
}

#[cfg(not(target_os = "macos"))]
fn apply_bsd_flags(_cpath: &std::ffi::CString, _flags: u32, _warnings: &mut Vec<String>) {}

#[derive(Debug, Clone)]
pub struct RestoreOptions {
    pub preserve_permissions: bool,
    pub preserve_ownership: bool,
    pub strict_ownership: bool,
    pub preserve_xattrs: bool,
    pub preserve_suid: bool,
    pub include_system_xattrs: bool,
    pub overwrite: bool,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        Self {
            preserve_permissions: true,
            preserve_ownership: true,
            strict_ownership: false,
            preserve_xattrs: true,
            preserve_suid: false,
            include_system_xattrs: false,
            overwrite: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pax_record_length() {
        let r = pax_record(b"path", b"abc");
        let len: usize = r[..r.iter().position(|&b| b == b' ').unwrap()]
            .iter()
            .map(|&b| (b - b'0') as usize)
            .fold(0, |a, d| a * 10 + d);
        assert_eq!(len, r.len());
        assert_eq!(r, b"12 path=abc\n");
    }

    #[test]
    fn safe_path_rejects_traversal() {
        assert_eq!(safe_rel_path(b"a/b/c").unwrap(), PathBuf::from("a/b/c"));
        // 前导 `..` 兼容 GNU tar 安全剥离，解包仍落在目标目录内。
        assert_eq!(
            safe_rel_path(b"../../../project/go/src").unwrap(),
            PathBuf::from("project/go/src")
        );
        assert_eq!(safe_rel_path(b"../evil").unwrap(), PathBuf::from("evil"));
        // 中段 `..`、绝对路径、空路径一律拒绝。
        assert!(safe_rel_path(b"a/../../evil").is_err());
        assert!(safe_rel_path(b"/abs").is_err());
        assert!(safe_rel_path(b"").is_err());
        assert!(safe_rel_path(b"../..").is_err());
    }

    #[test]
    fn archive_name_normalizes_parent_dirs() {
        assert_eq!(archive_name_for(Path::new("../src")), PathBuf::from("src"));
        assert_eq!(
            archive_name_for(Path::new("./mydir")),
            PathBuf::from("mydir")
        );
        assert_eq!(
            archive_name_for(Path::new("/tmp/foo/bar")),
            PathBuf::from("bar")
        );
    }

    #[test]
    fn pax_time_parse() {
        assert_eq!(
            parse_pax_time(b"1700000000.123456789"),
            Some((1700000000, 123456789))
        );
        assert_eq!(parse_pax_time(b"1700000000"), Some((1700000000, 0)));
        assert_eq!(
            parse_pax_time(b"1700000000.5"),
            Some((1700000000, 500000000))
        );
    }
}
