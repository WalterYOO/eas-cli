//! 私密临时文件/目录权限（UNIX 0700/0600；Windows 当前用户受保护 DACL）。
//!
//! Windows 没有 POSIX mode；本模块在创建目录/文件时通过 `SECURITY_ATTRIBUTES`
//! 直接应用仅当前用户、SYSTEM 与 Administrators 的受保护 DACL，并在句柄上再次
//! 收紧，避免继承宽松的共享父目录权限或在创建后按路径修改产生 TOCTOU。

use std::fs;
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
    #[cfg(windows)]
    {
        create_private_dir_windows(dir)
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::DirBuilder::new().create(dir)
    }
}

/// 新建私密文件并写入全部内容（`create_new`，不覆盖已有文件）。
///
/// 创建成功后若权限收紧、写入或 flush 失败，会删除本次刚创建的文件；
/// 若失败发生在 `create_new`（如目标已存在），不会删除预存在文件。
pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(windows)]
    {
        write_private_file_windows(path, bytes)
    }
    #[cfg(unix)]
    {
        write_private_file_unix_with(path, |file| {
            file.write_all(bytes)?;
            file.flush()
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        let mut file = options.open(path).map_err(|err| {
            Error::Io(std::io::Error::new(
                err.kind(),
                format!("failed to create temp file {}: {err}", path.display()),
            ))
        })?;
        file.write_all(bytes).map_err(|err| {
            let _ = fs::remove_file(path);
            Error::Io(std::io::Error::new(
                err.kind(),
                format!("failed to write temp file {}: {err}", path.display()),
            ))
        })?;
        if let Err(err) = file.flush() {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(err.into());
        }
        Ok(())
    }
}

#[cfg(unix)]
fn write_private_file_unix_with<F>(path: &Path, write: F) -> Result<()>
where
    F: FnOnce(&mut fs::File) -> std::io::Result<()>,
{
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut file = options.open(path).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to create temp file {}: {err}", path.display()),
        ))
    })?;
    let result = (|| -> Result<()> {
        tighten_file_permissions(path)?;
        write(&mut file).map_err(|err| {
            Error::Io(std::io::Error::new(
                err.kind(),
                format!("failed to write temp file {}: {err}", path.display()),
            ))
        })?;
        Ok(())
    })();
    if let Err(err) = result {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}

/// 收紧已存在文件权限：Unix 设为 0600；Windows 通过句柄设置当前用户受保护 DACL。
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
    #[cfg(windows)]
    {
        apply_private_acl(path).map_err(|err| {
            Error::Io(std::io::Error::new(
                err.kind(),
                format!("failed to set private ACL on {}: {err}", path.display()),
            ))
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

/// 校验并收紧已存在目录为私有权限（Unix 0700；Windows 通过目录句柄设置私密 DACL）。
///
/// - Unix：以 `O_NOFOLLOW | O_DIRECTORY` 打开目录句柄（不跟随 symlink），校验为目录后
///   在句柄上 `fchmod(0700)` 并复核模式；打开/收紧失败返回错误，调用方应拒绝使用。
/// - Windows：以 `FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS` 打开句柄，
///   拒绝 symlink/junction/reparse point/非目录，再在同一句柄上设置私有 DACL。
pub fn tighten_dir_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        tighten_dir_permissions_unix(path)
    }
    #[cfg(windows)]
    {
        tighten_dir_permissions_windows(path).map_err(|err| {
            Error::Io(std::io::Error::new(
                err.kind(),
                format!(
                    "failed to tighten permissions on directory {}: {err}",
                    path.display()
                ),
            ))
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos_acl {
    //! macOS 扩展 ACL（NFSv4 风格，`chmod +a` 添加）不受 `fchmod` 影响，必须通过 ACL API 清除。

    use std::ffi::c_void;
    use std::os::fd::RawFd;

    type AclT = *mut c_void;

    const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;

    extern "C" {
        fn acl_get_fd_np(fd: libc::c_int, acl_type: libc::c_int) -> AclT;
        fn acl_set_fd_np(fd: libc::c_int, acl: AclT, acl_type: libc::c_int) -> libc::c_int;
        fn acl_init(count: libc::c_int) -> AclT;
        fn acl_free(obj: *mut c_void) -> libc::c_int;
    }

    /// 检测 fd 上是否存在 macOS 扩展 ACL（任意 ACE）；`acl_get_fd_np` 以 `NULL`/`ENOENT` 表示无 ACL。
    pub(super) fn extended_acl_present(fd: RawFd) -> std::io::Result<bool> {
        // SAFETY: fd 由调用方持有且有效；返回的 acl_t 由 acl_free 释放。
        let acl = unsafe { acl_get_fd_np(fd, ACL_TYPE_EXTENDED) };
        if acl.is_null() {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOENT) {
                return Ok(false);
            }
            return Err(err);
        }
        // SAFETY: acl 非空，来自 acl_get_fd_np，只释放一次。
        unsafe {
            acl_free(acl);
        }
        Ok(true)
    }

    /// 清除 fd 上的全部扩展 ACL 并复核：失败或仍有 ACE 时返回错误，由调用方拒绝使用目录。
    pub(super) fn clear_extended_acl(fd: RawFd) -> std::io::Result<()> {
        if !extended_acl_present(fd)? {
            return Ok(());
        }
        // SAFETY: acl_init(0) 返回新分配的空 ACL，随后释放。
        let empty = unsafe { acl_init(0) };
        if empty.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: fd 有效，empty 是有效空 ACL；macOS 以设置空 ACL 删除扩展 ACL 条目。
        let rc = unsafe { acl_set_fd_np(fd, empty, ACL_TYPE_EXTENDED) };
        let set_err = std::io::Error::last_os_error();
        // SAFETY: empty 来自 acl_init，只释放一次。
        unsafe {
            acl_free(empty);
        }
        if rc != 0 {
            return Err(set_err);
        }
        if extended_acl_present(fd)? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "extended ACL entries remain after clearing",
            ));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn tighten_dir_permissions_unix(path: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("directory path contains NUL byte: {}", path.display()),
        ))
    })?;
    let raw_fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to open export directory without following links {}: {err}",
                path.display()
            ),
        )));
    }
    // SAFETY: open 返回的是本次调用新创建的 fd，交由 OwnedFd 负责关闭。
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    tighten_dir_permissions_fd(fd.as_raw_fd(), path)
}

