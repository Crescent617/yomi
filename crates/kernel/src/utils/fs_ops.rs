//! Daemon-side filesystem operations behind the `fs_*` RPC methods.
//!
//! 权限前提：认证客户端本就能经 shell 工具以 daemon 用户权限执行任意
//! 命令，任意路径的 fs RPC 不扩大实际权限包络——所以这里不做路径沙箱，
//! 只做结构化的读写、明确的错误分类，以及写路径上的乐观并发
//! （`expected_mtime_ms`：RPC 层没有 agent 的 `old_str` 内容锚点，
//! mtime 是跨客户端编辑的合理保护）。

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::utils::file_read::{mtime_ms_of, FileBytes};

/// 单发写上限（raw 字节，base64 编码前）。推导：传输帧上限 8 MiB，
/// base64 把体积放大 4/3，理论极限 6 MiB，再留 JSON 封套与消息头
/// 的余量取 4 MiB。更大的文件请走本地路径；分块写协议当前未实现。
pub const MAX_WRITE_BYTES: u64 = 4 * 1024 * 1024;
/// 目录列举条目上限，超出截断（`DirListing.truncated = true`）。
pub const MAX_LIST_ENTRIES: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Dir,
    File,
    Symlink,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirEntry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirListing {
    /// 规范化后的绝对路径（symlink 已解析）。
    pub path: String,
    pub parent: Option<String>,
    /// 远端路径分隔符——GUI 与 daemon 可能不同 OS，拼接靠它。
    pub sep: String,
    pub entries: Vec<DirEntry>,
    /// 达到 `MAX_LIST_ENTRIES` 即截断——截断发生在排序之前，留下的是
    /// 文件系统枚举序的任意子集，不保证目录优先。
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsStat {
    /// `false` 不是错误——前端 `exists()` 直接映射它。
    pub exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<EntryKind>,
    pub size: u64,
    pub mtime_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteOutcome {
    pub size: u64,
    pub mtime_ms: u64,
}

/// fs 操作的错误。`code()` 进 `RpcError.code`，在 wire 上保留类别；
/// 但注意两端 client 目前都把它压进 message 文本（remote 的
/// `RPC error [code]: …`、local 的 `[code] …` 前缀），按类编程处理
/// 需要客户端先透传结构化错误——在那之前 code 的价值是日志与排障。
/// Display 是人类可读的 message。
#[derive(Debug)]
pub enum FsError {
    NotFound(String),
    PermissionDenied(String),
    NotADirectory(String),
    IsDirectory(String),
    AlreadyExists(String),
    TooLarge { size: u64, max: u64 },
    MtimeConflict { expected: u64, actual: u64 },
    Other(String),
}

impl FsError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "fs_not_found",
            Self::PermissionDenied(_) => "fs_permission_denied",
            Self::NotADirectory(_) => "fs_not_a_directory",
            Self::IsDirectory(_) => "fs_is_directory",
            Self::AlreadyExists(_) => "fs_already_exists",
            Self::TooLarge { .. } => "fs_too_large",
            Self::MtimeConflict { .. } => "fs_mtime_conflict",
            Self::Other(_) => "fs_error",
        }
    }

    fn from_io(op: &str, path: &Path, e: &std::io::Error) -> Self {
        let msg = format!("{op} {}: {e}", path.display());
        match e.kind() {
            std::io::ErrorKind::NotFound => Self::NotFound(msg),
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied(msg),
            std::io::ErrorKind::AlreadyExists => Self::AlreadyExists(msg),
            _ => Self::Other(msg),
        }
    }
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(m)
            | Self::PermissionDenied(m)
            | Self::NotADirectory(m)
            | Self::IsDirectory(m)
            | Self::AlreadyExists(m)
            | Self::Other(m) => f.write_str(m),
            Self::TooLarge { size, max } => {
                write!(f, "file too large: {size} bytes (max {max})")
            }
            Self::MtimeConflict { expected, actual } => write!(
                f,
                "file changed since last read (expected mtime {expected}, actual {actual})"
            ),
        }
    }
}

type Result<T> = std::result::Result<T, FsError>;

