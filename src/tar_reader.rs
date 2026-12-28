//! 自研 PAX / USTAR 合规 tar 流读取器。
//!
//! 严格按 PAX 记录的 `<len> <key>=<value>\n` 长度前缀切分，
//! 正确承载含换行与任意二进制字节的扩展属性值（macOS `com.apple.FinderInfo`、
//! `com.apple.macl` 等），并兼容 GNU 长名 / 长链接名与 PAX 全局头。
//! 同时兼容本工具旧版归档中带前导 `..` 的条目路径（由 `safe_rel_path` 安全剥离）。

use crate::error::{Error, Result};
use crate::meta::{self, EntryKind, PendingMeta};
use std::io::{self, Read, Write};

const BLOCK: usize = 512;
/// PAX 扩展头 / GNU 长名负载的安全上限，防止恶意归档触发超大分配。
const MAX_META_PAYLOAD: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct TarEntry {
    pub path: Vec<u8>,
    pub kind: EntryKind,
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub atime_sec: i64,
    pub atime_nsec: u32,
    pub link_target: Option<Vec<u8>>,
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    pub bsd_flags: Option<u32>,
    pub dev_major: u32,
    pub dev_minor: u32,
}

pub struct TarReader<R: Read> {
    r: R,
    global_pax: Vec<(Vec<u8>, Vec<u8>)>,
    pending_pax: Vec<(Vec<u8>, Vec<u8>)>,
    gnu_long_name: Option<Vec<u8>>,
    gnu_long_link: Option<Vec<u8>>,
    pending_data: u64,
    finished: bool,
}

impl<R: Read> TarReader<R> {
    pub fn new(r: R) -> Self {
        Self {
            r,
            global_pax: Vec::new(),
            pending_pax: Vec::new(),
            gnu_long_name: None,
            gnu_long_link: None,
            pending_data: 0,
            finished: false,
        }
    }

    /// 读取下一个真实条目；调用后必须调用 `drain_data_to` 或 `skip_data` 消费其数据。
    pub fn next_entry(&mut self) -> Result<Option<TarEntry>> {
        if self.pending_data > 0 {
            return Err(Error::InvalidArchive(
                "previous entry data not consumed".into(),
            ));
        }
        if self.finished {
            return Ok(None);
        }
        let mut h = [0u8; BLOCK];
        loop {
            let got = self.r.read(&mut h)?;
            if got == 0 {
                self.finished = true;
                return Ok(None);
            }
            if got < BLOCK {
                self.r.read_exact(&mut h[got..])?;
            }
            if h.iter().all(|&b| b == 0) {
                self.finished = true;
                return Ok(None);
            }
            verify_checksum(&h)?;
            let size = parse_octal(&h[124..136])?;
            match h[156] {
                b'x' => {
                    let data = self.read_meta_payload(size)?;
                    self.pending_pax.extend(parse_pax_records(&data)?);
                }
                b'g' => {
                    let data = self.read_meta_payload(size)?;
                    self.global_pax = parse_pax_records(&data)?;
                }
                b'L' => {
                    self.gnu_long_name = Some(self.read_meta_payload(size)?);
                }
                b'K' => {
                    self.gnu_long_link = Some(self.read_meta_payload(size)?);
                }
                _ => {
                    let mut pax = self.global_pax.clone();
                    pax.append(&mut self.pending_pax);
                    let entry = build_entry(
                        &h,
                        size,
                        self.gnu_long_name.take(),
                        self.gnu_long_link.take(),
                        &pax,
                    )?;
                    self.pending_data = entry.size;
                    return Ok(Some(entry));
                }
            }
        }
    }

    /// 将当前条目的数据写入 `w`，并跳过 512 字节对齐填充。
    pub fn drain_data_to<W: Write>(&mut self, w: &mut W) -> Result<()> {
        let size = self.pending_data;
        if size == 0 {
            self.skip_padding(0);
            return Ok(());
        }
        let written = io::copy(&mut (&mut self.r).take(size), w)?;
        if written != size {
            return Err(Error::InvalidArchive(format!(
                "short tar data: expected {size}, got {written}"
            )));
        }
        self.skip_padding(size);
        self.pending_data = 0;
        Ok(())
    }

