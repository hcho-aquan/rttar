//! CLI 参数定义（clap derive），命令风格兼容 GNU tar 的核心习惯。

use clap::{ArgAction, Parser, Subcommand};
use std::path::PathBuf;

const TOP_AFTER_HELP: &str = "\
命令一览：
  create    创建归档（压缩）：扫描元数据 → 分块 → 多路并行 zstd → 顺序写盘
  extract   解包归档（解压）：按帧并行解压 → 有序还原 tar 流 → 两阶段属性回填
  list      列出归档内全部条目路径（不写盘）
  verify    校验归档完整性（CRC32 + 各帧解压 + 条目数 + manifest）

短参数速查（GNU tar 习惯）：
  -f, --file <FILE>       归档路径：create 为输出（默认 out.tar.zst）；
                          extract / list / verify 为输入（必填）
  -C, --directory <DIR>   create：先切换到 DIR 再解析后续输入路径（等价 tar -C）；
                          extract：解包目标目录（默认当前目录 .）
  -j, --threads <N>       并行线程数，0 = 自动取物理核数；create / extract 有效
  -l, --level <1..22>     zstd 压缩级别，越小越快，默认 3（向压缩时间倾斜）；仅 create

  其余长参数（--chunk-mib / --memory-mib / --no-* / --preserve-suid 等）
  见 `rttar <command> --help`，或 README.md 的完整参数表。

常用样例：
  rttar create -f out.tar.zst ./mydir
  rttar create -f out.tar.zst -j 0 -l 3 -C /data ./src ./docs
  rttar extract -f out.tar.zst -C /dest
  rttar extract -f out.tar.zst -C /dest --no-ownership -j 8
  rttar list -f out.tar.zst
  rttar verify -f out.tar.zst

格式说明：
  默认格式为 .tar.zst（pzstd 兼容的 skippable frame 索引），标准工具可直接读取：
    zstd -dc out.tar.zst | tar -tf -

属性保真：
  保留 rwx 权限、属主、纳秒 mtime/atime、xattr、硬/软链接、空目录、只读目录、
  FIFO 与设备文件；解压采用两阶段回填（按深度倒序）保证父目录 mtime 与只读权限不被覆盖。
  默认掩码 SUID/SGID；uid/gid 还原需 root；跨平台只能保证共同子集。

更多帮助：
  rttar <command> --help    查看某个子命令的全部参数与样例
  rttar help <command>      同上";

const CREATE_AFTER_HELP: &str = "\
样例：
  # 压缩单个目录（线程数自动 = 物理核数，级别 3）
  rttar create -f out.tar.zst ./mydir

  # 切换到 /data 后再归档 src 与 docs，归档内不含绝对路径前缀
  rttar create -f out.tar.zst -C /data ./src ./docs

  # 指定 8 线程、更快的级别 1、16 MiB 分块
  rttar create -f fast.tar.zst -j 8 -l 1 --chunk-mib 16 ./bigdata

  # 不采集扩展属性（跨平台迁移或不需要 xattr 时）
  rttar create -f portable.tar.zst --no-xattrs ./project

注意：
  - 归档根名取输入路径的末级名称，绝不写入 `..`，解压时安全可控。
  - 任一条目 stat/xattr 读取失败即报错退出，不会静默漏文件。";

const EXTRACT_AFTER_HELP: &str = "\
样例：
  # 解压到指定目录
  rttar extract -f out.tar.zst -C /dest

  # 非 root 环境：跳过属主恢复（避免大量 chown 警告）
  rttar extract -f out.tar.zst -C /dest --no-ownership

  # 最快模式：不恢复权限/属主/xattr，仅还原文件内容与目录结构
  rttar extract -f out.tar.zst -C /dest --no-permissions --no-ownership --no-xattrs -j 0

  # 只解压 8 线程，内存池限制 1 GiB
  rttar extract -f out.tar.zst -C /dest -j 8 --memory-mib 1024

  # 不覆盖已存在文件
  rttar extract -f out.tar.zst -C /dest --no-overwrite

注意：
  - 已内置 Tar Slip 防护：拒绝绝对路径、中段 `..` 及符号链接祖先穿越；
    旧版归档的前导 `..` 会按 GNU tar 语义安全剥离到目标目录内。
  - macOS 系统保护属性（com.apple.provenance/quarantine/macl）非 root 无法写入，
    会聚合为警告，不影响内容与常规权限还原。";

const LIST_AFTER_HELP: &str = "\
样例：
  rttar list -f out.tar.zst
  rttar list -f out.tar.zst | head -20
  rttar list -f out.tar.zst | grep '\\.rs$'

说明：并行解压各帧后逐条输出归档路径，不写盘；同时校验 CRC32 与条目数。";

const VERIFY_AFTER_HELP: &str = "\
样例：
  rttar verify -f out.tar.zst

说明：完整解压全部帧并核对 CRC32、总字节数、各帧大小与条目数；
  输出 ok 时表示归档未损坏，可用于传输后的完整性确认。";

