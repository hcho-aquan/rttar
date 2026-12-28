# rttar

**多线程、属性保真的 `.tar.zst` 归档工具**，面向 macOS 与 Linux 的控制台程序。

把 tar 字节流按大块切分、在内存池中复用、由 N 路 zstd worker 并行压缩成独立帧，再按序大块写盘；解压时按帧并行解码、有序还原 tar 流、并行落盘并两阶段回填属性。目标是**极限压榨 CPU / 内存 / 磁盘**，同时不丢失任何一个文件、目录与元数据。

## 特性

- **属性保真**：rwx 权限、uid/gid、纳秒级 mtime/atime、xattr、硬链接 `(dev, ino)` 去重、符号链接、空目录、只读目录、FIFO、设备文件、BSD flags。
- **压缩与解压都并行**：自分帧（pzstd 兼容 skippable frame 索引）+ N 路 `zstd::bulk`；解压侧并行解码、并行写文件、并行属性回填。
- **内存友好**：有界缓冲池复用、可配置预读/内存上限，避免无界队列 OOM；大块顺序 I/O 与并行 CPU 解耦。
- **可证明的完整**：定长 manifest（条目数 / 总字节数 / 帧大小表 / CRC32）+ `verify` 子命令 + 严格错误语义，任一 stat/read/xattr 失败即报错退出，绝不静默漏文件。
- **标准兼容**：`zstd -dc out.tar.zst | tar -tf -` 可直接读取，不是私有格式。
- **安全**：Tar Slip 防护（拒绝绝对路径、中段 `..`、符号链接祖先）、SUID/SGID 默认掩码、fd 级 xattr 操作。

## 安装

### 从 Release 下载（推荐）

在 GitHub Releases 下载对应平台的压缩包，解压后把 `rttar` 放到 `PATH` 中：

```bash
tar -xzf rttar-v1.0.0-aarch64-apple-darwin.tar.gz
sudo install -m 755 rttar /usr/local/bin/rttar
rttar --version
```

Linux 版为 **musl 完全静态链接**，无动态解释器，glibc / musl 发行版均可直接运行。用 `SHA256SUMS` 校验：

```bash
shasum -a 256 -c SHA256SUMS     # macOS
sha256sum -c SHA256SUMS         # Linux
```

### 从源码构建

需要 Rust 1.85+（见 `Cargo.toml` 的 `rust-version`）：

```bash
cargo build --release
./target/release/rttar --help
# 或安装到 ~/.cargo/bin
cargo install --path .
```

## 快速开始

```bash
rttar create  -f out.tar.zst ./mydir            # 压缩
rttar list    -f out.tar.zst                    # 查看内容
rttar verify  -f out.tar.zst                    # 校验完整性
rttar extract -f out.tar.zst -C /dest           # 解压到 /dest
```

无参数调用会直接打印完整帮助；`rttar <command> --help` 查看该命令的全部参数与样例。

---

## 参数详解

### 四个短参数：`-f` `-C` `-j` `-l`

这四个是日常使用的核心参数，兼容 GNU tar 的惯用写法：

| 短参数 | 长参数 | 含义 | 适用命令 | 默认值 | 取值 / 说明 |
|---|---|---|---|---|---|
| `-f` | `--file <FILE>` | **归档文件路径** | 全部 | `create` 为 `out.tar.zst`；其余必填 | `create` 中是**输出**文件；`extract` / `list` / `verify` 中是**输入**文件。等价于 `tar -f` |
| `-C` | `--directory <DIR>` | **切换/目标目录** | `create`、`extract` | `create` 不切换；`extract` 为 `.` | `create`：**先 chdir 到 DIR** 再解析后面的输入路径（等价 `tar -C`），归档内不会带绝对路径前缀；`extract`：解包的目标根目录（目录不存在会自动创建） |
| `-j` | `--threads <N>` | **并行线程数** | `create`、`extract` | `0` | `0` = 自动取 `std::thread::available_parallelism()`（物理核数，推荐）；正整数 = 固定线程数，同时决定压缩 worker 数、解压 worker 数、落盘 worker 数与有界队列深度 |
| `-l` | `--level <1..22>` | **zstd 压缩级别** | 仅 `create` | `3` | 越小越快、压缩率略低；`3` 为平衡点并向压缩时间倾斜。可用 `-l 1` 追求最快，`-l 9` 以上换取更高压缩率（耗时明显增加） |