    /// 跳过当前条目的数据与对齐填充（用于目录、链接、设备等非普通文件）。
    pub fn skip_data(&mut self) -> Result<()> {
        let mut sink = io::sink();
        self.drain_data_to(&mut sink)
    }

    fn skip_padding(&mut self, size: u64) {
        let pad = (512 - size % 512) % 512;
        if pad > 0 {
            let mut z = [0u8; 512];
            let _ = self.r.read_exact(&mut z[..pad as usize]);
        }
    }

    fn read_meta_payload(&mut self, size: u64) -> Result<Vec<u8>> {
        if size > MAX_META_PAYLOAD {
            return Err(Error::InvalidArchive(format!(
                "tar metadata payload too large: {size}"
            )));
        }
        let mut buf = vec![0u8; size as usize];
        self.r.read_exact(&mut buf)?;
        self.skip_padding(size);
        Ok(buf)
    }
}

/// 按 PAX 长度前缀精确切分记录，值可含换行与任意二进制字节。
pub fn parse_pax_records(data: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let sp = data[pos..]
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| Error::InvalidArchive("malformed pax record length".into()))?;
        let len_str = std::str::from_utf8(&data[pos..pos + sp])
            .map_err(|_| Error::InvalidArchive("malformed pax record length".into()))?;
        let rec_len: usize = len_str
            .parse()
            .map_err(|_| Error::InvalidArchive("malformed pax record length".into()))?;
        if rec_len <= sp + 1 || pos + rec_len > data.len() {
            return Err(Error::InvalidArchive(
                "malformed pax record boundary".into(),
            ));
        }
        let mut kv = &data[pos + sp + 1..pos + rec_len];
        if kv.last() == Some(&b'\n') {
            kv = &kv[..kv.len() - 1];
        }
        let eq = kv
            .iter()
            .position(|&b| b == b'=')
            .ok_or_else(|| Error::InvalidArchive("malformed pax key=value".into()))?;
        out.push((kv[..eq].to_vec(), kv[eq + 1..].to_vec()));
        pos += rec_len;
    }
    Ok(out)
}

fn verify_checksum(h: &[u8; BLOCK]) -> Result<()> {
    let stored = parse_octal(&h[148..156])?;
    let sum: u64 = h
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                b' ' as u64
            } else {
                b as u64
            }
        })
        .sum();
    if sum != stored {
        return Err(Error::InvalidArchive(format!(
            "tar checksum mismatch: {sum} != {stored}"
        )));
    }
    Ok(())
}

/// 解析 tar 的八进制数值字段，兼容 GNU base-256 扩展。
fn parse_octal(field: &[u8]) -> Result<u64> {
    if let Some(&first) = field.first() {
        if first & 0x80 != 0 {
            let mut v = (first & 0x7f) as u64;
            for &b in &field[1..] {
                v = (v << 8) | b as u64;
            }
            return Ok(v);
        }
    }
    let end = field
        .iter()
        .position(|&b| b == 0 || b == b' ')
        .unwrap_or(field.len());
    let s = std::str::from_utf8(&field[..end])
        .map_err(|_| Error::InvalidArchive("non-UTF8 octal field".into()))?
        .trim();
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8)
        .map_err(|_| Error::InvalidArchive(format!("invalid octal field: {s:?}")))
}

fn cstr(field: &[u8]) -> Vec<u8> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    field[..end].to_vec()
}

fn ustar_path(h: &[u8; BLOCK]) -> Vec<u8> {
    let prefix = cstr(&h[345..500]);
    let name = cstr(&h[0..100]);
    if prefix.is_empty() {
        name
    } else {
        let mut out = prefix;
        out.push(b'/');
        out.extend_from_slice(&name);
        out
    }
}