/// 在已打开的目录句柄上校验并收紧为私有权限（Unix 0700 + 清除扩展 ACL）。
#[cfg(unix)]
pub(crate) fn tighten_dir_permissions_fd(raw: std::os::fd::RawFd, path: &Path) -> Result<()> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd 有效，stat 指向已初始化的栈内存。
    if unsafe { libc::fstat(raw, &mut stat) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to inspect directory {}: {err}", path.display()),
        )));
    }
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(Error::Config(format!(
            "refusing to use export directory that is not a real directory: {}",
            path.display()
        )));
    }
    // SAFETY: fd 指向已校验的目录。
    if unsafe { libc::fchmod(raw, 0o700) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to tighten permissions on directory {}: {err}",
                path.display()
            ),
        )));
    }
    let mut verify: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd 有效，verify 指向已初始化的栈内存。
    if unsafe { libc::fstat(raw, &mut verify) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to verify directory {}: {err}", path.display()),
        )));
    }
    let mode = verify.st_mode & 0o777;
    if mode != 0o700 {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "failed to tighten permissions on directory {}: mode is {mode:o}, expected 700",
                path.display()
            ),
        )));
    }
    // macOS：fchmod 只改 POSIX mode，不清除扩展 ACL；显式清除并复核，失败则拒绝使用该目录。
    #[cfg(target_os = "macos")]
    {
        macos_acl::clear_extended_acl(raw).map_err(|err| {
            Error::Io(std::io::Error::new(
                err.kind(),
                format!(
                    "failed to clear extended ACL on directory {}: {err}",
                    path.display()
                ),
            ))
        })?;
    }
    Ok(())
}

/// 在已打开的文件句柄上校验为普通文件并收紧为 0600（清除 macOS 扩展 ACL）。
#[cfg(unix)]
pub(crate) fn tighten_file_permissions_fd(raw: std::os::fd::RawFd, path: &Path) -> Result<()> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd 有效，stat 指向已初始化的栈内存。
    if unsafe { libc::fstat(raw, &mut stat) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to inspect file {}: {err}", path.display()),
        )));
    }
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(Error::Config(format!(
            "refusing to use path that is not a regular file: {}",
            path.display()
        )));
    }
    // SAFETY: fd 指向已校验的普通文件。
    if unsafe { libc::fchmod(raw, 0o600) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to tighten permissions on {}: {err}", path.display()),
        )));
    }
    let mut verify: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd 有效，verify 指向已初始化的栈内存。
    if unsafe { libc::fstat(raw, &mut verify) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to verify permissions on {}: {err}", path.display()),
        )));
    }
    let mode = verify.st_mode & 0o777;
    if mode != 0o600 {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "failed to tighten permissions on {}: mode is {mode:o}, expected 600",
                path.display()
            ),
        )));
    }
    #[cfg(target_os = "macos")]
    {
        macos_acl::clear_extended_acl(raw).map_err(|err| {
            Error::Io(std::io::Error::new(
                err.kind(),
                format!("failed to clear extended ACL on {}: {err}", path.display()),
            ))
        })?;
    }
    Ok(())
}

#[cfg(windows)]
type ApplyAclFn = fn(
    windows_sys::Win32::Foundation::HANDLE,
    *const windows_sys::Win32::Security::ACL,
) -> std::io::Result<()>;

#[cfg(windows)]
fn tighten_dir_permissions_windows(path: &Path) -> std::io::Result<()> {
    tighten_dir_permissions_windows_with(path, apply_private_acl_handle)
}

/// 与 `tighten_dir_permissions_windows` 相同，但允许注入 DACL 应用实现以便测试失败拒绝路径。
#[cfg(windows)]
fn tighten_dir_permissions_windows_with(path: &Path, apply_acl: ApplyAclFn) -> std::io::Result<()> {
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DEVICE,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
    };

    let wide = wide_null(path);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            READ_CONTROL | WRITE_DAC,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let result = (|| -> std::io::Result<()> {
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let attributes = info.dwFileAttributes;
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || attributes & FILE_ATTRIBUTE_DEVICE != 0
            || attributes & FILE_ATTRIBUTE_DIRECTORY == 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to use export directory that is not a real directory \
                 (symlink, junction, reparse point, or non-directory)",
            ));
        }
        let descriptor = private_security_descriptor(true)?;
        let dacl = descriptor_dacl(&descriptor)?;
        apply_acl(handle, dacl)
    })();
    unsafe {
        let _ = CloseHandle(handle);
    }
    result
}

#[cfg(windows)]
fn wide_null(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
fn current_user_sid_string() -> std::io::Result<String> {
    use std::ptr;
    use std::slice;
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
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
        Ok(sid)
    }
}

#[cfg(windows)]
struct PrivateSecurityDescriptor(*mut core::ffi::c_void);

#[cfg(windows)]
impl Drop for PrivateSecurityDescriptor {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = windows_sys::Win32::Foundation::LocalFree(self.0 as _);
            }
        }
    }
}

#[cfg(windows)]
fn private_security_descriptor(is_dir: bool) -> std::io::Result<PrivateSecurityDescriptor> {
    use std::ptr;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::PSECURITY_DESCRIPTOR;

    let sid = current_user_sid_string()?;
    // 目录 ACE 必须带 (OI)(CI)，让子进程（如 OpenSSL）在目录内新建的文件继承私有权限。
    let flags = if is_dir { "OICI" } else { "" };
    let sddl = format!("D:P(A;{flags};FA;;;{sid})(A;{flags};FA;;;SY)(A;{flags};FA;;;BA)");
    let sddl_wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(PrivateSecurityDescriptor(descriptor))
}

#[cfg(windows)]
fn descriptor_dacl(
    descriptor: &PrivateSecurityDescriptor,
) -> std::io::Result<*const windows_sys::Win32::Security::ACL> {
    use std::ptr;
    use windows_sys::Win32::Security::{GetSecurityDescriptorDacl, ACL};

    let mut present = 0;
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut defaulted = 0;
    let ok =
        unsafe { GetSecurityDescriptorDacl(descriptor.0, &mut present, &mut dacl, &mut defaulted) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if present == 0 || dacl.is_null() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "private security descriptor has no DACL",
        ));
    }
    Ok(dacl)
}

#[cfg(windows)]
fn apply_private_acl_handle(
    handle: windows_sys::Win32::Foundation::HANDLE,
    dacl: *const windows_sys::Win32::Security::ACL,
) -> std::io::Result<()> {
    use std::ptr;
    use windows_sys::Win32::Security::Authorization::{SetSecurityInfo, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    };

    let err = unsafe {
        SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null(),
        )
    };
    if err != 0 {
        return Err(std::io::Error::from_raw_os_error(err as i32));
    }
    Ok(())
}

/// Windows 原始句柄包装：保证错误路径也关闭句柄，并支持转成 `File`。
#[cfg(windows)]
pub(crate) struct WindowsHandle {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl WindowsHandle {
    pub(crate) fn raw(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.handle
    }

