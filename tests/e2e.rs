use rttar::archive::{create_archive, ArchiveOptions};
use rttar::extract::{extract_archive, list_archive, verify_archive, ExtractOptions};
use rttar::meta::RestoreOptions;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("rttar_e2e_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn src(&self) -> PathBuf {
        self.root.join("src")
    }
    fn dst(&self) -> PathBuf {
        self.root.join("dst")
    }
    fn archive(&self) -> PathBuf {
        self.root.join("out.tar.zst")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn build_rich_tree(src: &Path) {
    fs::create_dir_all(src.join("empty_dir")).unwrap();
    fs::create_dir_all(src.join("sub/readonly")).unwrap();

    // 普通文件（含内容、显式权限、纳秒 mtime）
    let f = src.join("sub/file.txt");
    fs::write(&f, b"hello rttar world\n").unwrap();
    fs::set_permissions(&f, fs::Permissions::from_mode(0o640)).unwrap();
    // 用 libc::utimensat 设置纳秒 mtime，避免依赖较新的 std::fs::set_times。
    let cpath = std::ffi::CString::new(f.as_os_str().as_bytes()).unwrap();
    let ts = [
        libc::timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: 1_700_000_000,
            tv_nsec: 123_456_789,
        },
    ];
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), ts.as_ptr(), 0) };
    assert_eq!(
        rc,
        0,
        "utimensat failed: {}",
        std::io::Error::last_os_error()
    );

    // 0 字节文件
    fs::write(src.join("zero.bin"), b"").unwrap();

    // 大文件触发多分块（8 MiB chunk 下用 20 MiB 数据）
    let big: Vec<u8> = (0..(20 * 1024 * 1024)).map(|i| (i % 251) as u8).collect();
    fs::write(src.join("big.bin"), &big).unwrap();

    // 空目录 + 只读目录（内含文件，检验两阶段权限回填）
    fs::write(src.join("sub/readonly/inside.txt"), b"inside").unwrap();
    fs::set_permissions(src.join("sub/readonly"), fs::Permissions::from_mode(0o555)).unwrap();

    // 硬链接
    fs::hard_link(&f, src.join("sub/hard.txt")).unwrap();

    // 符号链接（相对目标）
    symlink("sub/file.txt", src.join("sym.txt")).unwrap();

    // 扩展属性（macOS / Linux 通用 user.* 命名空间）
    #[cfg(target_os = "linux")]
    xattr::set(&f, "user.rttar_test", b"attr_value_123").unwrap();
    #[cfg(target_os = "macos")]
    xattr::set(&f, "com.apple.rttar_test", b"attr_value_123").unwrap();

    // 含换行与二进制字节的 xattr：复现 macOS FinderInfo / macl 触发的 PAX 解析失败。
    #[cfg(target_os = "linux")]
    xattr::set(&f, "user.rttar_binary", b"\x00\n\x0a\xff\x01").unwrap();
    #[cfg(target_os = "macos")]
    xattr::set(&f, "com.apple.rttar_binary", b"\x00\n\x0a\xff\x01").unwrap();
}

