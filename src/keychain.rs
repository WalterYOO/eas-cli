//! 凭据存取（DESIGN.md §5.3）。
//!
//! 读取顺序：`EAS_PASSWORD` 环境变量优先，否则使用平台凭据库：
//! - macOS：Keychain 通用密码项（`security find-generic-password -s eas-cli -a <email> -w`）；
//! - Windows：Credential Manager 通用凭据（TargetName `eas-cli:<email>`，UTF-16LE blob）。
//!
//! 密码只保存在系统凭据库/环境变量中；本模块的错误信息不包含密码。

use std::env;
#[cfg(not(windows))]
use std::process::Command;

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

/// `security find-generic-password` 结果的纯分类，便于单测而不触碰真实 Keychain。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeychainReadOutcome {
    /// 读取成功且非空。
    Found(String),
    /// 条目存在但密码为空。
    Empty,
    /// Keychain 中没有该条目（`security` 退出码 44）。
    NotFound,
    /// 命令失败；携带进程退出码（无法启动进程时为 `None`）。
    Failed(Option<i32>),
}

/// Keychain 后端抽象：生产实现调用 macOS `security`；测试用内存假实现。
pub trait KeychainBackend {
    fn read_password(&self, account: &str) -> KeychainReadOutcome;
    fn write_password(&self, account: &str, password: &str) -> Result<()>;
}

/// 解析环境变量值：仅非空值覆盖 Keychain；未设置或空串视为未提供。
pub fn env_password(env_value: Option<&str>) -> Option<&str> {
    env_value.filter(|value| !value.is_empty())
}

/// 去掉行尾的一个换行（`\n` 或 `\r\n` / 尾随 `\r`），与 `main.rs` 的输入行处理语义一致。
///
/// 只去掉一个行结束符，其他空白（含密码中的空格与额外换行）原样保留。
#[cfg(any(not(windows), test))]
fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

/// 纯函数：把 `security find-generic-password` 的退出码与 stdout 分类。
///
/// stdout 只去掉末尾一个行结束符（密码本身可能含空格等字符，不做 trim）。
#[cfg(any(not(windows), test))]
pub fn interpret_keychain_read(exit_code: Option<i32>, stdout: &str) -> KeychainReadOutcome {
    match exit_code {
        Some(0) => {
            let password = strip_line_ending(stdout);
            if password.is_empty() {
                KeychainReadOutcome::Empty
            } else {
                KeychainReadOutcome::Found(password.to_string())
            }
        }
        // errSecItemNotFound
        Some(44) => KeychainReadOutcome::NotFound,
        other => KeychainReadOutcome::Failed(other),
    }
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
        Some(code) => {
            format!("Keychain lookup failed for {account} (`security` exited with code {code})")
        }
        None => {
            format!("Keychain lookup failed for {account} (`security` command could not be run)")
        }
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
    MacKeychain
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

/// macOS `security` CLI 后端。
#[cfg(not(windows))]
#[derive(Debug, Clone, Copy, Default)]
pub struct MacKeychain;

#[cfg(not(windows))]
impl KeychainBackend for MacKeychain {
    fn read_password(&self, account: &str) -> KeychainReadOutcome {
        let output = Command::new("security")
            .args([
                "find-generic-password",
                "-s",
                KEYCHAIN_SERVICE,
                "-a",
                account,
                "-w",
            ])
            .output();
        match output {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                interpret_keychain_read(output.status.code(), &stdout)
            }
            Err(_) => KeychainReadOutcome::Failed(None),
        }
    }

    fn write_password(&self, account: &str, password: &str) -> Result<()> {
        // 注意：`security add-generic-password -w` 只能通过 argv 传密码；
        // 这是唯一不可避免的一处，不 print、不写入错误信息。
        let output = Command::new("security")
            .args([
                "add-generic-password",
                "-U",
                "-s",
                KEYCHAIN_SERVICE,
                "-a",
                account,
                "-w",
                password,
            ])
            .output()
            .map_err(|err| {
                Error::Config(format!(
                    "failed to run `security` to store the password in Keychain: {err}"
                ))
            })?;
        if !output.status.success() {
            return Err(Error::Config(format!(
                "failed to store password in Keychain (`security` exited with code {:?}); \
                 check Keychain access and try again",
                output.status.code()
            )));
        }
        Ok(())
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
        let secret = "p@ss 密码";
        let blob = encode_credential_blob(secret);
        assert_eq!(blob.len(), secret.encode_utf16().count() * 2);
        assert_eq!(decode_credential_blob(&blob).as_deref(), Some(secret));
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
    fn interpret_keychain_output() {
        assert_eq!(
            interpret_keychain_read(Some(0), "fake-secret-value\n"),
            KeychainReadOutcome::Found("fake-secret-value".to_string())
        );
        // 仅去 CRLF，不 trim 其他空白。
        assert_eq!(
            interpret_keychain_read(Some(0), " pass with space \r\n"),
            KeychainReadOutcome::Found(" pass with space ".to_string())
        );
        // 只去掉一个行结束符：多尾换行保留多余的换行。
        assert_eq!(
            interpret_keychain_read(Some(0), "secret\n\n"),
            KeychainReadOutcome::Found("secret\n".to_string())
        );
        assert_eq!(
            interpret_keychain_read(Some(0), "secret\r\n\r\n"),
            KeychainReadOutcome::Found("secret\r\n".to_string())
        );
        // 单独的尾部 CR（无 LF）也会被去掉，与 strip_line_ending 一致。
        assert_eq!(
            interpret_keychain_read(Some(0), "secret\r"),
            KeychainReadOutcome::Found("secret".to_string())
        );
        assert_eq!(
            interpret_keychain_read(Some(0), "\r\n"),
            KeychainReadOutcome::Empty
        );
        assert_eq!(
            interpret_keychain_read(Some(0), "\n"),
            KeychainReadOutcome::Empty
        );
        assert_eq!(
            interpret_keychain_read(Some(0), ""),
            KeychainReadOutcome::Empty
        );
        assert_eq!(
            interpret_keychain_read(Some(44), ""),
            KeychainReadOutcome::NotFound
        );
        assert_eq!(
            interpret_keychain_read(Some(1), "ignored"),
            KeychainReadOutcome::Failed(Some(1))
        );
        assert_eq!(
            interpret_keychain_read(None, ""),
            KeychainReadOutcome::Failed(None)
        );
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