    pub(crate) fn into_file(self) -> fs::File {
        use std::os::windows::io::FromRawHandle;
        let handle = self.handle;
        std::mem::forget(self);
        unsafe { fs::File::from_raw_handle(handle as *mut core::ffi::c_void) }
    }
}

#[cfg(windows)]
impl Drop for WindowsHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(windows)]
fn windows_handle_info(
    handle: windows_sys::Win32::Foundation::HANDLE,
    path: &Path,
) -> std::io::Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        let err = std::io::Error::last_os_error();
        return Err(std::io::Error::new(
            err.kind(),
            format!("failed to inspect handle for {}: {err}", path.display()),
        ));
    }
    Ok(info)
}

#[cfg(windows)]
fn reject_windows_non_disk_or_reparse(
    handle: windows_sys::Win32::Foundation::HANDLE,
    info: &windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION,
    path: &Path,
) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileType, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_TYPE_DISK,
    };
    let attributes = info.dwFileAttributes;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 || attributes & FILE_ATTRIBUTE_DEVICE != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "path {} is a symlink/junction/reparse point or device",
                path.display()
            ),
        ));
    }
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("path {} is not a disk file or directory", path.display()),
        ));
    }
    Ok(())
}

/// 以 `FILE_FLAG_OPEN_REPARSE_POINT` 打开对象（不跟随最终组件的 symlink/junction），
/// 并在同一句柄上立即拒绝 reparse point、device 与非磁盘对象。
#[cfg(windows)]
pub(crate) fn open_windows_object_nofollow(
    path: &Path,
    desired_access: u32,
    share_mode: u32,
    disposition: u32,
    backup_semantics: bool,
) -> std::io::Result<WindowsHandle> {
    use std::ptr;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let mut flags = FILE_FLAG_OPEN_REPARSE_POINT;
    if backup_semantics {
        flags |= FILE_FLAG_BACKUP_SEMANTICS;
    }
    let wide = wide_null(path);
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            desired_access,
            share_mode,
            ptr::null(),
            disposition,
            flags,
            0,
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let handle = WindowsHandle { handle: raw };
    let info = windows_handle_info(raw, path)?;
    reject_windows_non_disk_or_reparse(raw, &info, path)?;
    Ok(handle)
}

#[cfg(windows)]
pub(crate) fn validate_windows_directory_handle(
    handle: windows_sys::Win32::Foundation::HANDLE,
    path: &Path,
) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    let info = windows_handle_info(handle, path)?;
    reject_windows_non_disk_or_reparse(handle, &info, path)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("path {} exists but is not a directory", path.display()),
        ));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn validate_windows_regular_file_handle(
    handle: windows_sys::Win32::Foundation::HANDLE,
    path: &Path,
) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    let info = windows_handle_info(handle, path)?;
    reject_windows_non_disk_or_reparse(handle, &info, path)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("path {} is a directory, not a regular file", path.display()),
        ));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn validate_windows_zero_size_handle(
    handle: windows_sys::Win32::Foundation::HANDLE,
    path: &Path,
) -> std::io::Result<()> {
    let info = windows_handle_info(handle, path)?;
    let size = ((info.nFileSizeHigh as u64) << 32) | info.nFileSizeLow as u64;
    if size != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "preview lock file {} must be zero bytes (found {size} bytes)",
                path.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(windows)]
struct LocalAllocPtr(*mut core::ffi::c_void);

#[cfg(windows)]
impl Drop for LocalAllocPtr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = windows_sys::Win32::Foundation::LocalFree(self.0 as _);
            }
        }
    }
}

#[cfg(windows)]
fn security_descriptor_dacl_sddl(
    descriptor: windows_sys::Win32::Security::PSECURITY_DESCRIPTOR,
) -> std::io::Result<Vec<u16>> {
    use std::ptr;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
    let mut text: *mut u16 = ptr::null_mut();
    if unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let guard = LocalAllocPtr(text as _);
    let mut len = 0usize;
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    let result = unsafe { std::slice::from_raw_parts(text, len) }.to_vec();
    drop(guard);
    Ok(result)
}

#[cfg(windows)]
fn normalize_private_dacl_sddl(sddl: &[u16]) -> std::io::Result<String> {
    let text = String::from_utf16_lossy(sddl);
    // 通过受保护 DACL 收紧后，Windows 读取 SDDL 常带 `AI`（auto-inherited）标志；
    // 它只描述继承来源，不改变访问权限；仍要求 DACL 受保护（`P`）。
    if let Some(rest) = text.strip_prefix("D:PAI(") {
        return Ok(format!("D:P({rest}"));
    }
    if text.starts_with("D:P(") {
        return Ok(text);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "private DACL is not a protected DACL",
    ))
}

#[cfg(windows)]
pub(crate) fn verify_windows_private_acl_handle(
    handle: windows_sys::Win32::Foundation::HANDLE,
    is_dir: bool,
    path: &Path,
) -> std::io::Result<()> {
    use std::ptr;
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    let expected = private_security_descriptor(is_dir)?;
    let expected_sddl = security_descriptor_dacl_sddl(expected.0)?;
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    let err = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if err != 0 {
        return Err(std::io::Error::from_raw_os_error(err as i32));
    }
    let guard = LocalAllocPtr(descriptor as _);
    let actual_sddl = security_descriptor_dacl_sddl(descriptor)?;
    drop(guard);
    let expected_normalized = normalize_private_dacl_sddl(&expected_sddl)?;
    let actual_normalized = normalize_private_dacl_sddl(&actual_sddl)?;
    if actual_normalized != expected_normalized {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("private DACL verification failed for {}", path.display()),
        ));
    }
    Ok(())
}

/// 在同一句柄上应用并复核仅当前用户/SYSTEM/Administrators 的受保护 DACL。
#[cfg(windows)]
pub(crate) fn tighten_windows_handle_permissions(
    handle: windows_sys::Win32::Foundation::HANDLE,
    is_dir: bool,
    path: &Path,
) -> std::io::Result<()> {
    let descriptor = private_security_descriptor(is_dir)?;
    let dacl = descriptor_dacl(&descriptor)?;
    apply_private_acl_handle(handle, dacl)?;
    verify_windows_private_acl_handle(handle, is_dir, path)
}

/// 锁文件句柄的完整复核：普通零字节文件 + 私有 DACL。
#[cfg(windows)]
pub(crate) fn validate_windows_lock_file_handle(
    handle: windows_sys::Win32::Foundation::HANDLE,
    path: &Path,
) -> std::io::Result<()> {
    validate_windows_regular_file_handle(handle, path)?;
    validate_windows_zero_size_handle(handle, path)?;
    verify_windows_private_acl_handle(handle, false, path)
}

#[cfg(windows)]
fn create_private_dir_windows(dir: &Path) -> std::io::Result<()> {
    use std::ptr;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL,
        WRITE_DAC,
    };

    let descriptor = private_security_descriptor(true)?;
    let dacl = descriptor_dacl(&descriptor)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let wide = wide_null(dir);
    if unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) } == 0 {
        let err = std::io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(code)
                if code == ERROR_ALREADY_EXISTS as i32 || code == ERROR_FILE_EXISTS as i32
        ) {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, err));
        }
        return Err(err);
    }
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            READ_CONTROL | WRITE_DAC,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        let _ = fs::remove_dir(dir);
        return Err(err);
    }
    let result = apply_private_acl_handle(handle, dacl);
    unsafe {
        let _ = CloseHandle(handle);
    }
    if let Err(err) = result {
        let _ = fs::remove_dir(dir);
        return Err(err);
    }
    Ok(())
}