#[derive(Debug, Parser)]
#[command(
    name = "rttar",
    version,
    about = "多线程、属性保真的 tar.zst 归档工具（macOS / Linux）",
    long_about = "使用大块预读 + 内存池复用 + N 路并行 zstd 压缩/解压，完整保留权限、属主、纳秒时间戳、xattr、硬/软链接。\n\
    支持 create / extract / list / verify 四个子命令；输入 `rttar <command> --help` 查看各命令的全部参数与样例。",
    after_help = TOP_AFTER_HELP,
    subcommand_required = true,
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// 创建归档（压缩）
    Create(CreateArgs),
    /// 解包归档（解压）
    Extract(ExtractArgs),
    /// 列出归档内容
    List(ListArgs),
    /// 校验归档完整性（CRC32 + 帧大小 + manifest）
    Verify(VerifyArgs),
}

#[derive(Debug, Parser)]
#[command(after_help = CREATE_AFTER_HELP)]
pub struct CreateArgs {
    /// 输出归档路径（默认 out.tar.zst）
    #[arg(short = 'f', long = "file", default_value = "out.tar.zst")]
    pub file: PathBuf,

    /// 压缩级别（1..=22，越小越快；默认 3，平衡并向时间倾斜）
    #[arg(short = 'l', long = "level", default_value_t = 3, value_parser = clap::value_parser!(i32).range(1..=22))]
    pub level: i32,

    /// 压缩线程数（0 = 自动检测物理核数）
    #[arg(short = 'j', long = "threads", default_value_t = 0)]
    pub threads: usize,

    /// 分块大小（MiB，默认 8；每块压缩为独立 zstd 帧以支持并行解压）
    #[arg(long = "chunk-mib", default_value_t = 8)]
    pub chunk_mib: usize,

    /// 内存池上限（MiB，默认 2048；复用缓冲，控制峰值内存）
    #[arg(long = "memory-mib", default_value_t = 2048)]
    pub memory_mib: usize,

    /// 归档前切换到该目录（等价 tar -C，影响后续输入路径的相对解析）
    #[arg(short = 'C', long = "directory")]
    pub directory: Option<PathBuf>,

    /// 不采集扩展属性
    #[arg(long = "no-xattrs", action = ArgAction::SetTrue)]
    pub no_xattrs: bool,

    /// 要归档的路径（一个或多个文件/目录）
    #[arg(required = true, value_name = "PATH")]
    pub inputs: Vec<PathBuf>,
}

#[derive(Debug, Parser)]
#[command(after_help = EXTRACT_AFTER_HELP)]
pub struct ExtractArgs {
    /// 输入归档路径
    #[arg(short = 'f', long = "file", required = true)]
    pub file: PathBuf,

    /// 解包目标目录（默认当前目录）
    #[arg(short = 'C', long = "directory", default_value = ".")]
    pub directory: PathBuf,

    /// 解压线程数（0 = 自动检测物理核数）
    #[arg(short = 'j', long = "threads", default_value_t = 0)]
    pub threads: usize,

    /// 内存池上限（MiB，默认 2048）
    #[arg(long = "memory-mib", default_value_t = 2048)]
    pub memory_mib: usize,

    /// 不恢复权限位
    #[arg(long = "no-permissions", action = ArgAction::SetTrue)]
    pub no_permissions: bool,

    /// 不恢复属主（非 root 时建议）
    #[arg(long = "no-ownership", action = ArgAction::SetTrue)]
    pub no_ownership: bool,

    /// 不恢复扩展属性
    #[arg(long = "no-xattrs", action = ArgAction::SetTrue)]
    pub no_xattrs: bool,

    /// 恢复 suid/sgid 位（默认关闭，安全考虑）
    #[arg(long = "preserve-suid", action = ArgAction::SetTrue)]
    pub preserve_suid: bool,

    /// 恢复 security.* / system.* 命名空间 xattr（通常需 root）
    #[arg(long = "include-system-xattrs", action = ArgAction::SetTrue)]
    pub include_system_xattrs: bool,

    /// 遇属主恢复失败时报错（默认仅警告）
    #[arg(long = "strict-ownership", action = ArgAction::SetTrue)]
    pub strict_ownership: bool,

    /// 不覆盖已有文件
    #[arg(long = "no-overwrite", action = ArgAction::SetTrue)]
    pub no_overwrite: bool,
}

#[derive(Debug, Parser)]
#[command(after_help = LIST_AFTER_HELP)]
pub struct ListArgs {
    /// 输入归档路径
    #[arg(short = 'f', long = "file", required = true)]
    pub file: PathBuf,
}

#[derive(Debug, Parser)]
#[command(after_help = VERIFY_AFTER_HELP)]
pub struct VerifyArgs {
    /// 输入归档路径
    #[arg(short = 'f', long = "file", required = true)]
    pub file: PathBuf,
}