/// `~` 展开；缺省/空路径为 daemon 的 home；相对路径按 daemon 当前目录
/// 绝对化。返回的路径不保证存在（存在性由各操作自己判定）。
fn absolutize(path: Option<&str>) -> Result<PathBuf> {
    let raw = path.map(str::trim).filter(|s| !s.is_empty());
    let expanded = crate::utils::path::expand_tilde(raw.unwrap_or("~"));
    if expanded.is_absolute() {
        Ok(expanded)
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&expanded))
            .map_err(|e| FsError::Other(format!("resolve {}: {e}", expanded.display())))
    }
}

/// 列目录：目录在前、名称不区分大小写排序；symlink 只标注不跟随
/// （跟随交给 stat，防目录环）。
pub async fn list_dir(path: Option<&str>) -> Result<DirListing> {
    let dir = absolutize(path)?;
    let canon = tokio::fs::canonicalize(&dir)
        .await
        .map_err(|e| FsError::from_io("list", &dir, &e))?;
    let meta = tokio::fs::metadata(&canon)
        .await
        .map_err(|e| FsError::from_io("list", &canon, &e))?;
    if !meta.is_dir() {
        return Err(FsError::NotADirectory(format!(
            "not a directory: {}",
            canon.display()
        )));
    }

    let mut entries = Vec::new();
    let mut truncated = false;
    let mut rd = tokio::fs::read_dir(&canon)
        .await
        .map_err(|e| FsError::from_io("list", &canon, &e))?;
    while let Some(ent) = rd
        .next_entry()
        .await
        .map_err(|e| FsError::from_io("list", &canon, &e))?
    {
        if entries.len() >= MAX_LIST_ENTRIES {
            truncated = true;
            break;
        }
        let ft = ent
            .file_type()
            .await
            .map_err(|e| FsError::from_io("stat", &ent.path(), &e))?;
        let kind = if ft.is_symlink() {
            EntryKind::Symlink
        } else if ft.is_dir() {
            EntryKind::Dir
        } else {
            EntryKind::File
        };
        let m = ent.metadata().await.ok();
        entries.push(DirEntry {
            name: ent.file_name().to_string_lossy().into_owned(),
            kind,
            size: m.as_ref().map_or(0, std::fs::Metadata::len),
            mtime_ms: m.as_ref().map_or(0, mtime_ms_of),
        });
    }
    let rank = |k: EntryKind| match k {
        EntryKind::Dir => 0,
        EntryKind::Symlink => 1,
        EntryKind::File => 2,
    };
    entries.sort_by(|a, b| {
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    Ok(DirListing {
        path: canon.display().to_string(),
        parent: canon.parent().map(|p| p.display().to_string()),
        sep: std::path::MAIN_SEPARATOR.to_string(),
        entries,
        truncated,
    })
}

/// Stat 一个路径（跟随 symlink）。不存在返回 `exists: false`，不是错误。
pub async fn stat(path: &str) -> Result<FsStat> {
    let p = absolutize(Some(path))?;
    match tokio::fs::metadata(&p).await {
        Ok(m) => Ok(FsStat {
            exists: true,
            kind: Some(if m.is_dir() {
                EntryKind::Dir
            } else {
                EntryKind::File
            }),
            size: m.len(),
            mtime_ms: mtime_ms_of(&m),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FsStat {
            exists: false,
            kind: None,
            size: 0,
            mtime_ms: 0,
        }),
        Err(e) => Err(FsError::from_io("stat", &p, &e)),
    }
}

/// 读任意 daemon 侧文件的字节区间（与 `ReadFile` 同一分块编码）。
pub async fn read_file(path: &str, offset: Option<u64>, limit: Option<u64>) -> Result<FileBytes> {
    let p = absolutize(Some(path))?;
    // read_path_range 的 io 错误不带分类；先 metadata 一次，把不存在 /
    // 权限不足 / 是目录归到与 stat、list 一致的错误码，客户端才能按类处理。
    let meta = tokio::fs::metadata(&p)
        .await
        .map_err(|e| FsError::from_io("read", &p, &e))?;
    if meta.is_dir() {
        return Err(FsError::IsDirectory(format!(
            "is a directory: {}",
            p.display()
        )));
    }
    match crate::utils::file_read::read_path_range(&p, offset, limit).await {
        Ok(bytes) => Ok(bytes),
        Err(e) => Err(match tokio::fs::metadata(&p).await {
            // TOCTOU：预检与 open 之间文件消失/权限收紧——按当前状态
            // 归类（read_path_range 的 KernelError 已丢失 io kind）。
            Err(meta_err) => FsError::from_io("read", &p, &meta_err),
            Ok(_) => FsError::Other(e.to_string()),
        }),
    }
}

/// 整文件写入（单发上限 [`MAX_WRITE_BYTES`]）。`expected_mtime_ms` 给定
/// 时做乐观并发校验；与工具的 edit/write 共用 per-path 锁，校验与写入
/// 之间不容插入。锁 key 是路径字符串、不做 canonicalize——同一文件的
/// 两种拼写（symlink、`..`）互不互斥；这不是安全边界，只是竞争减震。
pub async fn write_file(
    path: &str,
    data_base64: &str,
    create_dirs: bool,
    expected_mtime_ms: Option<u64>,
) -> Result<WriteOutcome> {
    use base64::Engine as _;

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_base64)
        .map_err(|e| FsError::Other(format!("invalid base64: {e}")))?;
    if bytes.len() as u64 > MAX_WRITE_BYTES {
        return Err(FsError::TooLarge {
            size: bytes.len() as u64,
            max: MAX_WRITE_BYTES,
        });
    }
    let p = absolutize(Some(path))?;
    let _guard = crate::utils::g_lock::g_lock_timeout(
        p.to_string_lossy(),
        crate::utils::g_lock::DEFAULT_LOCK_TIMEOUT,
    )
    .await
    .map_err(|e| FsError::Other(format!("lock {}: {e}", p.display())))?;

    // 一次 metadata 同时供 mtime 乐观校验与目录预检：目标是目录报
    // fs_is_directory（与 read_file 一致的错误分类），不落 Other。
    let existing = match tokio::fs::metadata(&p).await {
        Ok(m) => Some(m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(FsError::from_io("stat", &p, &e)),
    };
    if let Some(expected) = expected_mtime_ms {
        let actual = existing.as_ref().map_or(0, mtime_ms_of);
        if actual != expected {
            return Err(FsError::MtimeConflict { expected, actual });
        }
    }
    if existing.as_ref().is_some_and(|m| m.is_dir()) {
        return Err(FsError::IsDirectory(format!(
            "is a directory: {}",
            p.display()
        )));
    }
    if create_dirs {
        if let Some(parent) = p.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| FsError::from_io("mkdir", parent, &e))?;
        }
    }
    // symlink 保持写穿（rename 会替换链接本体而非其目标，brew 管理的
    // 配置多是 symlink）；普通路径走同目录临时文件 + rename 的原子写，
    // 写中途崩溃不留半截目标文件。per-path 锁内同目标串行，临时名
    // 不互踩。
    let through_symlink = tokio::fs::symlink_metadata(&p)
        .await
        .is_ok_and(|m| m.file_type().is_symlink());
    if through_symlink {
        tokio::fs::write(&p, &bytes)
            .await
            .map_err(|e| FsError::from_io("write", &p, &e))?;
    } else {
        let tmp = p.with_file_name(format!(
            "{}.yomi-tmp",
            p.file_name()
                .ok_or_else(|| FsError::Other(format!("no file name in {}", p.display())))?
                .to_string_lossy()
        ));
        tokio::fs::write(&tmp, &bytes)
            .await
            .map_err(|e| FsError::from_io("write", &tmp, &e))?;
        if let Err(e) = tokio::fs::rename(&tmp, &p).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(FsError::from_io("write", &p, &e));
        }
    }
    let m = tokio::fs::metadata(&p)
        .await
        .map_err(|e| FsError::from_io("stat", &p, &e))?;
    Ok(WriteOutcome {
        size: bytes.len() as u64,
        mtime_ms: mtime_ms_of(&m),
    })
}

/// 建目录（`recursive` 同 `mkdir -p`）。返回规范化后的路径。
pub async fn create_dir(path: &str, recursive: bool) -> Result<String> {
    let p = absolutize(Some(path))?;
    if recursive {
        tokio::fs::create_dir_all(&p)
            .await
            .map_err(|e| FsError::from_io("mkdir", &p, &e))?;
    } else {
        tokio::fs::create_dir(&p)
            .await
            .map_err(|e| FsError::from_io("mkdir", &p, &e))?;
    }
    let canon = tokio::fs::canonicalize(&p)
        .await
        .map_err(|e| FsError::from_io("stat", &p, &e))?;
    Ok(canon.display().to_string())
}

#[cfg(test)]
#[path = "fs_ops_test.rs"]
mod tests;
