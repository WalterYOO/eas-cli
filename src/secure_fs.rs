//! 私密临时文件/目录权限（UNIX 0700/0600；Windows 依赖当前用户 ACL）。
//!
//! Windows 的 `%TEMP%` 与用户配置目录默认只允许当前用户及管理员访问，没有 POSIX mode；
//! 本模块在 Windows 上退化为普通创建/写入，同时保持调用方接口跨平台一致。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// 创建仅当前用户可访问的目录（已存在时返回错误，语义同 `DirBuilder::create`）。
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new().mode(0o700).create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::DirBuilder::new().create(dir)
    }
}

/// 新建私密文件并写入全部内容（`create_new`，不覆盖已有文件）。
pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to create temp file {}: {err}", path.display()),
        ))
    })?;
    file.write_all(bytes).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to write temp file {}: {err}", path.display()),
        ))
    })?;
    file.flush()?;
    tighten_file_permissions(path)?;
    Ok(())
}

/// 收紧已存在文件权限：Unix 设为 0600；Windows 无操作。
pub fn tighten_file_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|err| {
            Error::Io(std::io::Error::new(
                err.kind(),
                format!("failed to tighten permissions on {}: {err}", path.display()),
            ))
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// 在系统临时目录下创建唯一私有临时目录（自动寻找未占用名字）。
pub fn create_private_temp_dir(prefix: &str) -> Result<PathBuf> {
    let parent = std::env::temp_dir();
    for _ in 0..32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let random: String = {
            use std::collections::hash_map::RandomState;
            use std::hash::{BuildHasher, Hasher};
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_u128(nanos);
            hasher.write_u32(std::process::id());
            format!("{:08x}", hasher.finish() as u32)
        };
        let dir = parent.join(format!(
            "eas-cli-{prefix}-{}-{nanos}-{random}",
            std::process::id()
        ));
        match create_private_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(Error::Io(std::io::Error::new(
                    err.kind(),
                    format!(
                        "failed to create temporary directory in {}: {err}",
                        parent.display()
                    ),
                )))
            }
        }
    }
    Err(Error::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to create a unique temporary directory",
    )))
}

/// 原子替换目标文件：Unix `rename` 覆盖；Windows `MoveFileExW` 带 `REPLACE_EXISTING`。
pub fn replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let mut source_wide: Vec<u16> = source.as_os_str().encode_wide().collect();
        source_wide.push(0);
        let mut destination_wide: Vec<u16> = destination.as_os_str().encode_wide().collect();
        destination_wide.push(0);
        let result = unsafe {
            MoveFileExW(
                source_wide.as_ptr(),
                destination_wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if result == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(not(windows))]
    {
        fs::rename(source, destination)
    }
}
