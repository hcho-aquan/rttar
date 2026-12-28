//! 容器格式：pzstd 兼容的 12 字节 skippable frame 索引 + 定长 manifest。
//!
//! 布局：
//! ```text
//! [0x184D2A50 | 4 | comp_size(u32 LE)] [zstd frame]   × N
//! [0x184D2A51 | manifest_len(u32 LE)]  [manifest]     × 1
//! ```
//! 两段 magic 均落在 zstd skippable frame 范围 `0x184D2A50..=0x184D2A5F`，
//! 因此标准 `zstd -d` / `tar --zstd` 能完整解压；本程序借助索引按帧并行解压。

use crate::error::{Error, Result};
use std::io::{Read, Seek, SeekFrom, Write};

pub const DATA_MAGIC: u32 = 0x184D_2A50;
pub const MANIFEST_MAGIC: u32 = 0x184D_2A51;
pub const SKIPPABLE_HEADER_LEN: usize = 12;
pub const MANIFEST_PREFIX: &[u8; 8] = b"RTTAR1\0\0";
pub const MANIFEST_FIXED_LEN: usize = 36;
/// zstd 单帧压缩上限由 u32 表示（pzstd skippable header 约定），4 GiB 足够。
pub const MAX_FRAME_COMPRESSED: u64 = u32::MAX as u64;

#[derive(Debug, Clone, Copy)]
pub struct Frame {
    /// 压缩数据在文件中的起始偏移。
    pub offset: u64,
    /// 压缩数据字节数。
    pub compressed_size: u32,
    /// 解压后的原始 tar 字节数（来自 manifest）。
    pub raw_size: u32,
}

#[derive(Debug, Clone)]
pub struct Manifest {
    pub version: u32,
    pub entry_count: u64,
    pub total_raw_size: u64,
    pub frame_count: u32,
    pub raw_crc32: u32,
    pub frame_raw_sizes: Vec<u32>,
}

impl Manifest {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(MANIFEST_FIXED_LEN + self.frame_raw_sizes.len() * 4);
        out.extend_from_slice(MANIFEST_PREFIX);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.entry_count.to_le_bytes());
        out.extend_from_slice(&self.total_raw_size.to_le_bytes());
        out.extend_from_slice(&self.frame_count.to_le_bytes());
        out.extend_from_slice(&self.raw_crc32.to_le_bytes());
        for s in &self.frame_raw_sizes {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < MANIFEST_FIXED_LEN || &bytes[..8] != MANIFEST_PREFIX {
            return Err(Error::InvalidArchive("missing or invalid manifest".into()));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != 1 {
            return Err(Error::UnsupportedFormat(format!(
                "manifest version {version}"
            )));
        }
        let entry_count = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
        let total_raw_size = u64::from_le_bytes(bytes[20..28].try_into().unwrap());
        let frame_count = u32::from_le_bytes(bytes[28..32].try_into().unwrap());
        let raw_crc32 = u32::from_le_bytes(bytes[32..36].try_into().unwrap());
        let expected = MANIFEST_FIXED_LEN + frame_count as usize * 4;
        if bytes.len() != expected {
            return Err(Error::InvalidArchive(format!(
                "manifest size {} != expected {expected}",
                bytes.len()
            )));
        }
        let mut frame_raw_sizes = Vec::with_capacity(frame_count as usize);
        for chunk in bytes[36..].chunks_exact(4) {
            frame_raw_sizes.push(u32::from_le_bytes(chunk.try_into().unwrap()));
        }
        if frame_raw_sizes.iter().map(|&s| s as u64).sum::<u64>() != total_raw_size {
            return Err(Error::ManifestMismatch(
                "sum(frame_raw_sizes) != total_raw_size".into(),
            ));
        }
        Ok(Self {
            version,
            entry_count,
            total_raw_size,
            frame_count,
            raw_crc32,
            frame_raw_sizes,
        })
    }
}

pub fn write_data_header<W: Write>(w: &mut W, compressed_size: u32) -> Result<()> {
    w.write_all(&DATA_MAGIC.to_le_bytes())?;
    w.write_all(&4u32.to_le_bytes())?;
    w.write_all(&compressed_size.to_le_bytes())?;
    Ok(())
}

pub fn write_manifest_frame<W: Write>(w: &mut W, manifest: &Manifest) -> Result<()> {
    let bytes = manifest.encode();
    w.write_all(&MANIFEST_MAGIC.to_le_bytes())?;
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(&bytes)?;
    Ok(())
}