fn build_entry(
    h: &[u8; BLOCK],
    size: u64,
    gnu_name: Option<Vec<u8>>,
    gnu_link: Option<Vec<u8>>,
    pax: &[(Vec<u8>, Vec<u8>)],
) -> Result<TarEntry> {
    let kind = EntryKind::from_typeflag(h[156])
        .ok_or_else(|| Error::UnsupportedFormat(format!("tar typeflag {:?}", h[156])))?;
    let mut path = gnu_name.unwrap_or_else(|| ustar_path(h));
    let mut link_target = gnu_link.or_else(|| {
        let l = cstr(&h[157..257]);
        (!l.is_empty()).then_some(l)
    });
    let mut mode = parse_octal(&h[100..108])? as u32;
    let mut uid = parse_octal(&h[108..116])?;
    let mut gid = parse_octal(&h[116..124])?;
    let mut size = size;
    let mut mtime_sec = parse_octal(&h[136..148])? as i64;
    let mut atime_sec = mtime_sec;
    let mut mtime_nsec = 0u32;
    let mut atime_nsec = 0u32;
    let dev_major = parse_octal(&h[329..337])? as u32;
    let dev_minor = parse_octal(&h[337..345])? as u32;

    let mut pm = PendingMeta {
        path: std::path::PathBuf::new(),
        mode,
        uid,
        gid,
        mtime_sec,
        mtime_nsec,
        atime_sec,
        atime_nsec,
        xattrs: Vec::new(),
        bsd_flags: None,
        is_symlink: kind == EntryKind::Symlink,
        depth: 0,
    };

    for (key, value) in pax {
        match key.as_slice() {
            b"path" => path = value.clone(),
            b"linkpath" => link_target = Some(value.clone()),
            b"size" => {
                let s = std::str::from_utf8(value)
                    .map_err(|_| Error::InvalidArchive("invalid pax size".into()))?;
                size = s
                    .parse()
                    .map_err(|_| Error::InvalidArchive("invalid pax size".into()))?;
            }
            b"uid" => {
                let s = std::str::from_utf8(value)
                    .map_err(|_| Error::InvalidArchive("invalid pax uid".into()))?;
                uid = s
                    .parse()
                    .map_err(|_| Error::InvalidArchive("invalid pax uid".into()))?;
            }
            b"gid" => {
                let s = std::str::from_utf8(value)
                    .map_err(|_| Error::InvalidArchive("invalid pax gid".into()))?;
                gid = s
                    .parse()
                    .map_err(|_| Error::InvalidArchive("invalid pax gid".into()))?;
            }
            _ => meta::parse_pax_kv(key, value, &mut pm),
        }
    }

    mode = pm.mode;
    mtime_sec = pm.mtime_sec;
    mtime_nsec = pm.mtime_nsec;
    atime_sec = pm.atime_sec;
    atime_nsec = pm.atime_nsec;
    Ok(TarEntry {
        path,
        kind,
        mode,
        uid,
        gid,
        size,
        mtime_sec,
        mtime_nsec,
        atime_sec,
        atime_nsec,
        link_target,
        xattrs: pm.xattrs,
        bsd_flags: pm.bsd_flags,
        dev_major,
        dev_minor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pax_records_allow_newlines_and_binary_xattr_values() {
        let mut data = Vec::new();
        for (k, v) in [
            (b"path".as_slice(), b"a/b.txt".as_slice()),
            (
                b"SCHILY.xattr.com.apple.FinderInfo".as_slice(),
                b"\x00\n\x0a\xff".as_slice(),
            ),
        ] {
            let rec_len = 3 + k.len() + v.len();
            let total = rec_len + rec_len.to_string().len();
            data.extend_from_slice(format!("{total} ").as_bytes());
            data.extend_from_slice(k);
            data.push(b'=');
            data.extend_from_slice(v);
            data.push(b'\n');
        }
        let recs = parse_pax_records(&data).unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].1, b"a/b.txt");
        assert_eq!(recs[1].1, b"\x00\n\x0a\xff");
    }

    #[test]
    fn octal_and_base256() {
        assert_eq!(parse_octal(b"0000644\0").unwrap(), 0o644);
        assert_eq!(parse_octal(b"00000000000 ").unwrap(), 0);
        assert_eq!(parse_octal(&[0x80, 0, 0, 0, 0, 0, 0, 1]).unwrap(), 1);
    }
}