fn compare_tree(src: &Path, dst: &Path) -> (usize, Vec<String>) {
    let mut diffs = Vec::new();
    let mut count = 0;
    let mut src_items: Vec<PathBuf> = Vec::new();
    fn walk(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(base).unwrap().to_path_buf();
            out.push(rel.clone());
            if fs::symlink_metadata(&p).unwrap().file_type().is_dir() {
                walk(base, &p, out);
            }
        }
    }
    walk(src, src, &mut src_items);
    src_items.sort();

    for rel in &src_items {
        count += 1;
        let a = src.join(rel);
        let b = dst.join(rel);
        let ma = fs::symlink_metadata(&a).unwrap();
        let Ok(mb) = fs::symlink_metadata(&b) else {
            diffs.push(format!("missing: {}", rel.display()));
            continue;
        };
        let ta = ma.file_type();
        let tb = mb.file_type();
        if ta.is_symlink() != tb.is_symlink() || ta.is_dir() != tb.is_dir() {
            diffs.push(format!("type mismatch: {}", rel.display()));
            continue;
        }
        if ta.is_symlink() {
            if fs::read_link(&a).unwrap() != fs::read_link(&b).unwrap() {
                diffs.push(format!("symlink target mismatch: {}", rel.display()));
            }
            continue;
        }
        if (ma.mode() & 0o7777) != (mb.mode() & 0o7777) {
            diffs.push(format!(
                "mode mismatch {}: {:o} vs {:o}",
                rel.display(),
                ma.mode() & 0o7777,
                mb.mode() & 0o7777
            ));
        }
        if ma.mtime() != mb.mtime() || ma.mtime_nsec() != mb.mtime_nsec() {
            diffs.push(format!(
                "mtime mismatch {}: {}.{} vs {}.{}",
                rel.display(),
                ma.mtime(),
                ma.mtime_nsec(),
                mb.mtime(),
                mb.mtime_nsec()
            ));
        }
        if ma.ino() != mb.ino() && ma.nlink() > 1 && mb.nlink() != ma.nlink() {
            diffs.push(format!("hardlink count mismatch: {}", rel.display()));
        }
        if ta.is_file() {
            let ca = fs::read(&a).unwrap();
            let cb = fs::read(&b).unwrap();
            if ca != cb {
                diffs.push(format!("content mismatch: {}", rel.display()));
            }
            let mut xa: Vec<_> = xattr::list(&a).unwrap().collect();
            let mut xb: Vec<_> = xattr::list(&b).unwrap().collect();
            xa.sort();
            xb.sort();
            if xa != xb {
                diffs.push(format!("xattr list mismatch: {}", rel.display()));
            }
            for k in xa {
                if xattr::get(&a, &k).unwrap() != xattr::get(&b, &k).unwrap() {
                    diffs.push(format!("xattr value mismatch {}: {:?}", rel.display(), k));
                }
            }
        }
    }
    (count, diffs)
}