#[cfg(windows)]
fn write_private_file_windows(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, GENERIC_WRITE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, READ_CONTROL, WRITE_DAC,
    };

    let descriptor = private_security_descriptor(false).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to create temp file {}: {err}", path.display()),
        ))
    })?;
    let dacl = descriptor_dacl(&descriptor).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to create temp file {}: {err}", path.display()),
        ))
    })?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let wide = wide_null(path);
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE | READ_CONTROL | WRITE_DAC,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        let err = match err.raw_os_error() {
            Some(code)
                if code == ERROR_FILE_EXISTS as i32 || code == ERROR_ALREADY_EXISTS as i32 =>
            {
                std::io::Error::new(std::io::ErrorKind::AlreadyExists, err)
            }
            _ => err,
        };
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to create temp file {}: {err}", path.display()),
        )));
    }
    if let Err(err) = apply_private_acl_handle(handle, dacl) {
        unsafe {
            let _ = CloseHandle(handle);
        }
        let _ = fs::remove_file(path);
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to set private ACL on {}: {err}", path.display()),
        )));
    }
    let mut file = unsafe { fs::File::from_raw_handle(handle as *mut core::ffi::c_void) };
    if let Err(err) = file.write_all(bytes) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to write temp file {}: {err}", path.display()),
        )));
    }
    if let Err(err) = file.flush() {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err.into());
    }
    Ok(())
}

/// 句柄相对操作时只允许单个文件名组件，拒绝路径分隔符、NUL、`.`/`..` 与 ADS。
#[cfg(windows)]
fn windows_relative_name(name: &std::ffi::OsStr, display: &Path) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    let units: Vec<u16> = name.encode_wide().collect();
    if units.is_empty()
        || units.len() > 255
        || units.iter().any(|unit| {
            *unit == 0 || *unit == b'/' as u16 || *unit == b'\\' as u16 || *unit == b':' as u16
        })
        || units == [b'.' as u16]
        || units == [b'.' as u16, b'.' as u16]
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid relative child name for {}", display.display()),
        ));
    }
    Ok(units)
}

#[cfg(windows)]
fn ntstatus_to_io_error(status: i32) -> std::io::Error {
    let code = unsafe { windows_sys::Win32::Foundation::RtlNtStatusToDosError(status) };
    std::io::Error::from_raw_os_error(code as i32)
}

/// 以 `OBJECT_ATTRIBUTES.RootDirectory` 打开/创建单层相对子对象。
///
/// 相对根句柄由调用方全程持有且不共享 DELETE；最终组件总是带
/// `FILE_OPEN_REPARSE_POINT`，调用方必须随后在同一句柄上校验类型/reparse 标志。
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn nt_create_relative(
    parent: windows_sys::Win32::Foundation::HANDLE,
    name: &std::ffi::OsStr,
    display: &Path,
    desired_access: u32,
    share_mode: u32,
    disposition: u32,
    create_options: u32,
    file_attributes: u32,
    security_descriptor: *const core::ffi::c_void,
) -> std::io::Result<WindowsHandle> {
    use std::ptr;
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::NtCreateFile;
    use windows_sys::Win32::Foundation::UNICODE_STRING;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    let mut name_units = windows_relative_name(name, display)?;
    let name_bytes = name_units.len() * 2;
    let unicode = UNICODE_STRING {
        Length: name_bytes as u16,
        MaximumLength: name_bytes as u16,
        Buffer: name_units.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent,
        ObjectName: &unicode,
        Attributes: 0,
        SecurityDescriptor: security_descriptor,
        SecurityQualityOfService: ptr::null(),
    };
    let mut io_status: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let mut raw = 0;
    let status = unsafe {
        NtCreateFile(
            &mut raw,
            desired_access,
            &attributes,
            &mut io_status,
            ptr::null(),
            file_attributes,
            share_mode,
            disposition,
            create_options,
            ptr::null(),
            0,
        )
    };
    if status < 0 {
        let err = ntstatus_to_io_error(status);
        return Err(std::io::Error::new(
            err.kind(),
            format!("failed to open relative child {}: {err}", display.display()),
        ));
    }
    if raw == 0 || raw == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        return Err(std::io::Error::other(format!(
            "relative open of {} returned an invalid handle",
            display.display()
        )));
    }
    Ok(WindowsHandle { handle: raw })
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowsRelativeKind {
    Any,
    File,
    Directory,
}

/// 从已固定父目录句柄相对打开对象，最终组件不跟随 reparse point。
#[cfg(windows)]
pub(crate) fn open_windows_relative_nofollow(
    parent: windows_sys::Win32::Foundation::HANDLE,
    name: &std::ffi::OsStr,
    display: &Path,
    desired_access: u32,
    share_mode: u32,
    kind: WindowsRelativeKind,
) -> std::io::Result<WindowsHandle> {
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
        FILE_SYNCHRONOUS_IO_NONALERT,
    };

    let mut options = FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT;
    match kind {
        WindowsRelativeKind::Any => {}
        WindowsRelativeKind::File => options |= FILE_NON_DIRECTORY_FILE,
        WindowsRelativeKind::Directory => options |= FILE_DIRECTORY_FILE,
    }
    nt_create_relative(
        parent,
        name,
        display,
        desired_access,
        share_mode,
        FILE_OPEN,
        options,
        0,
        std::ptr::null(),
    )
}

/// 相对已固定父目录句柄创建私有子目录并返回其句柄。
///
/// 返回的句柄带 DELETE 权限且共享模式不含 DELETE，作为临时目录句柄全程持有：
/// 既可用于后续句柄相对写入/rename，也阻止其他句柄替换或重命名该目录。
#[cfg(windows)]
pub(crate) fn create_windows_private_relative_dir(
    parent: windows_sys::Win32::Foundation::HANDLE,
    name: &std::ffi::OsStr,
    display: &Path,
) -> std::io::Result<WindowsHandle> {
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_ATTRIBUTE_DIRECTORY,
        FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_TRAVERSE, READ_CONTROL, SYNCHRONIZE, WRITE_DAC,
    };

    let descriptor = private_security_descriptor(true)?;
    let desired_access = DELETE
        | FILE_LIST_DIRECTORY
        | FILE_ADD_FILE
        | FILE_ADD_SUBDIRECTORY
        | FILE_TRAVERSE
        | FILE_READ_ATTRIBUTES
        | READ_CONTROL
        | WRITE_DAC
        | SYNCHRONIZE;
    let handle = nt_create_relative(
        parent,
        name,
        display,
        desired_access,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        FILE_CREATE,
        FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        FILE_ATTRIBUTE_DIRECTORY,
        descriptor.0,
    )?;
    let result = (|| -> std::io::Result<()> {
        validate_windows_directory_handle(handle.raw(), display)?;
        tighten_windows_handle_permissions(handle.raw(), true, display)?;
        validate_windows_directory_handle(handle.raw(), display)
    })();
    if let Err(err) = result {
        let _ = mark_windows_handle_delete(handle.raw(), display);
        return Err(err);
    }
    Ok(handle)
}

