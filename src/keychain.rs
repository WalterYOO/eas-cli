//! 凭据存取（DESIGN.md §5.3）。
//!
//! 读取顺序：`EAS_PASSWORD` 环境变量优先，否则使用平台凭据库：
//! - macOS：原生 Security framework 通用密码项（service `eas-cli`、account 邮箱），
//!   直接以 UTF-8 字节读写，密码不进 argv、不依赖终端或外部 `security` CLI；
//!   已存在条目更新内容（等同 `-U` 语义），支持任意长度 UTF-8 与换行；
//! - Windows：Credential Manager 通用凭据（TargetName `eas-cli:<email>`，UTF-16LE blob）。
//!
//! 密码只保存在系统凭据库/环境变量中；本模块的错误信息不包含密码。

use std::env;
#[cfg(target_os = "macos")]
use std::ffi::{c_void, CString};
#[cfg(all(target_os = "macos", test))]
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::ptr;

use crate::error::{Error, Result};

pub const KEYCHAIN_SERVICE: &str = "eas-cli";
pub const PASSWORD_ENV: &str = "EAS_PASSWORD";

/// 面向用户的凭据库名称（用于错误/提示文案）。
#[cfg(not(windows))]
pub const CREDENTIAL_STORE_NAME: &str = "Keychain";
#[cfg(windows)]
pub const CREDENTIAL_STORE_NAME: &str = "Windows Credential Manager";

/// Windows Credential Manager 中通用凭据的目标名：`eas-cli:<email>`。
#[cfg(any(windows, test))]
fn credential_target_name(account: &str) -> String {
    format!("{KEYCHAIN_SERVICE}:{account}")
}

/// password → Windows Credential Manager blob（UTF-16LE，无结尾 NUL）。
#[cfg(any(windows, test))]
fn encode_credential_blob(password: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(password.len() * 2);
    for unit in password.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Windows Credential Manager blob（UTF-16LE）→ password；非法 UTF-16 返回 `None`。
#[cfg(any(windows, test))]
fn decode_credential_blob(bytes: &[u8]) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    String::from_utf16(&units).ok()
}

/// Windows `CredReadW` 错误码分类：`ERROR_NOT_FOUND` → NotFound，其余携带错误码。
#[cfg(any(windows, test))]
fn classify_windows_credential_error(code: u32) -> KeychainReadOutcome {
    const ERROR_NOT_FOUND_CODE: u32 = 1168;
    if code == ERROR_NOT_FOUND_CODE {
        KeychainReadOutcome::NotFound
    } else {
        KeychainReadOutcome::Failed(Some(code as i32))
    }
}

/// 密码来源（用于诊断/测试）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordSource {
    Env,
    Keychain,
}

/// 凭据库读取结果的纯分类，便于单测而不触碰真实 Keychain。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeychainReadOutcome {
    /// 读取成功且非空。
    Found(String),
    /// 条目存在但密码为空。
    Empty,
    /// 凭据库中没有该条目。
    NotFound,
    /// 读取失败；携带 OSStatus/系统错误码（无法获得状态时为 `None`）。
    Failed(Option<i32>),
}

/// Keychain 后端抽象：macOS 生产实现调用原生 Security framework；测试用内存假实现。
pub trait KeychainBackend {
    fn read_password(&self, account: &str) -> KeychainReadOutcome;
    fn write_password(&self, account: &str, password: &str) -> Result<()>;
}

/// 解析环境变量值：仅非空值覆盖 Keychain；未设置或空串视为未提供。
pub fn env_password(env_value: Option<&str>) -> Option<&str> {
    env_value.filter(|value| !value.is_empty())
}

/// 纯函数：把 Keychain 读取结果映射为密码或清晰的认证错误。
pub fn classify_keychain_read(outcome: KeychainReadOutcome, account: &str) -> Result<String> {
    match outcome {
        KeychainReadOutcome::Found(password) => Ok(password),
        KeychainReadOutcome::Empty => Err(Error::Auth(format!(
            "stored {CREDENTIAL_STORE_NAME} password for {account} is empty; run `eas-cli login`"
        ))),
        KeychainReadOutcome::NotFound => Err(Error::Auth(format!(
            "no password stored for {account} in {CREDENTIAL_STORE_NAME}; run `eas-cli login` or set {PASSWORD_ENV} \
             (note: {PASSWORD_ENV} is insecure for daily use)"
        ))),
        KeychainReadOutcome::Failed(Some(code)) => {
            Err(Error::Auth(failed_lookup_message(account, Some(code))))
        }
        KeychainReadOutcome::Failed(None) => Err(Error::Auth(failed_lookup_message(account, None))),
    }
}