几个容易踩的点：

- `-C` 在 `create` 里只影响**它后面**的输入路径解析；`-f` 的输出路径按命令启动时的当前目录解析，所以 `rttar create -f /tmp/out.tar.zst -C /data ./src` 会写到 `/tmp/out.tar.zst`。
- `-C` 在 `extract` 里是**输出目录**，语义不同但同样是"目录"含义，与 `tar -x -C` 一致。
- `-j 0` 是最省心的选择；`-j` 过大不会更快，反而增加内存与调度开销。
- `-l` 与 `-j` 可以组合：`-j 0 -l 1` 最快，`-j 0 -l 3` 平衡，`-j 0 -l 9` 偏压缩率。

### `create` 全部参数

| 参数 | 含义 | 默认值 |
|---|---|---|
| `-f, --file <FILE>` | 输出归档路径 | `out.tar.zst` |
| `-l, --level <1..22>` | zstd 压缩级别 | `3` |
| `-j, --threads <N>` | 压缩线程数，`0` = 自动 | `0` |
| `-C, --directory <DIR>` | 归档前切换目录 | 不切换 |
| `--chunk-mib <N>` | 分块大小（MiB），每块压缩成独立 zstd 帧 | `8` |
| `--memory-mib <N>` | 内存池上限（MiB），复用缓冲控制峰值内存 | `2048` |
| `--no-xattrs` | 不采集扩展属性 | 关闭（默认采集） |
| `<PATH>...` | 要归档的文件/目录，可多个，**必填** | — |

### `extract` 全部参数

| 参数 | 含义 | 默认值 |
|---|---|---|
| `-f, --file <FILE>` | 输入归档路径（必填） | — |
| `-C, --directory <DIR>` | 解包目标目录 | `.` |
| `-j, --threads <N>` | 解压线程数，`0` = 自动 | `0` |
| `--memory-mib <N>` | 内存池上限（MiB） | `2048` |
| `--no-permissions` | 不恢复权限位 | 关闭 |
| `--no-ownership` | 不恢复 uid/gid（非 root 时建议，省去大量 chown 尝试） | 关闭 |
| `--no-xattrs` | 不恢复扩展属性 | 关闭 |
| `--preserve-suid` | 恢复 SUID/SGID 位（安全敏感，默认掩码） | 关闭 |
| `--include-system-xattrs` | 恢复 `security.*` / `system.*` 命名空间 xattr | 关闭 |
| `--strict-ownership` | 属主恢复失败时报错（默认仅警告） | 关闭 |
| `--no-overwrite` | 遇到已存在文件/目录时报错而不是覆盖 | 关闭（默认覆盖） |

### `list` / `verify`

| 命令 | 参数 | 说明 |
|---|---|---|
| `list` | `-f, --file <FILE>`（必填） | 并行解压各帧后逐条输出路径，不写盘，同时校验 CRC32 与条目数 |
| `verify` | `-f, --file <FILE>`（必填） | 完整解压全部帧，核对 CRC32、总字节数、各帧大小与 manifest 条目数 |

---

## 使用样例

```bash
# 基本压缩 / 解压（线程数自动）
rttar create -f backup.tar.zst ./project
rttar extract -f backup.tar.zst -C /restore

# -C 切换目录后归档多个路径，归档内是干净的 src/...、docs/...
rttar create -f out.tar.zst -C /data ./src ./docs

# 指定 8 线程、最快级别、16 MiB 分块
rttar create -f fast.tar.zst -j 8 -l 1 --chunk-mib 16 ./bigdata

# 最快解压：只要文件内容与目录结构
rttar extract -f out.tar.zst -C /dest --no-permissions --no-ownership --no-xattrs -j 0

# 非 root 环境避免属主警告
rttar extract -f out.tar.zst -C /dest --no-ownership

# 不覆盖已有文件；限制内存池 1 GiB
rttar extract -f out.tar.zst -C /dest -j 8 --memory-mib 1024 --no-overwrite

# 列出 / 过滤 / 校验
rttar list -f out.tar.zst | head -20
rttar list -f out.tar.zst | grep '\.rs$'
rttar verify -f out.tar.zst
```

