//! 私密临时文件/目录权限（UNIX 0700/0600；Windows 当前用户受保护 DACL）。
//!
//! Windows 没有 POSIX mode；本模块创建目录/文件后显式设置受保护 DACL，
//! 仅允许当前用户、SYSTEM 与 Administrators 访问，避免继承宽松的共享父目录权限。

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
        fs::DirBuilder::new().create(dir)?;
        if let Err(err) = apply_private_acl(dir) {
            let _ = fs::remove_dir(dir);
            return Err(err);
        }
        Ok(())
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
    if let Err(err) = tighten_file_permissions(path) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err);
    }
    file.write_all(bytes).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to write temp file {}: {err}", path.display()),
        ))
    })?;
    file.flush()?;
    Ok(())
}

/// 收紧已存在文件权限：Unix 设为 0600；Windows 设置当前用户受保护 DACL。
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
        apply_private_acl(path).map_err(|err| {
            Error::Io(std::io::Error::new(
                err.kind(),
                format!("failed to set private ACL on {}: {err}", path.display()),
            ))
        })
    }
}

#[cfg(windows)]
fn apply_private_acl(path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::slice;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetSecurityDescriptorDacl, GetTokenInformation, TokenUser, ACL, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct TokenHandle(HANDLE);
    impl Drop for TokenHandle {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct SecurityDescriptor(*mut core::ffi::c_void);
    impl Drop for SecurityDescriptor {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = LocalFree(self.0 as _);
                }
            }
        }
    }

    unsafe {
        let mut token: HANDLE = 0;
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let token = TokenHandle(token);

        let mut size = 0u32;
        let _ = GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut size);
        if size == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let words = (size as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buffer = vec![0usize; words];
        let mut written = 0u32;
        if GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut written,
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let user = &*(buffer.as_ptr() as *const TOKEN_USER);
        let mut sid_text: *mut u16 = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid_text) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let sid_len = (0..).find(|index| *sid_text.add(*index) == 0).unwrap_or(0);
        let sid = String::from_utf16_lossy(slice::from_raw_parts(sid_text, sid_len));
        let _ = LocalFree(sid_text as _);

        let sddl = format!("D:P(A;;FA;;;{sid})(A;;FA;;;SY)(A;;FA;;;BA)");
        let sddl_wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let descriptor = SecurityDescriptor(descriptor);
        let mut present = 0;
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut defaulted = 0;
        if GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted) == 0
            || present == 0
            || dacl.is_null()
        {
            return Err(std::io::Error::last_os_error());
        }

        let path_wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let err = SetNamedSecurityInfoW(
            path_wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null_mut(),
        );
        if err != 0 {
            return Err(std::io::Error::from_raw_os_error(err as i32));
        }
    }
    Ok(())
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