#[cfg(not(windows))]
fn failed_lookup_message(account: &str, code: Option<i32>) -> String {
    match code {
        Some(code) => format!("Keychain lookup failed for {account} (OSStatus {code})"),
        None => format!("Keychain lookup failed for {account} (Keychain API returned no status)"),
    }
}

#[cfg(windows)]
fn failed_lookup_message(account: &str, code: Option<i32>) -> String {
    match code {
        Some(code) => format!(
            "{CREDENTIAL_STORE_NAME} lookup failed for {account} (Windows error {code})"
        ),
        None => format!(
            "{CREDENTIAL_STORE_NAME} lookup failed for {account} (credential data could not be read)"
        ),
    }
}

/// 用给定的环境变量值与后端解析密码（可单测）。
pub fn resolve_password_with(
    env_value: Option<&str>,
    backend: &dyn KeychainBackend,
    account: &str,
) -> Result<(PasswordSource, String)> {
    if let Some(password) = env_password(env_value) {
        return Ok((PasswordSource::Env, password.to_string()));
    }
    let outcome = backend.read_password(account);
    let password = classify_keychain_read(outcome, account)?;
    Ok((PasswordSource::Keychain, password))
}

#[cfg(windows)]
fn default_backend() -> WindowsCredential {
    WindowsCredential
}

#[cfg(not(windows))]
fn default_backend() -> MacKeychain {
    MacKeychain::default()
}

/// 读取当前账号密码：`EAS_PASSWORD` 优先，否则平台凭据库。
pub fn resolve_password(account: &str) -> Result<(PasswordSource, String)> {
    let env_value = env::var(PASSWORD_ENV).ok();
    resolve_password_with(env_value.as_deref(), &default_backend(), account)
}

/// 把密码写入平台凭据库（`login` 使用）。
pub fn store_password(account: &str, password: &str) -> Result<()> {
    default_backend().write_password(account, password)
}

#[cfg(target_os = "macos")]
mod mac_security {
    use std::ffi::{c_char, c_void};

    pub type OSStatus = i32;
    pub type SecKeychainRef = *mut c_void;
    pub type SecKeychainItemRef = *mut c_void;

    pub const ERR_SEC_SUCCESS: OSStatus = 0;
    pub const ERR_SEC_ITEM_NOT_FOUND: OSStatus = -25300;
    pub const ERR_SEC_DUPLICATE_ITEM: OSStatus = -25299;

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        pub fn SecKeychainAddGenericPassword(
            keychain: SecKeychainRef,
            service_name_length: u32,
            service_name: *const c_char,
            account_name_length: u32,
            account_name: *const c_char,
            password_length: u32,
            password_data: *const c_void,
            item_ref: *mut SecKeychainItemRef,
        ) -> OSStatus;
        pub fn SecKeychainFindGenericPassword(
            keychain: SecKeychainRef,
            service_name_length: u32,
            service_name: *const c_char,
            account_name_length: u32,
            account_name: *const c_char,
            password_length: *mut u32,
            password_data: *mut *mut c_void,
            item_ref: *mut SecKeychainItemRef,
        ) -> OSStatus;
        pub fn SecKeychainItemModifyContent(
            item_ref: SecKeychainItemRef,
            attr_list: *const c_void,
            length: u32,
            data: *const c_void,
        ) -> OSStatus;
        pub fn SecKeychainItemFreeContent(attr_list: *mut c_void, data: *mut c_void) -> OSStatus;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFRelease(cf: *const c_void);
    }

    #[cfg(test)]
    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        pub fn SecKeychainOpen(path: *const c_char, keychain: *mut SecKeychainRef) -> OSStatus;
    }
}

#[cfg(target_os = "macos")]
struct KeychainGuard {
    raw: mac_security::SecKeychainRef,
    owned: bool,
}

#[cfg(target_os = "macos")]
impl Drop for KeychainGuard {
    fn drop(&mut self) {
        if self.owned && !self.raw.is_null() {
            unsafe {
                mac_security::CFRelease(self.raw as *const c_void);
            }
        }
    }
}