/// 顺序扫描 skippable 帧头，收集所有数据帧偏移与 manifest。
pub fn scan_frames<R: Read + Seek>(reader: &mut R) -> Result<(Vec<Frame>, Manifest)> {
    let file_len = reader.seek(SeekFrom::End(0))?;
    reader.seek(SeekFrom::Start(0))?;

    let mut header = [0u8; 8];
    let mut frames_raw: Vec<(u64, u32)> = Vec::new();
    let mut manifest: Option<Manifest> = None;
    let mut pos = 0u64;

    while pos < file_len {
        if file_len - pos < 8 {
            return Err(Error::InvalidArchive("truncated skippable header".into()));
        }
        reader.seek(SeekFrom::Start(pos))?;
        reader.read_exact(&mut header)?;
        let magic = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let size = u32::from_le_bytes(header[4..8].try_into().unwrap());

        match magic {
            DATA_MAGIC => {
                if size != 4 {
                    return Err(Error::InvalidArchive(format!(
                        "unexpected data header size {size}"
                    )));
                }
                let mut cs = [0u8; 4];
                reader.read_exact(&mut cs)?;
                let compressed_size = u32::from_le_bytes(cs);
                if compressed_size == 0 || pos + 12 + compressed_size as u64 > file_len {
                    return Err(Error::InvalidArchive("truncated data frame".into()));
                }
                frames_raw.push((pos + 12, compressed_size));
                pos += 12 + compressed_size as u64;
            }
            MANIFEST_MAGIC => {
                if size as u64 > file_len - pos - 8 || size as usize > 64 * 1024 * 1024 {
                    return Err(Error::InvalidArchive("invalid manifest size".into()));
                }
                let mut buf = vec![0u8; size as usize];
                reader.read_exact(&mut buf)?;
                manifest = Some(Manifest::decode(&buf)?);
                pos += 8 + size as u64;
            }
            _ => {
                return Err(Error::UnsupportedFormat(format!(
                    "unexpected skippable magic 0x{magic:08x} at offset {pos}"
                )));
            }
        }
    }

    let manifest =
        manifest.ok_or_else(|| Error::InvalidArchive("missing manifest frame".into()))?;
    if frames_raw.len() != manifest.frame_count as usize {
        return Err(Error::ManifestMismatch(format!(
            "frame count {} != manifest {}",
            frames_raw.len(),
            manifest.frame_count
        )));
    }
    let frames = frames_raw
        .into_iter()
        .zip(manifest.frame_raw_sizes.iter().copied())
        .map(|((offset, compressed_size), raw_size)| Frame {
            offset,
            compressed_size,
            raw_size,
        })
        .collect();
    Ok((frames, manifest))
}

/// SIMD 加速的 IEEE CRC32（x86 pclmulqdq / aarch64 crc32 硬件指令）。
pub struct Crc32 {
    hasher: crc32fast::Hasher,
}

impl Crc32 {
    pub fn new() -> Self {
        Self {
            hasher: crc32fast::Hasher::new(),
        }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
    }

    pub fn finalize(&self) -> u32 {
        self.hasher.clone().finalize()
    }
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn crc32_known_vector() {
        let mut c = Crc32::new();
        c.update(b"123456789");
        assert_eq!(c.finalize(), 0xCBF4_3926);
    }

    #[test]
    fn manifest_roundtrip() {
        let m = Manifest {
            version: 1,
            entry_count: 7,
            total_raw_size: 100,
            frame_count: 2,
            raw_crc32: 0x1234_5678,
            frame_raw_sizes: vec![40, 60],
        };
        let decoded = Manifest::decode(&m.encode()).unwrap();
        assert_eq!(decoded.entry_count, 7);
        assert_eq!(decoded.frame_raw_sizes, vec![40, 60]);
    }

    #[test]
    fn scan_frames_roundtrip() {
        let mut buf = Cursor::new(Vec::new());
        write_data_header(&mut buf, 11).unwrap();
        buf.write_all(&[0u8; 11]).unwrap();
        let m = Manifest {
            version: 1,
            entry_count: 1,
            total_raw_size: 32,
            frame_count: 1,
            raw_crc32: 0,
            frame_raw_sizes: vec![32],
        };
        write_manifest_frame(&mut buf, &m).unwrap();
        buf.set_position(0);
        let (frames, decoded) = scan_frames(&mut buf).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].offset, 12);
        assert_eq!(frames[0].compressed_size, 11);
        assert_eq!(frames[0].raw_size, 32);
        assert_eq!(decoded.entry_count, 1);
    }
}