/// 通过已固定父目录句柄新建私有文件，校验非 reparse/普通文件并在同一句柄写入。
#[cfg(windows)]
pub(crate) fn write_private_file_relative_windows(
    parent: windows_sys::Win32::Foundation::HANDLE,
    name: &std::ffi::OsStr,
    display: &Path,
    bytes: &[u8],
) -> Result<()> {
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_NON_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    };
    use windows_sys::Win32::Foundation::GENERIC_WRITE;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_NORMAL, FILE_READ_ATTRIBUTES, READ_CONTROL, SYNCHRONIZE, WRITE_DAC,
    };

    let descriptor = private_security_descriptor(false).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to create temp file {}: {err}", display.display()),
        ))
    })?;
    let dacl = descriptor_dacl(&descriptor).map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to create temp file {}: {err}", display.display()),
        ))
    })?;
    let handle = nt_create_relative(
        parent,
        name,
        display,
        GENERIC_WRITE | FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC | DELETE | SYNCHRONIZE,
        0,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        FILE_ATTRIBUTE_NORMAL,
        descriptor.0,
    )
    .map_err(|err| {
        Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to create temp file {}: {err}", display.display()),
        ))
    })?;
    let raw_handle = handle.raw();
    let mut file = handle.into_file();
    if let Err(err) = validate_windows_regular_file_handle(raw_handle, display) {
        let _ = mark_windows_handle_delete(raw_handle, display);
        drop(file);
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to verify temp file {}: {err}", display.display()),
        )));
    }
    if let Err(err) = apply_private_acl_handle(raw_handle, dacl) {
        let _ = mark_windows_handle_delete(raw_handle, display);
        drop(file);
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to set private ACL on {}: {err}", display.display()),
        )));
    }
    if let Err(err) = verify_windows_private_acl_handle(raw_handle, false, display) {
        let _ = mark_windows_handle_delete(raw_handle, display);
        drop(file);
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!(
                "failed to verify private ACL on {}: {err}",
                display.display()
            ),
        )));
    }
    if let Err(err) = file.write_all(bytes) {
        let _ = mark_windows_handle_delete(raw_handle, display);
        drop(file);
        return Err(Error::Io(std::io::Error::new(
            err.kind(),
            format!("failed to write temp file {}: {err}", display.display()),
        )));
    }
    if let Err(err) = file.flush() {
        let _ = mark_windows_handle_delete(raw_handle, display);
        drop(file);
        return Err(err.into());
    }
    Ok(())
}

/// 通过已固定父目录句柄读取普通子文件（拒绝 reparse/目录/设备，并限制最大字节数）。
#[cfg(windows)]
pub(crate) fn read_windows_relative_regular_file(
    parent: windows_sys::Win32::Foundation::HANDLE,
    name: &std::ffi::OsStr,
    display: &Path,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
        SYNCHRONIZE,
    };

    let handle = open_windows_relative_nofollow(
        parent,
        name,
        display,
        FILE_READ_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        WindowsRelativeKind::File,
    )?;
    validate_windows_regular_file_handle(handle.raw(), display)?;
    let info = windows_handle_info(handle.raw(), display)?;
    let size = ((info.nFileSizeHigh as u64) << 32) | info.nFileSizeLow as u64;
    if size > max_bytes as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "relative file {} exceeds {} bytes",
                display.display(),
                max_bytes
            ),
        ));
    }
    let mut file = handle.into_file();
    let mut bytes = Vec::with_capacity(size as usize);
    (&mut file)
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "relative file {} grew beyond {} bytes while reading",
                display.display(),
                max_bytes
            ),
        ));
    }
    Ok(bytes)
}

/// 枚举目录句柄下的直接子项名称（`FileIdBothDirectoryInfo`），不通过路径解析。
#[cfg(windows)]
fn enumerate_windows_directory_names(
    handle: windows_sys::Win32::Foundation::HANDLE,
    display: &Path,
) -> std::io::Result<Vec<std::ffi::OsString>> {
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdBothDirectoryInfo, GetFileInformationByHandleEx, FILE_ID_BOTH_DIR_INFO,
    };

    // 8 字节对齐，足够容纳单次返回的多个 FILE_ID_BOTH_DIR_INFO。
    let mut buffer = vec![0u64; 8192];
    let byte_len = buffer.len() * std::mem::size_of::<u64>();
    let mut names = Vec::new();
    let name_offset = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
    loop {
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileIdBothDirectoryInfo,
                buffer.as_mut_ptr().cast(),
                byte_len as u32,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                break;
            }
            return Err(std::io::Error::new(
                err.kind(),
                format!("failed to enumerate directory {}: {err}", display.display()),
            ));
        }
        let base = buffer.as_ptr() as *const u8;
        let mut offset = 0usize;
        loop {
            if offset
                .checked_add(name_offset)
                .is_none_or(|end| end > byte_len)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "directory enumeration returned a truncated entry for {}",
                        display.display()
                    ),
                ));
            }
            let info = unsafe { &*(base.add(offset) as *const FILE_ID_BOTH_DIR_INFO) };
            let name_bytes = info.FileNameLength as usize;
            if !name_bytes.is_multiple_of(2)
                || offset
                    .checked_add(name_offset)
                    .and_then(|start| start.checked_add(name_bytes))
                    .is_none_or(|end| end > byte_len)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "directory enumeration returned an invalid name length for {}",
                        display.display()
                    ),
                ));
            }
            let units = unsafe {
                std::slice::from_raw_parts(
                    base.add(offset + name_offset) as *const u16,
                    name_bytes / 2,
                )
            };
            let name = OsString::from_wide(units);
            if !name.is_empty() && name != OsStr::new(".") && name != OsStr::new("..") {
                names.push(name);
            }
            let next = info.NextEntryOffset as usize;
            if next == 0 {
                break;
            }
            if !next.is_multiple_of(8)
                || offset
                    .checked_add(next)
                    .is_none_or(|next_offset| next_offset >= byte_len)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "directory enumeration returned an invalid next offset for {}",
                        display.display()
                    ),
                ));
            }
            offset += next;
        }
    }
    Ok(names)
}