#[cfg(target_os = "macos")]
struct ItemGuard {
    raw: mac_security::SecKeychainItemRef,
}

#[cfg(target_os = "macos")]
impl ItemGuard {
    fn new(raw: mac_security::SecKeychainItemRef) -> Self {
        Self { raw }
    }
}

#[cfg(target_os = "macos")]
impl Drop for ItemGuard {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                mac_security::CFRelease(self.raw as *const c_void);
            }
        }
    }
}

#[cfg(target_os = "macos")]
struct KeychainOpenFailure {
    status: Option<i32>,
    message: String,
}

#[cfg(target_os = "macos")]
impl KeychainOpenFailure {
    #[cfg(test)]
    fn new(status: Option<i32>, context: &str) -> Self {
        let message = match status {
            Some(code) => format!("{context} (OSStatus {code})"),
            None => context.to_string(),
        };
        Self { status, message }
    }
}

/// 原生 macOS Security framework Keychain 后端。
///
/// 生产实例不持有任何路径字段，始终使用系统默认 Keychain；测试构建通过私有
/// `keychain_path` 显式打开临时 Keychain 文件，不触碰用户默认/登录 Keychain。
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Default)]
pub struct MacKeychain {
    #[cfg(test)]
    keychain_path: Option<PathBuf>,
}

#[cfg(all(target_os = "macos", test))]
impl MacKeychain {
    fn with_keychain_path(path: PathBuf) -> Self {
        Self {
            keychain_path: Some(path),
        }
    }
}

#[cfg(target_os = "macos")]
impl MacKeychain {
    fn keychain_guard(&self) -> std::result::Result<KeychainGuard, KeychainOpenFailure> {
        #[cfg(test)]
        if let Some(path) = &self.keychain_path {
            let path_text = path.to_str().ok_or_else(|| {
                KeychainOpenFailure::new(None, "temporary Keychain path is not valid UTF-8")
            })?;
            let c_path = CString::new(path_text).map_err(|_| {
                KeychainOpenFailure::new(None, "temporary Keychain path contains NUL")
            })?;
            let mut raw: mac_security::SecKeychainRef = ptr::null_mut();
            let status = unsafe { mac_security::SecKeychainOpen(c_path.as_ptr(), &mut raw) };
            if status != mac_security::ERR_SEC_SUCCESS || raw.is_null() {
                return Err(KeychainOpenFailure::new(
                    Some(status),
                    "failed to open temporary Keychain",
                ));
            }
            return Ok(KeychainGuard { raw, owned: true });
        }
        Ok(KeychainGuard {
            raw: ptr::null_mut(),
            owned: false,
        })
    }

    fn write_status_error(status: i32) -> Error {
        Error::Config(format!(
            "failed to store password in Keychain (OSStatus {status}); check Keychain access and try again"
        ))
    }

    /// 查找已有条目并返回 (item_ref, 密码字节)；item_ref 需要调用方用 [`ItemGuard`] 释放。
    fn find_item(
        &self,
        keychain: mac_security::SecKeychainRef,
        service: &CString,
        service_len: u32,
        account: &CString,
        account_len: u32,
    ) -> Result<Option<mac_security::SecKeychainItemRef>, i32> {
        let mut password_len: u32 = 0;
        let mut password_data: *mut c_void = ptr::null_mut();
        let mut item_ref: mac_security::SecKeychainItemRef = ptr::null_mut();
        let status = unsafe {
            mac_security::SecKeychainFindGenericPassword(
                keychain,
                service_len,
                service.as_ptr(),
                account_len,
                account.as_ptr(),
                &mut password_len,
                &mut password_data,
                &mut item_ref,
            )
        };
        if !password_data.is_null() {
            unsafe {
                mac_security::SecKeychainItemFreeContent(ptr::null_mut(), password_data);
            }
        }
        if status == mac_security::ERR_SEC_SUCCESS {
            Ok(Some(item_ref))
        } else if status == mac_security::ERR_SEC_ITEM_NOT_FOUND {
            Ok(None)
        } else {
            Err(status)
        }
    }
}