#[test]
fn roundtrip_preserves_all_attributes_and_every_entry() {
    let fx = Fixture::new("roundtrip");
    build_rich_tree(&fx.src());

    let opts = ArchiveOptions {
        level: 3,
        threads: 4,
        chunk_size: 2 * 1024 * 1024, // 强制多分块
        ..Default::default()
    };
    let st = create_archive(&[fx.src()], &fx.archive(), &opts).unwrap();
    assert!(
        st.frames >= 10,
        "20MiB 数据 + 元数据应产生多个分块，实际 {}",
        st.frames
    );

    let m = verify_archive(&fx.archive()).unwrap();
    assert_eq!(m.entry_count, st.entries);

    let names = list_archive(&fx.archive(), 4, 256 * 1024 * 1024).unwrap();
    assert_eq!(names.len() as u64, st.entries);

    let eopts = ExtractOptions {
        threads: 4,
        restore: RestoreOptions {
            preserve_suid: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let est = extract_archive(&fx.archive(), &fx.dst(), &eopts).unwrap();
    assert_eq!(est.entries, st.entries);

    // 绝对路径根归档为其末级名称 `src`，故解包在 dst/src 下。
    let (count, diffs) = compare_tree(&fx.src(), &fx.dst().join("src"));
    assert!(
        diffs.is_empty(),
        "属性差异 ({} 项):\n{}",
        diffs.len(),
        diffs.join("\n")
    );
    // 归档还包含根 `src/` 目录条目本身，因此 src 内部条目数 = st.entries - 1。
    assert_eq!(count as u64 + 1, st.entries, "解压文件数与归档条目数不一致");
}

#[test]
fn rejects_path_traversal() {
    let mut h = [0u8; 512];
    // 中段 `..` 会逃逸出目标目录，必须拒绝（前导 `..` 则由 GNU tar 兼容逻辑剥离）。
    h[0..12].copy_from_slice(b"a/../../evil");
    h[100..108].copy_from_slice(b"0000644\0");
    h[108..116].copy_from_slice(b"0000000\0");
    h[116..124].copy_from_slice(b"0000000\0");
    h[124..136].copy_from_slice(b"00000000000\0");
    h[136..148].copy_from_slice(b"00000000000\0");
    h[148..156].copy_from_slice(b"        ");
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    let sum: u64 = h.iter().map(|&b| b as u64).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());

    let fx = Fixture::new("traversal");
    let mut tar_bytes = h.to_vec();
    tar_bytes.extend_from_slice(&[0u8; 1024]);
    let compressed = zstd::bulk::Compressor::new(3)
        .unwrap()
        .compress(&tar_bytes)
        .unwrap();
    let mut file = fs::File::create(fx.archive()).unwrap();
    use std::io::Write;
    file.write_all(&rttar::format::DATA_MAGIC.to_le_bytes())
        .unwrap();
    file.write_all(&4u32.to_le_bytes()).unwrap();
    file.write_all(&(compressed.len() as u32).to_le_bytes())
        .unwrap();
    file.write_all(&compressed).unwrap();
    let m = rttar::format::Manifest {
        version: 1,
        entry_count: 1,
        total_raw_size: tar_bytes.len() as u64,
        frame_count: 1,
        raw_crc32: 0,
        frame_raw_sizes: vec![tar_bytes.len() as u32],
    };
    rttar::format::write_manifest_frame(&mut file, &m).unwrap();
    drop(file);

    let err = extract_archive(&fx.archive(), &fx.dst(), &ExtractOptions::default()).unwrap_err();
    assert!(matches!(err, rttar::Error::UnsafePath(_)), "got {err:?}");
}

fn ustar_header(name: &str, size: usize, typeflag: u8) -> [u8; 512] {
    let mut h = [0u8; 512];
    let nb = name.as_bytes();
    assert!(nb.len() <= 100);
    h[..nb.len()].copy_from_slice(nb);
    let mode: &[u8] = if typeflag == b'5' {
        b"0000755\0"
    } else {
        b"0000644\0"
    };
    h[100..108].copy_from_slice(mode);
    h[108..116].copy_from_slice(b"0000000\0");
    h[116..124].copy_from_slice(b"0000000\0");
    h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    h[136..148].copy_from_slice(b"00000000000\0");
    h[148..156].copy_from_slice(b"        ");
    h[156] = typeflag;
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    let sum: u64 = h.iter().map(|&b| b as u64).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    h
}

/// 旧版归档会把相对路径的 `..` 原样写入条目；解压须安全剥离前导 `..`，
/// 不报 UnsafePath，也不逃逸出目标目录。
#[test]
fn legacy_leading_parent_dirs_extract_safely() {
    let fx = Fixture::new("legacy");
    let mut tar_bytes = Vec::new();
    tar_bytes.extend_from_slice(&ustar_header("../../../project/go/src/", 0, b'5'));
    let content = b"legacy archive ok\n";
    tar_bytes.extend_from_slice(&ustar_header(
        "../../../project/go/src/a.txt",
        content.len(),
        b'0',
    ));
    tar_bytes.extend_from_slice(content);
    tar_bytes.extend_from_slice(&vec![0u8; (512 - content.len() % 512) % 512]);
    tar_bytes.extend_from_slice(&[0u8; 1024]);

    let mut crc = rttar::format::Crc32::new();
    crc.update(&tar_bytes);
    let compressed = zstd::bulk::Compressor::new(3)
        .unwrap()
        .compress(&tar_bytes)
        .unwrap();
    let mut file = fs::File::create(fx.archive()).unwrap();
    use std::io::Write;
    rttar::format::write_data_header(&mut file, compressed.len() as u32).unwrap();
    file.write_all(&compressed).unwrap();
    let m = rttar::format::Manifest {
        version: 1,
        entry_count: 2,
        total_raw_size: tar_bytes.len() as u64,
        frame_count: 1,
        raw_crc32: crc.finalize(),
        frame_raw_sizes: vec![tar_bytes.len() as u32],
    };
    rttar::format::write_manifest_frame(&mut file, &m).unwrap();
    drop(file);

    let est = extract_archive(&fx.archive(), &fx.dst(), &ExtractOptions::default()).unwrap();
    assert_eq!(est.entries, 2);
    assert_eq!(
        fs::read(fx.dst().join("project/go/src/a.txt")).unwrap(),
        content
    );
}