#[cfg(windows)]
pub(crate) fn list_windows_directory_names(
    handle: windows_sys::Win32::Foundation::HANDLE,
    display: &Path,
) -> std::io::Result<Vec<std::ffi::OsString>> {
    enumerate_windows_directory_names(handle, display)
}

/// 标记句柄对象在关闭时删除；优先 POSIX 语义，旧系统回退经典 FileDispositionInfo。
#[cfg(windows)]
fn mark_windows_handle_delete(
    handle: windows_sys::Win32::Foundation::HANDLE,
    display: &Path,
) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{
        ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfo, FileDispositionInfoEx, SetFileInformationByHandle,
        FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    };

    let info_ex = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    let ok = unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfoEx,
            (&info_ex as *const FILE_DISPOSITION_INFO_EX).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let ex_err = std::io::Error::last_os_error();
    if matches!(
        ex_err.raw_os_error(),
        Some(code)
            if code == ERROR_INVALID_PARAMETER as i32
                || code == ERROR_NOT_SUPPORTED as i32
                || code == ERROR_INVALID_FUNCTION as i32
    ) {
        let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
        let ok = unsafe {
            SetFileInformationByHandle(
                handle,
                FileDispositionInfo,
                (&info as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        return Err(std::io::Error::new(
            err.kind(),
            format!("failed to mark {} for deletion: {err}", display.display()),
        ));
    }
    Err(std::io::Error::new(
        ex_err.kind(),
        format!(
            "failed to mark {} for deletion: {ex_err}",
            display.display()
        ),
    ))
}

#[cfg(windows)]
fn reject_windows_non_disk(
    handle: windows_sys::Win32::Foundation::HANDLE,
    path: &Path,
) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_DISK};
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("path {} is not a disk file or directory", path.display()),
        ));
    }
    Ok(())
}

#[cfg(windows)]
const MAX_WINDOWS_DELETE_DEPTH: usize = 128;

/// 递归标记目录句柄下全部子项删除；不跟随 reparse point（链接本身按句柄删除）。
#[cfg(windows)]
fn delete_windows_directory_children(
    handle: windows_sys::Win32::Foundation::HANDLE,
    display: &Path,
    depth: usize,
) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_LIST_DIRECTORY,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, READ_CONTROL,
        SYNCHRONIZE,
    };

    if depth > MAX_WINDOWS_DELETE_DEPTH {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "directory tree {} exceeds cleanup depth limit {}",
                display.display(),
                MAX_WINDOWS_DELETE_DEPTH
            ),
        ));
    }
    for name in enumerate_windows_directory_names(handle, display)? {
        let child_display = display.join(&name);
        let child = match open_windows_relative_nofollow(
            handle,
            &name,
            &child_display,
            DELETE
                | FILE_LIST_DIRECTORY
                | FILE_TRAVERSE
                | FILE_READ_ATTRIBUTES
                | READ_CONTROL
                | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            WindowsRelativeKind::Any,
        ) {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let info = windows_handle_info(child.raw(), &child_display)?;
        reject_windows_non_disk(child.raw(), &child_display)?;
        let attributes = info.dwFileAttributes;
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && attributes & FILE_ATTRIBUTE_DIRECTORY != 0
        {
            delete_windows_directory_children(child.raw(), &child_display, depth + 1)?;
        }
        // reparse point 只标记链接对象本身，绝不递归进入其目标。
        mark_windows_handle_delete(child.raw(), &child_display)?;
        drop(child);
    }
    Ok(())
}

/// 通过已打开目录句柄删除整棵子树；调用方关闭句柄后根目录随之删除。
///
/// 全程只使用句柄枚举与相对打开，不按路径复查后再删除，因此不存在 reparse/junction
/// 交换窗口；根句柄必须已校验为非 reparse 的真实目录。
#[cfg(windows)]
pub(crate) fn delete_windows_tree_handle(
    handle: windows_sys::Win32::Foundation::HANDLE,
    display: &Path,
) -> std::io::Result<()> {
    validate_windows_directory_handle(handle, display)?;
    delete_windows_directory_children(handle, display, 0)?;
    mark_windows_handle_delete(handle, display)
}

#[cfg(windows)]
pub(crate) fn windows_handle_identity(
    handle: windows_sys::Win32::Foundation::HANDLE,
    display: &Path,
) -> std::io::Result<(u32, u64)> {
    let info = windows_handle_info(handle, display)?;
    Ok((
        info.dwVolumeSerialNumber,
        ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
    ))
}

/// 用 `NtSetInformationFile(FileRenameInformation)` 把已打开对象相对固定根目录重命名。
///
/// 仅以 `new_name` 作为相对目标名，`ReplaceIfExists = false`；不解析源或目标的裸路径。
/// 注：Win32 `SetFileInformationByHandle(FileRenameInfo)` 当前拒绝非空 `RootDirectory`
/// （返回 `ERROR_INVALID_PARAMETER`），因此使用原生接口保留相对根句柄语义。
#[cfg(windows)]
pub(crate) fn rename_windows_handle_relative(
    handle: windows_sys::Win32::Foundation::HANDLE,
    root_directory: windows_sys::Win32::Foundation::HANDLE,
    new_name: &std::ffi::OsStr,
    display: &Path,
) -> std::io::Result<()> {
    use windows_sys::Wdk::Storage::FileSystem::{
        NtSetInformationFile, RtlNtStatusToDosErrorNoTeb, FILE_RENAME_INFORMATION,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    let units = windows_relative_name(new_name, display)?;
    let name_bytes = units.len() * 2;
    let filename_offset = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
    // 末尾多留一个 WCHAR 的零终止空间；FileNameLength 不计入终止符。
    let total_bytes = filename_offset + name_bytes + 2;
    let mut buffer = vec![0u64; total_bytes.div_ceil(std::mem::size_of::<u64>())];
    let info = buffer.as_mut_ptr() as *mut FILE_RENAME_INFORMATION;
    unsafe {
        // Vec<u64> 初始为零，ReplaceIfExists（union 首字段）保持 false。
        (*info).RootDirectory = root_directory;
        (*info).FileNameLength = name_bytes as u32;
        let target = (buffer.as_mut_ptr() as *mut u8).add(filename_offset) as *mut u16;
        std::ptr::copy_nonoverlapping(units.as_ptr(), target, units.len());
    }
    let mut iostatus: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtSetInformationFile(
            handle,
            &mut iostatus,
            buffer.as_ptr().cast(),
            total_bytes as u32,
            // FileRenameInformation = 10 (FILE_INFORMATION_CLASS)
            10,
        )
    };
    if status < 0 {
        let dos = unsafe { RtlNtStatusToDosErrorNoTeb(status) };
        let err = std::io::Error::from_raw_os_error(dos as i32);
        return Err(std::io::Error::new(
            err.kind(),
            format!("failed to rename handle to {}: {err}", display.display()),
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn apply_private_acl(path: &Path) -> std::io::Result<()> {
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DEVICE,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
    };

    let wide = wide_null(path);
    let desired_access = READ_CONTROL | WRITE_DAC;
    let share_mode = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let mut handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            desired_access,
            share_mode,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                desired_access,
                share_mode,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                0,
            )
        };
    }
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(err);
    }
    let attributes = info.dwFileAttributes;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 || attributes & FILE_ATTRIBUTE_DEVICE != 0 {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to apply private ACL to a symlink, junction, reparse point, or device",
        ));
    }
    let is_dir = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    let descriptor = match private_security_descriptor(is_dir) {
        Ok(descriptor) => descriptor,
        Err(err) => {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(err);
        }
    };
    let dacl = match descriptor_dacl(&descriptor) {
        Ok(dacl) => dacl,
        Err(err) => {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(err);
        }
    };
    let result = apply_private_acl_handle(handle, dacl);
    unsafe {
        let _ = CloseHandle(handle);
    }
    result
}