#[cfg(target_os = "macos")]
impl KeychainBackend for MacKeychain {
    fn read_password(&self, account: &str) -> KeychainReadOutcome {
        let guard = match self.keychain_guard() {
            Ok(guard) => guard,
            Err(failure) => return KeychainReadOutcome::Failed(failure.status),
        };
        let service = match CString::new(KEYCHAIN_SERVICE) {
            Ok(value) => value,
            Err(_) => return KeychainReadOutcome::Failed(None),
        };
        let account_c = match CString::new(account) {
            Ok(value) => value,
            Err(_) => return KeychainReadOutcome::Failed(None),
        };
        let (Ok(service_len), Ok(account_len)) = (
            u32::try_from(KEYCHAIN_SERVICE.len()),
            u32::try_from(account.len()),
        ) else {
            return KeychainReadOutcome::Failed(None);
        };
        let mut password_len: u32 = 0;
        let mut password_data: *mut c_void = ptr::null_mut();
        let mut item_ref: mac_security::SecKeychainItemRef = ptr::null_mut();
        let status = unsafe {
            mac_security::SecKeychainFindGenericPassword(
                guard.raw,
                service_len,
                service.as_ptr(),
                account_len,
                account_c.as_ptr(),
                &mut password_len,
                &mut password_data,
                &mut item_ref,
            )
        };
        let _item = ItemGuard::new(item_ref);
        if status == mac_security::ERR_SEC_ITEM_NOT_FOUND {
            return KeychainReadOutcome::NotFound;
        }
        if status != mac_security::ERR_SEC_SUCCESS {
            return KeychainReadOutcome::Failed(Some(status));
        }
        let bytes = if password_len == 0 {
            Vec::new()
        } else if password_data.is_null() {
            return KeychainReadOutcome::Failed(None);
        } else {
            unsafe {
                std::slice::from_raw_parts(password_data.cast::<u8>(), password_len as usize)
                    .to_vec()
            }
        };
        if !password_data.is_null() {
            unsafe {
                mac_security::SecKeychainItemFreeContent(ptr::null_mut(), password_data);
            }
        }
        if bytes.is_empty() {
            return KeychainReadOutcome::Empty;
        }
        match String::from_utf8(bytes) {
            Ok(value) => KeychainReadOutcome::Found(value),
            Err(_) => KeychainReadOutcome::Failed(None),
        }
    }

    fn write_password(&self, account: &str, password: &str) -> Result<()> {
        let guard = self.keychain_guard().map_err(|failure| {
            Error::Config(format!(
                "failed to open Keychain for storing password: {}",
                failure.message
            ))
        })?;
        let service = CString::new(KEYCHAIN_SERVICE)
            .map_err(|_| Error::Config("Keychain service name contains NUL".to_string()))?;
        let account_c = CString::new(account)
            .map_err(|_| Error::Config("Keychain account name contains NUL".to_string()))?;
        let service_len = u32::try_from(KEYCHAIN_SERVICE.len())
            .map_err(|_| Error::Config("Keychain service name is too long".to_string()))?;
        let account_len = u32::try_from(account.len())
            .map_err(|_| Error::Config("Keychain account name is too long".to_string()))?;
        let password_bytes = password.as_bytes();
        let password_len = u32::try_from(password_bytes.len())
            .map_err(|_| Error::Config("password is too long to store in Keychain".to_string()))?;

        if let Some(item_ref) = self
            .find_item(guard.raw, &service, service_len, &account_c, account_len)
            .map_err(Self::write_status_error)?
        {
            let _item = ItemGuard::new(item_ref);
            if item_ref.is_null() {
                return Err(Error::Config(
                    "failed to update Keychain item: item handle unavailable".to_string(),
                ));
            }
            let status = unsafe {
                mac_security::SecKeychainItemModifyContent(
                    item_ref,
                    ptr::null(),
                    password_len,
                    password_bytes.as_ptr().cast::<c_void>(),
                )
            };
            if status != mac_security::ERR_SEC_SUCCESS {
                return Err(Self::write_status_error(status));
            }
            return Ok(());
        }

        let mut new_item: mac_security::SecKeychainItemRef = ptr::null_mut();
        let status = unsafe {
            mac_security::SecKeychainAddGenericPassword(
                guard.raw,
                service_len,
                service.as_ptr(),
                account_len,
                account_c.as_ptr(),
                password_len,
                password_bytes.as_ptr().cast::<c_void>(),
                &mut new_item,
            )
        };
        let _new_item = ItemGuard::new(new_item);
        if status == mac_security::ERR_SEC_SUCCESS {
            return Ok(());
        }
        if status != mac_security::ERR_SEC_DUPLICATE_ITEM {
            return Err(Self::write_status_error(status));
        }
        // 并发写入竞争：另一写入在 find 与 add 之间创建了条目，重新查找并更新。
        let Some(item_ref) = self
            .find_item(guard.raw, &service, service_len, &account_c, account_len)
            .map_err(Self::write_status_error)?
        else {
            return Err(Self::write_status_error(status));
        };
        let _item = ItemGuard::new(item_ref);
        if item_ref.is_null() {
            return Err(Error::Config(
                "failed to update Keychain item: item handle unavailable".to_string(),
            ));
        }
        let modify_status = unsafe {
            mac_security::SecKeychainItemModifyContent(
                item_ref,
                ptr::null(),
                password_len,
                password_bytes.as_ptr().cast::<c_void>(),
            )
        };
        if modify_status != mac_security::ERR_SEC_SUCCESS {
            return Err(Self::write_status_error(modify_status));
        }
        Ok(())
    }
}

