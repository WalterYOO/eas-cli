//! 凭据存取（DESIGN.md §5.3）。
//!
//! 读取顺序：`EAS_PASSWORD` 环境变量优先，否则 macOS Keychain 通用密码项
//! （`security find-generic-password -s eas-cli -a <email> -w`）。
//! 直接调用 `security` CLI，不引入 `keyring` crate。
//!
//! 密码只保存在 Keychain/环境变量中；本模块的错误信息不包含密码。

use std::env;
use std::process::Command;

use crate::error::{Error, Result};

pub const KEYCHAIN_SERVICE: &str = "eas-cli";
pub const PASSWORD_ENV: &str = "EAS_PASSWORD";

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
fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

/// 纯函数：把 `security find-generic-password` 的退出码与 stdout 分类。
///
/// stdout 只去掉末尾一个行结束符（密码本身可能含空格等字符，不做 trim）。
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
            "stored Keychain password for {account} is empty; run `eas-cli login`"
        ))),
        KeychainReadOutcome::NotFound => Err(Error::Auth(format!(
            "no password stored for {account} in Keychain; run `eas-cli login` or set {PASSWORD_ENV} \
             (note: {PASSWORD_ENV} is insecure for daily use)"
        ))),
        KeychainReadOutcome::Failed(Some(code)) => Err(Error::Auth(format!(
            "Keychain lookup failed for {account} (`security` exited with code {code})"
        ))),
        KeychainReadOutcome::Failed(None) => Err(Error::Auth(format!(
            "Keychain lookup failed for {account} (`security` command could not be run)"
        ))),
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

/// 读取当前账号密码：`EAS_PASSWORD` 优先，否则 Keychain。
pub fn resolve_password(account: &str) -> Result<(PasswordSource, String)> {
    let env_value = env::var(PASSWORD_ENV).ok();
    resolve_password_with(env_value.as_deref(), &MacKeychain, account)
}

/// 把密码写入 Keychain（`login` 使用）。
pub fn store_password(account: &str, password: &str) -> Result<()> {
    MacKeychain.write_password(account, password)
}

/// macOS `security` CLI 后端。
#[derive(Debug, Clone, Copy, Default)]
pub struct MacKeychain;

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