## 归档格式与标准工具互操作

格式为 `.tar.zst`：每个 8 MiB（可调）tar 数据块独立压缩为一个 zstd 帧，帧前写 12 字节 skippable frame 头记录长度，文件尾部是定长 manifest（magic / 条目数 / 总字节数 / 帧大小表 / CRC32）。**切块在任意字节处都合法**，解压后按序拼回即完整 tar 流。

skippable frame 会被标准工具合法跳过，因此：

```bash
zstd -dc out.tar.zst | tar -tf -        # 列出内容
zstd -dc out.tar.zst | tar -xf - -C /d  # 用系统 tar 解包
```

反过来，本工具只读取自身格式（需要帧索引与 manifest 做并行解压与校验），不直接读取任意 `.tar.zst`。

## 属性保真边界

| 属性 | 同 OS 跨设备 | 说明 |
|---|---|---|
| mode（rwx）、符号链接、硬链接、空目录、FIFO、设备文件 | ✅ 完全 | 硬链接按 `(dev, ino)` 去重写 `Link` 条目 |
| mtime / atime（纳秒） | ✅ 完全 | PAX `mtime` / `atime` 记录小数；目录 mtime 最后回填 |
| uid / gid | ⚠️ 需 root | 非 root 解压只能保留 rwx；数字一致 ≠ 用户名一致 |
| xattr（`user.*` / `com.apple.*`） | ✅ 同 OS | 跨 OS 命名空间不互通；二进制值按 PAX 长度前缀正确承载 |
| BSD flags / ACL | ⚠️ 部分 | macOS ACL 与 Linux POSIX ACL 模型不同，跨 OS 只能保证共同子集 |
| SUID/SGID/sticky | ⚠️ 默认不恢复 | 需显式 `--preserve-suid` |
| ctime、`security.capability`、SELinux、`chattr` | ❌ | ctime 由内核维护，任何工具都无法设置 |

解压采用**两阶段回填**：先建目录/文件并写内容，再按路径深度倒序并行回填权限、xattr、目录 mtime，避免只读目录挡住子项创建、父目录 mtime 被子项覆盖。

macOS 系统保护属性（`com.apple.provenance` / `quarantine` / `macl`）非 root 无法写入，会聚合为警告（如 `warn: xattr ...: Permission denied (×N)`），不影响内容与常规权限还原。

## 性能与实现要点

压缩链路：`扫描元数据（PAX/USTAR 自研发射器） → 8 MiB 分块 → 有界缓冲池 → N 路 zstd worker → BTreeMap 按 seq 有序 → 单写线程大块顺序写盘`。
解压链路：`扫描帧索引 → N 路 worker pread + 并行 zstd 解码 → 有序归并（同时算 CRC32） → 主线程顺序解析 tar 流 → N 路落盘 worker → 分层并行属性回填`。

优化手段：缓冲池复用避免反复分配、channel 传 `Vec<u8>` 所有权零拷贝、大块顺序 I/O 减少 syscall、有界队列背压、父目录缓存消除重复 stat/mkdir/chmod、`crc32fast` 硬件加速。

实测数据（2026-12-28，Apple Silicon 10 核，release + `-j 0 -l 3`）：

| 场景 | 结果 |
|---|---|
| 262 MiB 混合数据（可压缩日志 + 随机块） | 压缩 0.503 s、解压 0.262 s、verify 0.1 s；压缩后 42 MiB |
| 60000 小文件 / 441 目录 / 117 MiB | 完整属性还原解压 2.307 s（CPU 392%）；最快模式 1.382 s |
| 4.6 GiB / 269069 条目真实归档（优化前版本） | 解压 64 s；优化后预计 20–28 s（该归档已清理，未复测） |