/// 非 macOS 的 Unix 构建保留可编译的占位后端（不提供 Keychain 存取）。
#[cfg(all(not(windows), not(target_os = "macos")))]
#[derive(Debug, Clone, Copy, Default)]
pub struct MacKeychain;

#[cfg(all(not(windows), not(target_os = "macos")))]
impl KeychainBackend for MacKeychain {
    fn read_password(&self, _account: &str) -> KeychainReadOutcome {
        KeychainReadOutcome::Failed(None)
    }

    fn write_password(&self, _account: &str, _password: &str) -> Result<()> {
        Err(Error::Config(
            "Keychain backend is only available on macOS; set EAS_PASSWORD or use Windows Credential Manager"
                .to_string(),
        ))
    }
}

/// Windows Credential Manager 后端（`CredReadW` / `CredWriteW`，当前用户）。
#[cfg(windows)]
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowsCredential;

#[cfg(windows)]
fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
impl KeychainBackend for WindowsCredential {
    fn read_password(&self, account: &str) -> KeychainReadOutcome {
        use windows_sys::Win32::Foundation::GetLastError;
        use windows_sys::Win32::Security::Credentials::{
            CredFree, CredReadW, CREDENTIALW, CRED_TYPE_GENERIC,
        };

        let target = credential_target_name(account);
        let target_wide = wide_null(&target);
        let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
        let ok = unsafe { CredReadW(target_wide.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) };
        if ok == 0 {
            return classify_windows_credential_error(unsafe { GetLastError() });
        }
        if credential.is_null() {
            return KeychainReadOutcome::Failed(None);
        }
        let outcome = unsafe {
            let entry = &*credential;
            let bytes = if entry.CredentialBlob.is_null() || entry.CredentialBlobSize == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(entry.CredentialBlob, entry.CredentialBlobSize as usize)
                    .to_vec()
            };
            CredFree(credential.cast());
            match decode_credential_blob(&bytes) {
                Some(password) if password.is_empty() => KeychainReadOutcome::Empty,
                Some(password) => KeychainReadOutcome::Found(password),
                None => KeychainReadOutcome::Failed(None),
            }
        };
        outcome
    }

    fn write_password(&self, account: &str, password: &str) -> Result<()> {
        use windows_sys::Win32::Foundation::{GetLastError, FILETIME};
        use windows_sys::Win32::Security::Credentials::{
            CredWriteW, CREDENTIALW, CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE,
            CRED_TYPE_GENERIC,
        };

        let mut blob = encode_credential_blob(password);
        if blob.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
            return Err(Error::Config(format!(
                "password is too long to store in {CREDENTIAL_STORE_NAME} (max {} bytes)",
                CRED_MAX_CREDENTIAL_BLOB_SIZE
            )));
        }
        let target = credential_target_name(account);
        let mut target_wide = wide_null(&target);
        let mut user_wide = wide_null(account);
        let credential = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: target_wide.as_mut_ptr(),
            Comment: std::ptr::null_mut(),
            LastWritten: FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            },
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: std::ptr::null_mut(),
            UserName: user_wide.as_mut_ptr(),
        };
        let ok = unsafe { CredWriteW(&credential, 0) };
        if ok == 0 {
            let code = unsafe { GetLastError() };
            return Err(Error::Config(format!(
                "failed to store password in {CREDENTIAL_STORE_NAME} (Windows error {code}); \
                 check Credential Manager access and try again"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const FAKE_EMAIL: &str = "alice@example.com";
    const FAKE_SECRET: &str = "fake-secret-value";

    struct FakeKeychain {
        outcome: KeychainReadOutcome,
        write_error: Option<String>,
        reads: RefCell<usize>,
        writes: RefCell<Vec<(String, String)>>,
    }

    impl FakeKeychain {
        fn with_read(outcome: KeychainReadOutcome) -> Self {
            Self {
                outcome,
                write_error: None,
                reads: RefCell::new(0),
                writes: RefCell::new(Vec::new()),
            }
        }
    }

    impl KeychainBackend for FakeKeychain {
        fn read_password(&self, _account: &str) -> KeychainReadOutcome {
            *self.reads.borrow_mut() += 1;
            self.outcome.clone()
        }

        fn write_password(&self, account: &str, password: &str) -> Result<()> {
            self.writes
                .borrow_mut()
                .push((account.to_string(), password.to_string()));
            match &self.write_error {
                Some(message) => Err(Error::Config(message.clone())),
                None => Ok(()),
            }
        }
    }

    #[test]
    fn windows_credential_helpers_encode_name_and_utf16_blob() {
        assert_eq!(
            credential_target_name("alice@example.com"),
            "eas-cli:alice@example.com"
        );
        let sample_text = "p@ss 密码";
        let blob = encode_credential_blob(sample_text);
        assert_eq!(blob.len(), sample_text.encode_utf16().count() * 2);
        assert_eq!(decode_credential_blob(&blob).as_deref(), Some(sample_text));
        assert_eq!(decode_credential_blob(&blob[..blob.len() - 1]), None);
        assert_eq!(decode_credential_blob(&[0x00, 0xD8]), None); // unpaired surrogate
        assert_eq!(
            classify_windows_credential_error(1168),
            KeychainReadOutcome::NotFound
        );
        assert_eq!(
            classify_windows_credential_error(5),
            KeychainReadOutcome::Failed(Some(5))
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_credential_manager_roundtrip_when_enabled() {
        if env::var_os("EAS_TEST_WINDOWS_CREDENTIALS").is_none() {
            eprintln!(
                "skipping: set EAS_TEST_WINDOWS_CREDENTIALS=1 to exercise Credential Manager"
            );
            return;
        }
        use windows_sys::Win32::Security::Credentials::{CredDeleteW, CRED_TYPE_GENERIC};

        let account = "eas-cli-selftest@example.com";
        let target_wide = wide_null(&credential_target_name(account));
        let delete = || unsafe { CredDeleteW(target_wide.as_ptr(), CRED_TYPE_GENERIC, 0) };
        let _ = delete();
        let backend = WindowsCredential;
        match backend.read_password("eas-cli-selftest-missing@example.com") {
            KeychainReadOutcome::NotFound => {}
            KeychainReadOutcome::Failed(Some(1312)) => {
                eprintln!(
                    "skipping: current logon session has no Credential Manager access (1312)"
                );
                return;
            }
            other => panic!("unexpected missing-credential read outcome: {other:?}"),
        }
        match backend.write_password(account, FAKE_SECRET) {
            Ok(()) => {}
            Err(Error::Config(message)) if message.contains("Windows error 1312") => {
                eprintln!(
                    "skipping write: current logon session has no Credential Manager access (1312)"
                );
                return;
            }
            Err(err) => panic!("write credential failed: {err}"),
        }
        assert_eq!(
            backend.read_password(account),
            KeychainReadOutcome::Found(FAKE_SECRET.to_string())
        );
        let _ = delete();
        assert_eq!(
            backend.read_password(account),
            KeychainReadOutcome::NotFound,
            "test credential should be removed after test"
        );
    }

    #[test]
    fn env_override_skips_keychain() {
        let fake = FakeKeychain::with_read(KeychainReadOutcome::NotFound);
        let (source, password) =
            resolve_password_with(Some("env-secret"), &fake, FAKE_EMAIL).unwrap();
        assert_eq!(source, PasswordSource::Env);
        assert_eq!(password, "env-secret");
        assert_eq!(*fake.reads.borrow(), 0);
    }

    #[test]
    fn empty_env_falls_back_to_keychain() {
        let fake = FakeKeychain::with_read(KeychainReadOutcome::Found(FAKE_SECRET.to_string()));
        let (source, password) = resolve_password_with(Some(""), &fake, FAKE_EMAIL).unwrap();
        assert_eq!(source, PasswordSource::Keychain);
        assert_eq!(password, FAKE_SECRET);
        assert_eq!(*fake.reads.borrow(), 1);

        let (source, password) = resolve_password_with(None, &fake, FAKE_EMAIL).unwrap();
        assert_eq!(source, PasswordSource::Keychain);
        assert_eq!(password, FAKE_SECRET);
    }

    #[test]
    fn env_password_selection() {
        assert_eq!(env_password(Some("abc")), Some("abc"));
        assert_eq!(env_password(Some("")), None);
        assert_eq!(env_password(None), None);
    }

    #[test]
    fn keychain_errors_are_auth_errors_and_never_contain_secret() {
        let fake = FakeKeychain::with_read(KeychainReadOutcome::NotFound);
        let err = resolve_password_with(None, &fake, FAKE_EMAIL).unwrap_err();
        assert!(matches!(err, Error::Auth(_)));
        let message = err.to_string();
        assert!(message.contains(FAKE_EMAIL));
        assert!(message.contains("login"));
        assert!(!message.contains(FAKE_SECRET));

        let fake = FakeKeychain::with_read(KeychainReadOutcome::Empty);
        let err = resolve_password_with(None, &fake, FAKE_EMAIL).unwrap_err();
        assert!(matches!(err, Error::Auth(_)));
        assert!(err.to_string().contains("empty"));

        let fake = FakeKeychain::with_read(KeychainReadOutcome::Failed(Some(9)));
        let err = resolve_password_with(None, &fake, FAKE_EMAIL).unwrap_err();
        assert!(matches!(err, Error::Auth(_)));
        assert!(err.to_string().contains("9"));
        assert!(!err.to_string().contains(FAKE_SECRET));

        let fake = FakeKeychain::with_read(KeychainReadOutcome::Failed(None));
        let err = resolve_password_with(None, &fake, FAKE_EMAIL).unwrap_err();
        assert!(matches!(err, Error::Auth(_)));
        assert!(!err.to_string().contains(FAKE_SECRET));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_keychain_native_roundtrip_long_unicode_and_isolation() {
        use std::fs;
        use std::process::{Command, Stdio};
        use std::time::{SystemTime, UNIX_EPOCH};

        struct TempDir {
            path: std::path::PathBuf,
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.path);
            }
        }

        let security_available = Command::new("security")
            .arg("-h")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok();
        if !security_available {
            eprintln!("skipping macOS native Keychain test: `security` CLI unavailable for temp keychain setup");
            return;
        }

        let security_text = |args: &[&str]| -> Option<String> {
            Command::new("security")
                .args(args)
                .stdin(Stdio::null())
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        };
        let default_before = security_text(&["default-keychain", "-d", "user"]);
        let list_before = security_text(&["list-keychains", "-d", "user"]);
        let (Some(default_before), Some(list_before)) = (default_before, list_before) else {
            eprintln!(
                "skipping macOS native Keychain test: cannot read default/search keychain isolation state"
            );
            return;
        };

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = TempDir {
            path: std::env::temp_dir().join(format!(
                "eas-cli-native-keychain-test-{}-{nanos}",
                std::process::id()
            )),
        };
        fs::create_dir_all(&temp_dir.path).unwrap();
        let keychain = temp_dir.path.join("isolated-test.keychain-db");
        let setup_pass = format!("temp-{}-{nanos}", std::process::id());
        let create_status = Command::new("security")
            .args(["create-keychain", "-p", &setup_pass])
            .arg(&keychain)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match create_status {
            Ok(status) if status.success() => {}
            Ok(status) => {
                eprintln!("skipping macOS native Keychain test: create-keychain failed ({status})");
                return;
            }
            Err(err) => {
                eprintln!(
                    "skipping macOS native Keychain test: cannot run create-keychain ({err})"
                );
                return;
            }
        }
        let unlock_status = Command::new("security")
            .args(["unlock-keychain", "-p", &setup_pass])
            .arg(&keychain)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match unlock_status {
            Ok(status) if status.success() => {}
            Ok(status) => {
                eprintln!("skipping macOS native Keychain test: unlock-keychain failed ({status})");
                return;
            }
            Err(err) => {
                eprintln!(
                    "skipping macOS native Keychain test: cannot run unlock-keychain ({err})"
                );
                return;
            }
        }

        // 写入前确认所有操作只使用临时目录内的显式 keychain，且默认/search list 不指向临时目录。
        let canonical_temp = fs::canonicalize(&temp_dir.path).unwrap();
        let canonical_keychain = fs::canonicalize(&keychain).unwrap();
        assert!(canonical_keychain.starts_with(&canonical_temp));
        let temp_text = temp_dir.path.to_string_lossy();
        assert!(
            !default_before.contains(&*temp_text),
            "default Keychain unexpectedly points into temp dir: {default_before}"
        );
        assert!(
            !list_before.contains(&*temp_text),
            "keychain search list unexpectedly contains temp dir: {list_before}"
        );
        // 写入前再次回查默认/search list：确认临时 keychain 创建后未改变全局 Keychain 配置。
        let default_pre_write = security_text(&["default-keychain", "-d", "user"]);
        let list_pre_write = security_text(&["list-keychains", "-d", "user"]);
        let (Some(default_pre_write), Some(list_pre_write)) = (default_pre_write, list_pre_write)
        else {
            eprintln!(
                "skipping macOS native Keychain test: cannot re-check keychain isolation before write"
            );
            return;
        };
        assert_eq!(default_pre_write, default_before);
        assert_eq!(list_pre_write, list_before);
        assert!(!default_pre_write.contains(&*temp_text));
        assert!(!list_pre_write.contains(&*temp_text));

        let backend = MacKeychain::with_keychain_path(keychain.clone());
        let account = format!("eas-cli-test-{}-{nanos}@example.com", std::process::id());
        assert_eq!(
            backend.read_password("missing-native-test@example.com"),
            KeychainReadOutcome::NotFound
        );

        let first_value = "p@ss 密码 🔐";
        backend
            .write_password(&account, first_value)
            .expect("write initial password to temp keychain");
        assert_eq!(
            backend.read_password(&account),
            KeychainReadOutcome::Found(first_value.to_string())
        );

        // 已存在条目更新（-U 语义）。
        let updated_value = "p@ss word 123";
        backend
            .write_password(&account, updated_value)
            .expect("update password in temp keychain");
        assert_eq!(
            backend.read_password(&account),
            KeychainReadOutcome::Found(updated_value.to_string())
        );

        // 长密码（4096 字节）与 Unicode 均按 UTF-8 原始字节保存/读回。
        let long_value = format!("密码🔐{}", "a".repeat(4096));
        backend
            .write_password(&account, &long_value)
            .expect("store long UTF-8 password");
        assert_eq!(
            backend.read_password(&account),
            KeychainReadOutcome::Found(long_value)
        );

        // 原生 API 不过行读取，换行密码应原样保存/读回。
        let multiline_value = "line1\nline2\r\n";
        backend
            .write_password(&account, multiline_value)
            .expect("store multiline password");
        assert_eq!(
            backend.read_password(&account),
            KeychainReadOutcome::Found(multiline_value.to_string())
        );

        drop(backend);
        assert_eq!(
            Some(default_before),
            security_text(&["default-keychain", "-d", "user"]),
            "default Keychain must remain unchanged"
        );
        assert_eq!(
            Some(list_before),
            security_text(&["list-keychains", "-d", "user"]),
            "keychain search list must remain unchanged"
        );
        let cleanup_path = temp_dir.path.clone();
        drop(temp_dir);
        assert!(
            !cleanup_path.exists(),
            "temporary keychain directory should be cleaned up"
        );
    }

    #[test]
    fn store_password_calls_backend_and_propagates_errors() {
        let fake = FakeKeychain::with_read(KeychainReadOutcome::NotFound);
        fake.write_password(FAKE_EMAIL, FAKE_SECRET).unwrap();
        assert_eq!(
            fake.writes.borrow().as_slice(),
            &[(FAKE_EMAIL.to_string(), FAKE_SECRET.to_string())]
        );

        let fake = FakeKeychain {
            write_error: Some("store failed".to_string()),
            ..FakeKeychain::with_read(KeychainReadOutcome::NotFound)
        };
        let err = fake.write_password(FAKE_EMAIL, FAKE_SECRET).unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        assert!(!err.to_string().contains(FAKE_SECRET));
    }
}