/// 原子不覆盖发布：仅当目标不存在时把同目录源文件发布到目标。
///
/// - Unix：`link(2)` 原子创建目标硬链接（目标已存在返回 `AlreadyExists`），成功后删除源临时文件；
///   文件系统不支持硬链接时返回错误，由调用方保留已有目标并清理临时文件。
/// - Windows：`MoveFileExW` 不带 `REPLACE_EXISTING`（目标已存在返回 `AlreadyExists`）。
/// - 其它平台：返回 `Unsupported`。
///
/// 返回 `AlreadyExists` 时源文件保持不变（调用方可重选后缀后重试）；其它失败由调用方清理源文件。
pub fn publish_file_noreplace(source: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_source = CString::new(source.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "source path contains NUL byte",
            )
        })?;
        let c_dest = CString::new(destination.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "destination path contains NUL byte",
            )
        })?;
        let result = unsafe { libc::link(c_source.as_ptr(), c_dest.as_ptr()) };
        if result != 0 {
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error();
            if raw == Some(libc::EEXIST) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("destination already exists: {}", destination.display()),
                ));
            }
            let kind = if raw == Some(libc::EOPNOTSUPP) {
                std::io::ErrorKind::Unsupported
            } else {
                err.kind()
            };
            return Err(std::io::Error::new(
                kind,
                format!(
                    "failed to atomically publish {} to {} without overwrite: {err}",
                    source.display(),
                    destination.display()
                ),
            ));
        }
        // 发布已成功；源临时文件（仍是 0600 / 私有 ACL）由调用方或此处尽力清理。
        match fs::remove_file(source) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
        use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
        let source_wide = wide_null(source);
        let destination_wide = wide_null(destination);
        let result = unsafe {
            MoveFileExW(
                source_wide.as_ptr(),
                destination_wide.as_ptr(),
                MOVEFILE_WRITE_THROUGH,
            )
        };
        if result == 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(code)
                    if code == ERROR_FILE_EXISTS as i32 || code == ERROR_ALREADY_EXISTS as i32 =>
                {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("destination already exists: {}", destination.display()),
                    ))
                }
                _ => Err(std::io::Error::new(
                    err.kind(),
                    format!(
                        "failed to atomically publish {} to {} without overwrite: {err}",
                        source.display(),
                        destination.display()
                    ),
                )),
            };
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (source, destination);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "atomic no-overwrite publish is not supported on this platform",
        ))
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

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::ops::Deref;

    struct TempDirGuard(PathBuf);

    impl Deref for TempDirGuard {
        type Target = Path;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn ps_quote(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\'', "''"))
    }

    #[test]
    fn private_dir_and_file_have_protected_dacl_and_inheritable_dir_ace() {
        let dir = TempDirGuard(create_private_temp_dir("acl").expect("create private temp dir"));
        let private_file = dir.join("private.txt");
        write_private_file(&private_file, b"secret").expect("write private file");
        let child_file = dir.join("child.txt");
        fs::write(&child_file, b"child").expect("write child file");

        let script = format!(
            r#"
$ErrorActionPreference = 'Stop'
function Show-Acl($label, $path) {{
  $acl = Get-Acl -LiteralPath $path
  Write-Output ("$label|protected=" + $acl.AreAccessRulesProtected)
  foreach ($rule in $acl.Access) {{
    $sid = try {{ $rule.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value }} catch {{ $rule.IdentityReference.Value }}
    Write-Output ("$label|ace=" + $sid + "|" + $rule.FileSystemRights + "|" + $rule.InheritanceFlags + "|" + $rule.AccessControlType)
  }}
}}
Show-Acl 'dir' {dir}
Show-Acl 'child' {child}
Show-Acl 'private' {private}
"#,
            dir = ps_quote(&dir),
            child = ps_quote(&child_file),
            private = ps_quote(&private_file),
        );
        let output = std::process::Command::new("powershell")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &script,
            ])
            .output()
            .expect("run powershell");
        assert!(
            output.status.success(),
            "powershell failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        let sid = current_user_sid_string().expect("current user sid");
        assert!(text.contains("dir|protected=True"), "{text}");
        assert!(text.contains("private|protected=True"), "{text}");
        assert!(
            !text.contains("S-1-1-0"),
            "Everyone must not have access: {text}"
        );

        let dir_user = text
            .lines()
            .find(|line| line.starts_with(&format!("dir|ace={sid}|")))
            .unwrap_or_else(|| panic!("missing current user ACE on dir: {text}"));
        assert!(dir_user.contains("FullControl"), "{dir_user}");
        assert!(dir_user.contains("ContainerInherit"), "{dir_user}");
        assert!(dir_user.contains("ObjectInherit"), "{dir_user}");
        let child_user = text
            .lines()
            .find(|line| line.starts_with(&format!("child|ace={sid}|")))
            .unwrap_or_else(|| panic!("child did not inherit current user ACE: {text}"));
        assert!(child_user.contains("FullControl"), "{child_user}");
        let private_user = text
            .lines()
            .find(|line| line.starts_with(&format!("private|ace={sid}|")))
            .unwrap_or_else(|| panic!("missing current user ACE on private file: {text}"));
        assert!(private_user.contains("FullControl"), "{private_user}");
    }

    #[test]
    fn apply_private_acl_rejects_reparse_points() {
        let root =
            TempDirGuard(create_private_temp_dir("acl-reparse").expect("create private temp dir"));
        let real_dir = root.join("real-dir");
        fs::create_dir(&real_dir).expect("create target dir");
        let real_file = root.join("real-file.txt");
        fs::write(&real_file, b"data").expect("create target file");

        let junction = root.join("junction");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&real_dir)
            .status()
            .expect("spawn mklink /J");
        assert!(status.success(), "mklink /J failed: {status}");
        let err = apply_private_acl(&junction).expect_err("junction must be rejected");
        assert!(
            err.to_string().contains("reparse point"),
            "junction err={err}"
        );

        // 文件符号链接需要特权；若当前会话允许创建则一并验证，否则 junction 已覆盖 reparse 标志。
        let symlink = root.join("link-file.txt");
        if std::os::windows::fs::symlink_file(&real_file, &symlink).is_ok() {
            let err = apply_private_acl(&symlink).expect_err("symlink must be rejected");
            assert!(
                err.to_string().contains("reparse point"),
                "symlink err={err}"
            );
        }
    }

    #[test]
    fn tighten_dir_permissions_rejects_when_dacl_apply_fails() {
        let dir = TempDirGuard(create_private_temp_dir("acl-apply-fail").expect("create temp dir"));
        let err = tighten_dir_permissions_windows_with(&dir, |_handle, _dacl| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "simulated SetSecurityInfo failure",
            ))
        })
        .expect_err("DACL apply failure must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(
            err.to_string()
                .contains("simulated SetSecurityInfo failure"),
            "err={err}"
        );

        // 公开入口在目录不存在时同样返回错误（拒绝使用）。
        let missing = dir.join("missing-dir");
        let err = tighten_dir_permissions(&missing).expect_err("missing dir must fail");
        assert!(matches!(err, Error::Io(_)), "err={err}");
    }

    #[test]
    fn private_dacl_sddl_accepts_auto_inherited_protected_flag_only() {
        let expected: Vec<u16> = "D:P(A;OICI;FA;;;S-1-5-18)".encode_utf16().collect();
        let actual: Vec<u16> = "D:PAI(A;OICI;FA;;;S-1-5-18)".encode_utf16().collect();
        assert_eq!(
            normalize_private_dacl_sddl(&actual).expect("PAI normalized"),
            normalize_private_dacl_sddl(&expected).expect("P normalized")
        );
        let unprotected: Vec<u16> = "D:AI(A;OICI;FA;;;S-1-5-18)".encode_utf16().collect();
        assert!(normalize_private_dacl_sddl(&unprotected).is_err());
    }

    #[test]
    fn apply_private_acl_handle_fails_without_write_dac_access() {
        use std::ptr;
        use windows_sys::Win32::Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL,
        };

        let dir =
            TempDirGuard(create_private_temp_dir("acl-no-write-dac").expect("create temp dir"));
        let wide = wide_null(&dir);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                READ_CONTROL,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                0,
            )
        };
        assert!(handle != INVALID_HANDLE_VALUE, "open dir handle failed");
        let descriptor = private_security_descriptor(true).expect("private descriptor");
        let dacl = descriptor_dacl(&descriptor).expect("descriptor dacl");
        let result = apply_private_acl_handle(handle, dacl);
        unsafe {
            let _ = CloseHandle(handle);
        }
        let err = result.expect_err("handle without WRITE_DAC must fail");
        assert_eq!(
            err.raw_os_error(),
            Some(ERROR_ACCESS_DENIED as i32),
            "err={err}"
        );
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = create_private_temp_dir(tag).expect("create private temp dir");
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn write_private_file_creates_0600_and_refuses_overwrite_without_deleting_existing() {
        let dir = TempDir::new("write-private");
        let path = dir.0.join("secret.eml");
        write_private_file(&path, b"first").expect("write private file");
        let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(fs::read(&path).unwrap(), b"first");

        let err = write_private_file(&path, b"second").unwrap_err();
        match err {
            Error::Io(io) => assert_eq!(io.kind(), std::io::ErrorKind::AlreadyExists),
            other => panic!("unexpected error: {other}"),
        }
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert!(path.exists(), "pre-existing file must not be removed");
    }

    #[test]
    fn write_private_file_cleans_up_own_file_on_write_or_flush_failure() {
        let dir = TempDir::new("write-private-fail");
        let write_fail = dir.0.join("write-fail.eml");
        let err = write_private_file_unix_with(&write_fail, |_file| {
            Err(std::io::Error::other("simulated write failure"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"), "{err}");
        assert!(!write_fail.exists(), "failed temp file must be removed");

        let flush_fail = dir.0.join("flush-fail.eml");
        let err = write_private_file_unix_with(&flush_fail, |file| {
            file.write_all(b"partial")?;
            Err(std::io::Error::other("simulated flush failure"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("simulated flush failure"), "{err}");
        assert!(!flush_fail.exists(), "failed temp file must be removed");

        // create_new 失败（预存在文件）时闭包不执行，且不删除预存在文件。
        let preexisting = dir.0.join("preexisting.eml");
        fs::write(&preexisting, b"keep me").unwrap();
        let mut called = false;
        let err = write_private_file_unix_with(&preexisting, |_file| {
            called = true;
            Ok(())
        })
        .unwrap_err();
        assert!(!called);
        assert!(matches!(err, Error::Io(ref io) if io.kind() == std::io::ErrorKind::AlreadyExists));
        assert_eq!(fs::read(&preexisting).unwrap(), b"keep me");
    }

    #[test]
    fn publish_file_noreplace_links_then_rejects_existing_destination() {
        let dir = TempDir::new("publish-noreplace");
        let source = dir.0.join("source.tmp");
        write_private_file(&source, b"payload").expect("write source");
        let destination = dir.0.join("target.eml");
        publish_file_noreplace(&source, &destination).expect("publish");
        assert_eq!(fs::read(&destination).unwrap(), b"payload");
        assert!(
            !source.exists(),
            "source temp file is removed after publish"
        );
        let mode = fs::symlink_metadata(&destination)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let second_source = dir.0.join("second.tmp");
        write_private_file(&second_source, b"other").expect("write second source");
        let err = publish_file_noreplace(&second_source, &destination).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&destination).unwrap(), b"payload");
        assert!(
            second_source.exists(),
            "failed publish leaves source for caller cleanup"
        );
        assert_eq!(fs::read(&second_source).unwrap(), b"other");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn tighten_dir_permissions_clears_macos_extended_acl() {
        use std::os::fd::AsRawFd;

        let dir = TempDir::new("macos-ext-acl");
        let target = dir.0.join("with-acl");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow list,search,readattr"])
            .arg(&target)
            .status()
            .expect("run /bin/chmod +a");
        assert!(status.success(), "/bin/chmod +a failed");

        let has_extended_acl = |path: &Path| -> bool {
            let file = fs::File::open(path).unwrap();
            macos_acl::extended_acl_present(file.as_raw_fd()).unwrap()
        };
        assert!(
            has_extended_acl(&target),
            "precondition: chmod +a must add an extended ACL"
        );

        tighten_dir_permissions(&target).expect("tighten directory with extended ACL");

        let mode = fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(
            !has_extended_acl(&target),
            "extended ACL must be cleared by tighten_dir_permissions"
        );

        // 已无扩展 ACL 时重复收紧仍应成功。
        tighten_dir_permissions(&target).expect("tighten directory without extended ACL");
    }
}