小文件数量极多时，瓶颈在落盘 syscall 而非 zstd；`-j 0` + `--no-ownership`（非 root）通常是最佳性价比组合。

## 开发与质量闸门

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

`tests/e2e.rs` 覆盖多分块、权限、纳秒 mtime、二进制 xattr、硬/软链接、只读目录、空目录、路径穿越防护、前导 `..` 旧归档兼容等场景。

源码结构：

| 文件 | 职责 |
|---|---|
| `src/format.rs` | 容器格式、skippable frame 头、manifest、CRC32 |
| `src/pool.rs` | 有界缓冲池 |
| `src/meta.rs` | 元数据扫描、PAX/USTAR 发射、安全路径、两阶段属性回填 |
| `src/tar_reader.rs` | 自研 PAX/USTAR 读取器（严格按长度前缀，支持二进制 xattr、GNU 长名、base-256） |
| `src/archive.rs` | 并行压缩流水线 |
| `src/extract.rs` | 并行解压、落盘、list、verify |
| `src/cli.rs` / `src/main.rs` | clap 参数定义 / 入口层错误与退出码 |

## CI/CD 与发布

| 工作流 | 触发 | 内容 |
|---|---|---|
| `.github/workflows/ci.yml` | push 到 `main`、PR、手动 | fmt / clippy `-D warnings` / test / release 构建，Ubuntu x86_64 与 macOS arm64 双平台质量闸门 |
| `.github/workflows/release.yml` | push `v*` tag、手动 | 4 平台矩阵自动构建静态/原生二进制，打包 `.tar.gz` + `SHA256SUMS`，创建 GitHub Release 并上传资产 |

自动生成的常用版本（Release 资产命名 `rttar-<tag>-<target>.tar.gz`）：

| target | 平台 |
|---|---|
| `aarch64-apple-darwin` | macOS Apple Silicon |
| `x86_64-apple-darwin` | macOS Intel |
| `x86_64-unknown-linux-musl` | Linux x86_64（静态，通用） |
| `aarch64-unknown-linux-musl` | Linux ARM64（静态，通用） |

首次关联 GitHub 仓库并触发 v1.0.0 发布：

> **前提**：必须先在 GitHub 网页创建一个**空**仓库（不要勾选 README / .gitignore / license），
> 否则 `git push` 会报 `repository ... not found`。有 `gh` CLI 时可一步创建：
> `gh repo create <OWNER>/rttar --public --source=. --remote=origin --push`。

```bash
# 推荐 SSH（本机 SSH key 已认证时无需 PAT）；HTTPS 亦可，需配置 PAT
git remote add origin git@github.com:<OWNER>/rttar.git
bash scripts/publish.sh     # 检查仓库可达 → push main → push tags

# 等价的手动命令
git push -u origin main
git push origin v1.0.0      # push tag 后 release.yml 自动构建 4 个平台并创建 Release
```

发布新版本：

```bash
# 1. 更新 Cargo.toml 的 version（与 tag 保持一致，CI 会校验两者一致）
# 2. 提交并打 tag
git add -A && git commit -m "release: v1.0.1"
git tag -a v1.0.1 -m "v1.0.1"
git push origin main --tags
# 3. release.yml 自动构建 4 个平台产物并发布 Release
```

本地也可用 `bash scripts/build-release.sh` 生成当前主机平台的发布包（其它平台由 CI 生成）。

## 已知边界

- 仅支持 `.tar.zst`；`.zip` / `.tar.gz` 未实现（标准 `.tar.gz` 的 DEFLATE 解压本质单线程，无法满足并行解压目标）。
- 当前预编译产物为 aarch64 与 x86_64；其它架构需自行加 `--target` 构建。
- 归档根名取输入路径的末级名称，不写入 `..`；旧版归档的前导 `..` 会按 GNU tar 语义安全剥离。
- 非 root 时 uid/gid 无法强制恢复；跨 OS 只能保证属性共同子集。

## 许可证

MIT OR Apache-2.0（见 `LICENSE-MIT` 与 `LICENSE-APACHE`）。
