//! 配置模型、读写与默认值（DESIGN.md §5.2）。
//!
//! 配置文件默认位置：
//! - macOS/Linux：`~/.config/eas-cli/config.toml`；
//! - Windows：`%APPDATA%\eas-cli\config.toml`（canonical），并兼容已有的
//!   `%USERPROFILE%\.config\eas-cli\config.toml`。
//!
//! 全局 `--config PATH` 始终优先。密码绝不写入配置文件（只存系统凭据库或 `EAS_PASSWORD`
//! 环境变量，见 [`crate::keychain`]）。

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

pub const DEFAULT_CONFIG_RELATIVE_PATH: &str = ".config/eas-cli/config.toml";
/// Windows canonical 配置相对 `%APPDATA%` 的路径。
#[cfg(windows)]
pub const WINDOWS_CONFIG_RELATIVE_PATH: &str = "eas-cli/config.toml";
pub const DEFAULT_DEVICE_TYPE: &str = "eascli";
/// `device_id` 最大长度（EAS 要求 ≤ 32 个字母数字字符）。
pub const MAX_DEVICE_ID_LEN: usize = 32;
/// 默认读取 PKCS#12 密码的环境变量名（密码绝不出现在 config / DB / 日志 / argv）。
pub const DEFAULT_PFX_PASSWORD_ENV: &str = "EAS_PFX_PASSWORD";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountConfig>,
    #[serde(default)]
    pub sync: SyncConfig,
    #[serde(default, skip_serializing_if = "SmimeConfig::is_default")]
    pub smime: SmimeConfig,
}

/// S/MIME 收信配置（DESIGN.md §5.2 / §8.1）。
///
/// - `pfx_path`：PKCS#12 身份文件路径；设置后优先用 `openssl` 本地解密/验签（避免钥匙串/证书库弹窗）。
///   未设置时 macOS 用登录钥匙串（`security cms`），Windows 用原生证书库 `CurrentUser\My`。
///   路径按原样使用（不展开 `~`；相对路径相对于当前工作目录）。
/// - `pfx_password_env`：从哪个环境变量读取 p12 密码（默认 `EAS_PFX_PASSWORD`）。
///   密码仅通过子进程环境传递（`-passin env:VAR`），绝不写入 config/DB/日志/命令行。
/// - `ca_file`：可选信任链 PEM；设置后验签校验证书链，未设置则用 `-noverify` 并标注未校验证书链。
/// - `cert_thumbprint`：可选证书 SHA-1 指纹（Windows 原生证书库身份消歧；接受大小写与冒号/空格分隔）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SmimeConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pfx_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pfx_password_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    /// 发信默认模式：`plain`（默认）/`sign`/`encrypt`/`sign_encrypt`；
    /// CLI 的 `--sign`/`--encrypt` 显式覆盖。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_mode: Option<crate::smime::SignMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cert_thumbprint: Option<String>,
}

impl SmimeConfig {
    /// 配置的 `pfx_path` / `ca_file` / `default_mode` 等是否都未设置（用于序列化时省略空 `[smime]` 段）。
    pub fn is_default(&self) -> bool {
        self.pfx_path.is_none()
            && self.pfx_password_env.is_none()
            && self.ca_file.is_none()
            && self.default_mode.is_none()
            && self.cert_thumbprint.is_none()
    }

    /// 发信默认安全模式（未配置时 `plain`）。
    pub fn effective_default_mode(&self) -> crate::smime::SignMode {
        self.default_mode.unwrap_or(crate::smime::SignMode::Plain)
    }

    /// 实际用于读取 p12 密码的环境变量名（空值回退默认 `EAS_PFX_PASSWORD`）。
    pub fn effective_pfx_password_env(&self) -> &str {
        self.pfx_password_env
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(DEFAULT_PFX_PASSWORD_ENV)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountConfig {
    pub email: String,
    pub server: String,
    pub device_id: String,
    #[serde(default = "default_device_type")]
    pub device_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SyncConfig {
    pub filter_type: u8,
    pub window_size: u32,
    pub max_pages: u32,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            filter_type: 6,
            window_size: 25,
            max_pages: 40,
        }
    }
}

fn default_device_type() -> String {
    DEFAULT_DEVICE_TYPE.to_string()
}

/// 配置路径解析结果：有效路径与可选的 stderr 提示（两处 Windows 配置并存时警告一次）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPathResolution {
    pub path: PathBuf,
    pub warning: Option<String>,
}

#[cfg(windows)]
fn windows_appdata_config_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::config_dir)
        .map(|dir| dir.join(WINDOWS_CONFIG_RELATIVE_PATH))
}

#[cfg(windows)]
fn windows_legacy_config_path() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .map(|home| home.join(DEFAULT_CONFIG_RELATIVE_PATH))
}

#[cfg(windows)]
fn missing_config_dir_error() -> String {
    "cannot determine config directory; pass --config PATH or set APPDATA/USERPROFILE".to_string()
}

#[cfg(not(windows))]
fn missing_config_dir_error() -> String {
    "cannot determine home directory; pass --config PATH or set HOME".to_string()
}

/// 默认配置文件路径：macOS/Linux 为 `~/.config/eas-cli/config.toml`，
/// Windows 为 `%APPDATA%\eas-cli\config.toml`。
#[cfg(test)]
pub fn default_config_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        windows_appdata_config_path()
    }
    #[cfg(not(windows))]
    {
        dirs::home_dir().map(|home| home.join(DEFAULT_CONFIG_RELATIVE_PATH))
    }
}

/// 纯函数：按候选路径规则解析（存在 canonical 优先；两者并存时告警并忽略 legacy）。
fn resolve_from_candidates(
    cli_override: Option<&Path>,
    canonical: Option<PathBuf>,
    legacy: Option<PathBuf>,
) -> Result<ConfigPathResolution> {
    if let Some(path) = cli_override {
        return Ok(ConfigPathResolution {
            path: path.to_path_buf(),
            warning: None,
        });
    }
    let canonical_existing = canonical.as_deref().filter(|path| path.is_file());
    let legacy_existing = legacy.as_deref().filter(|path| path.is_file());
    match (canonical_existing, legacy_existing) {
        (Some(canonical), Some(legacy)) if canonical != legacy => Ok(ConfigPathResolution {
            warning: Some(format!(
                "both {} and {} exist; using {} (legacy config path ignored)",
                canonical.display(),
                legacy.display(),
                canonical.display()
            )),
            path: canonical.to_path_buf(),
        }),
        (Some(path), _) => Ok(ConfigPathResolution {
            path: path.to_path_buf(),
            warning: None,
        }),
        (None, Some(path)) => Ok(ConfigPathResolution {
            path: path.to_path_buf(),
            warning: None,
        }),
        (None, None) => canonical
            .or(legacy)
            .map(|path| ConfigPathResolution {
                path,
                warning: None,
            })
            .ok_or_else(|| Error::Config(missing_config_dir_error())),
    }
}

/// 解析有效配置路径及可选的并存提示。
///
/// 优先级：`--config` > 已存在的 `%APPDATA%\eas-cli\config.toml` >
/// 已存在的 `%USERPROFILE%\.config\eas-cli\config.toml` > 默认 `%APPDATA%` 路径。
/// macOS/Linux 仍为 `--config` 或 `~/.config/eas-cli/config.toml`。
pub fn resolve_config_path_detailed(cli_override: Option<&Path>) -> Result<ConfigPathResolution> {
    #[cfg(windows)]
    {
        resolve_from_candidates(
            cli_override,
            windows_appdata_config_path(),
            windows_legacy_config_path(),
        )
    }
    #[cfg(not(windows))]
    {
        resolve_from_candidates(
            cli_override,
            dirs::home_dir().map(|home| home.join(DEFAULT_CONFIG_RELATIVE_PATH)),
            None,
        )
    }
}

/// 解析有效配置路径（仅路径，不显示并存提示；CLI 主流程用 [`resolve_config_path_detailed`]）。
#[cfg(test)]
pub fn resolve_config_path(cli_override: Option<&Path>) -> Result<PathBuf> {
    Ok(resolve_config_path_detailed(cli_override)?.path)
}

/// 校验并归一化邮箱地址：去首尾空白、转 ASCII 小写。
///
/// 基本格式要求：单个 `@`、非空本地部分与域名、无空白/控制字符、域名标签合法
/// （ASCII 字母数字/连字符，不以连字符开头或结尾）。错误信息不回显敏感内容。
pub fn normalize_email(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let invalid = |detail: &str| {
        Error::Config(format!(
            "invalid email address {:?}: {detail} (expected a single address like alice@example.com)",
            raw
        ))
    };
    if trimmed.is_empty() {
        return Err(invalid("must not be empty"));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid("must not contain whitespace or control characters"));
    }
    let mut parts = trimmed.split('@');
    let local = parts.next().unwrap_or("");
    let domain = parts.next().unwrap_or("");
    if local.is_empty() || domain.is_empty() || parts.next().is_some() {
        return Err(invalid("must be in local@domain form with exactly one `@`"));
    }
    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return Err(invalid(
            "local part must not start/end with a dot or contain `..`",
        ));
    }
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return Err(invalid(
            "domain must not start/end with a dot or contain `..`",
        ));
    }
    if !domain
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        return Err(invalid(
            "domain may contain only ASCII letters, digits, hyphens and dots",
        ));
    }
    if domain
        .split('.')
        .any(|label| label.len() > 63 || label.starts_with('-') || label.ends_with('-'))
    {
        return Err(invalid(
            "domain labels must be 1..=63 characters and not start/end with a hyphen",
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// 校验并归一化 EAS 服务器主机名：去首尾空白、转 ASCII 小写。
///
/// 只接受裸主机名（如 `mail.example.com`）；拒绝 scheme（`https://`）、端口、路径、
/// 查询串/片段/userinfo、空白/控制字符以及非法主机名字符。
pub fn normalize_server(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let invalid = |detail: &str| {
        Error::Config(format!(
            "invalid server {:?}: {detail} (enter only the hostname, e.g. mail.example.com)",
            raw
        ))
    };
    if trimmed.is_empty() {
        return Err(invalid("must not be empty"));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid("must not contain whitespace or control characters"));
    }
    if trimmed.contains("://") {
        return Err(invalid("must not include a URL scheme such as https://"));
    }
    if trimmed.contains(':') {
        return Err(invalid("must not include a port number"));
    }
    if trimmed.contains('/') {
        return Err(invalid("must not include a path"));
    }
    if trimmed.contains('?') || trimmed.contains('#') || trimmed.contains('@') {
        return Err(invalid(
            "must be a bare hostname without query, fragment or userinfo",
        ));
    }
    if trimmed.starts_with('.') || trimmed.ends_with('.') || trimmed.contains("..") {
        return Err(invalid(
            "hostname must not start/end with a dot or contain `..`",
        ));
    }
    if trimmed.len() > 253 {
        return Err(invalid("hostname is longer than 253 characters"));
    }
    let lowered = trimmed.to_ascii_lowercase();
    for label in lowered.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(invalid("each hostname label must be 1..=63 characters"));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(invalid(
                "hostname labels must not start or end with a hyphen",
            ));
        }
        if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(invalid(
                "hostname may contain only ASCII letters, digits, hyphens and dots",
            ));
        }
    }
    Ok(lowered)
}

/// 读取配置文件；文件不存在时给出「先 login」的清晰错误。
pub fn load(path: &Path) -> Result<AppConfig> {
    match load_optional(path)? {
        Some(config) => Ok(config),
        None => Err(Error::Config(format!(
            "config file not found at {}; run `eas-cli login` first",
            path.display()
        ))),
    }
}

/// 读取配置文件；文件不存在返回 `None`。
pub fn load_optional(path: &Path) -> Result<Option<AppConfig>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(Error::Config(format!(
                "failed to read config {}: {err}",
                path.display()
            )))
        }
    };
    parse(&text).map(Some)
}

/// 从 TOML 文本解析配置（缺失的 `[sync]` 字段用默认值补齐）。
pub fn parse(text: &str) -> Result<AppConfig> {
    toml::from_str(text).map_err(|err| Error::Config(format!("invalid config file: {err}")))
}

static SAVE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 保存配置到 `path`（不含密码）。
///
/// 自动创建父目录；先写同目录临时文件并显式收紧权限到 0600（对已存在文件也生效），
/// 最后 `rename` 原子替换目标文件，避免写一半留下损坏配置。
pub fn save(config: &AppConfig, path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        fs::create_dir_all(parent).map_err(|err| {
            Error::Config(format!(
                "failed to create config directory {}: {err}",
                parent.display()
            ))
        })?;
    }
    let text = toml::to_string_pretty(config)
        .map_err(|err| Error::Config(format!("failed to serialize config: {err}")))?;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::Config(format!("invalid config path: {}", path.display())))?;
    let dir = parent.unwrap_or_else(|| Path::new("."));
    let seq = SAVE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));

    let write_result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        file.write_all(text.as_bytes())?;
        file.flush()?;
        // 显式 set_permissions：已存在文件被替换时也保证是 0600，且不受 umask 影响。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(Error::Config(format!(
            "failed to write config {}: {err}",
            path.display()
        )));
    }
    if let Err(err) = crate::secure_fs::replace_file(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(Error::Config(format!(
            "failed to replace config {}: {err}",
            path.display()
        )));
    }
    // 保存后确认最终文件权限确为 0600（内容可能包含账号/服务器配置）。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)
            .map_err(|err| {
                Error::Config(format!(
                    "failed to verify config permissions {}: {err}",
                    path.display()
                ))
            })?
            .permissions()
            .mode()
            & 0o777;
        if mode != 0o600 {
            return Err(Error::Config(format!(
                "config file {} has permissions {:o}, expected 0600",
                path.display(),
                mode
            )));
        }
    }
    Ok(())
}

impl AppConfig {
    /// 取当前登录账号；未登录/缺少必填字段时返回提示先 `login` 的配置错误。
    pub fn require_account(&self) -> Result<&AccountConfig> {
        match &self.account {
            Some(account)
                if !account.email.trim().is_empty() && !account.server.trim().is_empty() =>
            {
                Ok(account)
            }
            _ => Err(Error::Config(
                "not logged in: no account configured; run `eas-cli login` first".to_string(),
            )),
        }
    }

    /// 现有配置指向其它账号时返回替换提示（供 `login` 向用户说明；同账号或未配置时 `None`）。
    pub fn account_replacement_notice(&self, email: &str) -> Option<String> {
        let existing = self.account.as_ref()?;
        let old_email = existing.email.trim();
        let new_email = email.trim();
        if old_email.is_empty() || old_email.eq_ignore_ascii_case(new_email) {
            return None;
        }
        Some(format!(
            "replacing existing account {old_email} with {new_email} in config; \
             the old {} entry (if any) is left untouched",
            crate::keychain::CREDENTIAL_STORE_NAME
        ))
    }

    /// 为 `login` 准备账号配置：归一化 email/server；**同一账号**保留已有合法
    /// `device_id`/`device_type`，**不同账号**生成新的 `device_id`（保留设备级 `device_type`）。
    pub fn prepare_account(&self, email: &str, server: &str) -> Result<AccountConfig> {
        let email = normalize_email(email)?;
        let server = normalize_server(server)?;

        let existing = self.account.as_ref();
        let same_account = existing
            .map(|account| account.email.trim().eq_ignore_ascii_case(&email))
            .unwrap_or(false);
        let device_id = if same_account {
            existing
                .map(|account| account.device_id.trim())
                .filter(|device_id| is_valid_device_id(device_id))
                .map(str::to_string)
                .unwrap_or_else(generate_device_id)
        } else {
            generate_device_id()
        };
        let device_type = existing
            .map(|account| account.device_type.trim())
            .filter(|device_type| !device_type.is_empty())
            .unwrap_or(DEFAULT_DEVICE_TYPE)
            .to_string();

        let account = AccountConfig {
            email,
            server,
            device_id,
            device_type,
        };
        account.validate()?;
        Ok(account)
    }
}

impl AccountConfig {
    /// 校验账号字段是否可用于发起请求（email/server 使用与 `login` 相同的归一化规则）。
    pub fn validate(&self) -> Result<()> {
        normalize_email(&self.email)?;
        normalize_server(&self.server)?;
        if !is_valid_device_id(self.device_id.trim()) {
            return Err(Error::Config(format!(
                "invalid device_id (must be 1..={MAX_DEVICE_ID_LEN} ASCII alphanumeric/hyphen characters)"
            )));
        }
        if self.device_type.trim().is_empty() {
            return Err(Error::Config(
                "invalid device_type: must not be empty".to_string(),
            ));
        }
        Ok(())
    }
}

/// `device_id` 合法性：1..=32 个 ASCII 字母数字或连字符。
pub fn is_valid_device_id(device_id: &str) -> bool {
    !device_id.is_empty()
        && device_id.len() <= MAX_DEVICE_ID_LEN
        && device_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// 生成 `eascli-<8位小写hex>` 形式的 `device_id`（15 字符）。
pub fn generate_device_id() -> String {
    let bytes = random_bytes();
    let mut id = String::from("eascli-");
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(id, "{byte:02x}");
    }
    id
}

fn random_bytes() -> [u8; 4] {
    let mut bytes = [0u8; 4];
    if let Ok(mut file) = fs::File::open("/dev/urandom") {
        if file.read_exact(&mut bytes).is_ok() {
            return bytes;
        }
    }
    // 兜底：/dev/urandom 不可用时，用时间 + pid 经 RandomState 混合出伪随机值。
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};

    let mut hasher = RandomState::new().build_hasher();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    hasher.write_u128(nanos);
    hasher.write_u32(std::process::id());
    (hasher.finish() as u32).to_be_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// 创建独立临时目录中的配置文件路径（不触碰真实 ~/.config）。
    fn temp_path(name: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-config-test-{}-{}-{}",
            std::process::id(),
            id,
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        dir.join("nested").join("config.toml")
    }

    fn sample_config() -> AppConfig {
        AppConfig {
            account: Some(AccountConfig {
                email: "alice@example.com".to_string(),
                server: "mail.example.com".to_string(),
                device_id: "eascli-3f9a2c1d".to_string(),
                device_type: DEFAULT_DEVICE_TYPE.to_string(),
            }),
            sync: SyncConfig::default(),
            smime: SmimeConfig::default(),
        }
    }

    #[test]
    fn save_and_load_roundtrip_creates_parent_dirs() {
        let path = temp_path("roundtrip");
        let config = sample_config();
        save(&config, &path).expect("save config");
        assert!(path.is_file());
        assert!(path.parent().expect("parent").is_dir());

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("[account]"));
        assert!(text.contains("[sync]"));
        assert!(text.contains("alice@example.com"));
        // 配置里不存在密码字段。
        assert!(!text.contains("password"));
        assert!(!text.contains("EAS_PASSWORD"));

        let loaded = load(&path).expect("load config");
        assert_eq!(loaded, config);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn save_replaces_existing_file_atomically_with_0600() {
        use std::os::unix::fs::PermissionsExt;

        let path = temp_path("atomic_perms");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "old = true\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );

        let config = sample_config();
        save(&config, &path).expect("save over existing file");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(load(&path).unwrap(), config);

        // 同目录不残留临时文件，只有最终配置文件。
        let names: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["config.toml".to_string()]);
        let _ = fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn defaults_fill_missing_sync_section_and_fields() {
        let minimal = r#"
[account]
email = "alice@example.com"
server = "mail.example.com"
device_id = "eascli-3f9a2c1d"
device_type = "eascli"
"#;
        let config = parse(minimal).expect("parse minimal config");
        assert_eq!(config.sync, SyncConfig::default());
        assert_eq!(config.sync.filter_type, 6);
        assert_eq!(config.sync.window_size, 25);
        assert_eq!(config.sync.max_pages, 40);

        let partial = r#"
[account]
email = "alice@example.com"
server = "mail.example.com"
device_id = "eascli-3f9a2c1d"

[sync]
window_size = 10
"#;
        let config = parse(partial).expect("parse partial sync");
        assert_eq!(config.sync.window_size, 10);
        assert_eq!(config.sync.filter_type, 6);
        assert_eq!(config.sync.max_pages, 40);
        assert_eq!(
            config.account.as_ref().unwrap().device_type,
            DEFAULT_DEVICE_TYPE
        );
    }

    #[test]
    fn missing_file_gives_login_hint() {
        let path = temp_path("missing");
        assert!(load_optional(&path).unwrap().is_none());
        let err = load(&path).unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        assert!(err.to_string().contains("login"));
    }

    #[test]
    fn invalid_toml_is_config_error() {
        let err = parse("not = [valid").unwrap_err();
        assert!(matches!(err, Error::Config(_)));
    }

    #[test]
    fn require_account_errors_when_not_logged_in() {
        let config = AppConfig::default();
        let err = config.require_account().unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        assert!(err.to_string().contains("login"));
    }

    #[test]
    fn device_id_matches_format_and_is_varied() {
        let id = generate_device_id();
        assert!(is_valid_device_id(&id), "invalid device id: {id}");
        assert!(id.starts_with("eascli-"));
        assert_eq!(id.len(), "eascli-".len() + 8);
        assert!(id["eascli-".len()..]
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
        assert!(id.len() <= MAX_DEVICE_ID_LEN);

        let ids: std::collections::HashSet<String> = (0..8).map(|_| generate_device_id()).collect();
        assert!(ids.len() > 1, "generated ids should vary: {ids:?}");
    }

    #[test]
    fn prepare_account_preserves_existing_device_id_and_type_for_same_account() {
        let existing = sample_config();
        let account = existing
            .prepare_account("  ALICE@Example.COM ", " Mail.Example.Com ")
            .expect("prepare account");
        assert_eq!(account.email, "alice@example.com");
        assert_eq!(account.server, "mail.example.com");
        assert_eq!(account.device_id, "eascli-3f9a2c1d");
        assert_eq!(account.device_type, DEFAULT_DEVICE_TYPE);
        assert!(existing
            .account_replacement_notice(&account.email)
            .is_none());
    }

    #[test]
    fn prepare_account_regenerates_device_id_for_different_account() {
        let existing = sample_config();
        let account = existing
            .prepare_account("bob@example.com", "mail.example.com")
            .expect("prepare account");
        assert_eq!(account.email, "bob@example.com");
        assert_ne!(account.device_id, "eascli-3f9a2c1d");
        assert!(is_valid_device_id(&account.device_id));
        assert_eq!(account.device_type, DEFAULT_DEVICE_TYPE);

        let notice = existing
            .account_replacement_notice("bob@example.com")
            .expect("replacement notice");
        assert!(notice.contains("alice@example.com"));
        assert!(notice.contains("bob@example.com"));
        assert!(notice.contains(crate::keychain::CREDENTIAL_STORE_NAME));
        assert!(existing
            .account_replacement_notice("alice@example.com")
            .is_none());
        assert!(AppConfig::default()
            .account_replacement_notice("bob@example.com")
            .is_none());
    }

    #[test]
    fn prepare_account_generates_device_id_when_absent() {
        let fresh = AppConfig::default();
        let account = fresh
            .prepare_account("alice@example.com", "mail.example.com")
            .expect("prepare account");
        assert!(is_valid_device_id(&account.device_id));
        assert!(account.device_id.starts_with("eascli-"));
        assert_eq!(account.device_type, DEFAULT_DEVICE_TYPE);

        // 已有无效 device_id 时重新生成。
        let mut broken = sample_config();
        broken.account.as_mut().unwrap().device_id = "bad id!".to_string();
        let account = broken
            .prepare_account("alice@example.com", "mail.example.com")
            .expect("prepare account");
        assert!(is_valid_device_id(&account.device_id));
        assert_ne!(account.device_id, "bad id!");
    }

    #[test]
    fn prepare_account_rejects_invalid_inputs() {
        let config = AppConfig::default();
        assert!(config
            .prepare_account("not-an-email", "mail.example.com")
            .is_err());
        assert!(config.prepare_account("alice@example.com", "   ").is_err());
        assert!(config
            .prepare_account("alice@example.com", "bad server")
            .is_err());
        assert!(config
            .prepare_account("alice@example.com", "https://mail.example.com")
            .is_err());
        assert!(config
            .prepare_account("alice@example.com", "mail.example.com/path")
            .is_err());
        assert!(config
            .prepare_account("alice@example.com", "mail.example.com:443")
            .is_err());
        assert!(config
            .prepare_account("alice@example.com", "mail.example.com?x=1")
            .is_err());
        assert!(config
            .prepare_account("alice@example.com", "-mail.example.com")
            .is_err());
        assert!(config
            .prepare_account("alice@example.com", "mail..example.com")
            .is_err());
        assert!(config
            .prepare_account("a b@example.com", "mail.example.com")
            .is_err());
        assert!(config
            .prepare_account("a@@example.com", "mail.example.com")
            .is_err());
        assert!(config
            .prepare_account("alice@", "mail.example.com")
            .is_err());
        assert!(config
            .prepare_account("@example.com", "mail.example.com")
            .is_err());
        assert!(config
            .prepare_account("alice@exa mple.com", "mail.example.com")
            .is_err());
        assert!(config
            .prepare_account("ali\nce@example.com", "mail.example.com")
            .is_err());
    }

    #[test]
    fn normalize_server_and_email_accept_and_lowercase_valid_inputs() {
        assert_eq!(
            normalize_server("  NewMail.Example.COM ").unwrap(),
            "newmail.example.com"
        );
        assert_eq!(normalize_server("127.0.0.1").unwrap(), "127.0.0.1");
        assert_eq!(
            normalize_email("  Alice.Smith+tag@Example.COM ").unwrap(),
            "alice.smith+tag@example.com"
        );
        assert_eq!(
            normalize_email("user@sub.example.com").unwrap(),
            "user@sub.example.com"
        );
    }

    #[test]
    fn default_config_path_ends_with_expected_suffix() {
        if let Some(path) = default_config_path() {
            #[cfg(windows)]
            assert!(path.ends_with(WINDOWS_CONFIG_RELATIVE_PATH));
            #[cfg(not(windows))]
            assert!(path.ends_with(DEFAULT_CONFIG_RELATIVE_PATH));
        }
        let explicit = PathBuf::from("/tmp/custom.toml");
        assert_eq!(
            resolve_config_path(Some(&explicit)).unwrap(),
            PathBuf::from("/tmp/custom.toml")
        );
    }

    #[test]
    fn resolve_config_path_candidates_cover_precedence_and_dual_files() {
        let base = temp_path("resolve_rules");
        let root = base.parent().unwrap().parent().unwrap().to_path_buf();
        let canonical = root.join("appdata").join("eas-cli").join("config.toml");
        let legacy = root
            .join("profile")
            .join(".config")
            .join("eas-cli")
            .join("config.toml");
        fs::create_dir_all(canonical.parent().unwrap()).unwrap();
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();

        // 都不存在 → 默认 canonical（APPDATA）。
        let resolved =
            resolve_from_candidates(None, Some(canonical.clone()), Some(legacy.clone())).unwrap();
        assert_eq!(resolved.path, canonical);
        assert!(resolved.warning.is_none());

        // 仅 canonical 存在 → 选 canonical。
        fs::write(&canonical, "canonical = true\n").unwrap();
        let resolved =
            resolve_from_candidates(None, Some(canonical.clone()), Some(legacy.clone())).unwrap();
        assert_eq!(resolved.path, canonical);
        assert!(resolved.warning.is_none());
        fs::remove_file(&canonical).unwrap();

        // 仅 legacy 存在 → 选 legacy。
        fs::write(&legacy, "legacy = true\n").unwrap();
        let resolved =
            resolve_from_candidates(None, Some(canonical.clone()), Some(legacy.clone())).unwrap();
        assert_eq!(resolved.path, legacy);
        assert!(resolved.warning.is_none());
        fs::write(&canonical, "canonical = true\n").unwrap();

        // 两者都存在 → 选 canonical 并提示一次（含 legacy 被忽略）。
        let resolved =
            resolve_from_candidates(None, Some(canonical.clone()), Some(legacy.clone())).unwrap();
        assert_eq!(resolved.path, canonical);
        let warning = resolved.warning.expect("dual config warning");
        assert!(
            warning.contains(&canonical.display().to_string()),
            "{warning}"
        );
        assert!(warning.contains(&legacy.display().to_string()), "{warning}");
        assert!(warning.contains("ignored"), "{warning}");

        // --config 覆盖一切且不告警。
        let explicit = root.join("explicit.toml");
        let resolved = resolve_from_candidates(
            Some(&explicit),
            Some(canonical.clone()),
            Some(legacy.clone()),
        )
        .unwrap();
        assert_eq!(resolved.path, explicit);
        assert!(resolved.warning.is_none());

        // 两个来源都不可用 → 清晰配置错误。
        let err = resolve_from_candidates(None, None, None).unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        assert!(err.to_string().contains("--config"), "{err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_smime_section_uses_defaults_and_preserves_old_configs() {
        let old = r#"
[account]
email = "alice@example.com"
server = "mail.example.com"
device_id = "eascli-3f9a2c1d"
device_type = "eascli"
"#;
        let config = parse(old).expect("parse old config");
        assert_eq!(config.smime, SmimeConfig::default());
        assert!(config.smime.pfx_path.is_none());
        assert!(config.smime.pfx_password_env.is_none());
        assert!(config.smime.ca_file.is_none());
        assert!(config.smime.cert_thumbprint.is_none());
        assert_eq!(
            config.smime.effective_pfx_password_env(),
            DEFAULT_PFX_PASSWORD_ENV
        );

        // 默认 `[smime]` 序列化时省略，不改变旧配置文件形态。
        let text = toml::to_string_pretty(&config).unwrap();
        assert!(!text.contains("[smime]"), "text={text}");
    }

    #[test]
    fn smime_section_roundtrips_and_handles_empty_and_unknown_fields() {
        let empty = parse("[smime]\n").expect("parse empty smime");
        assert_eq!(empty.smime, SmimeConfig::default());

        let with_unknown = parse(
            r#"
[smime]
pfx_path = "/tmp/test-id.p12"
pfx_password_env = "MY_PFX_PW"
ca_file = "/tmp/ca.pem"
cert_thumbprint = "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD"
future_option = "ignored"
"#,
        )
        .expect("parse smime with unknown field");
        assert_eq!(
            with_unknown.smime.pfx_path,
            Some(PathBuf::from("/tmp/test-id.p12"))
        );
        assert_eq!(
            with_unknown.smime.pfx_password_env.as_deref(),
            Some("MY_PFX_PW")
        );
        assert_eq!(
            with_unknown.smime.ca_file,
            Some(PathBuf::from("/tmp/ca.pem"))
        );
        assert_eq!(
            with_unknown.smime.cert_thumbprint.as_deref(),
            Some("AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD")
        );

        let path = temp_path("smime_roundtrip");
        save(&with_unknown, &path).expect("save smime config");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("[smime]"));
        assert!(text.contains("pfx_path"));
        assert!(text.contains("cert_thumbprint"));
        // 配置里只出现环境变量名，不出现密码值字段。
        assert!(text.contains("MY_PFX_PW"));
        assert!(!text.contains("passphrase"));
        let loaded = load(&path).expect("load smime config");
        assert_eq!(loaded, with_unknown);
        let _ = fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn smime_empty_pfx_env_falls_back_to_default() {
        let config = SmimeConfig {
            pfx_password_env: Some("   ".to_string()),
            ..SmimeConfig::default()
        };
        assert_eq!(
            config.effective_pfx_password_env(),
            DEFAULT_PFX_PASSWORD_ENV
        );
        let config = SmimeConfig {
            pfx_password_env: Some("CUSTOM".to_string()),
            ..SmimeConfig::default()
        };
        assert_eq!(config.effective_pfx_password_env(), "CUSTOM");
    }

    #[test]
    fn smime_default_mode_parses_valid_values_and_rejects_invalid() {
        for (text, expected) in [
            ("plain", crate::smime::SignMode::Plain),
            ("sign", crate::smime::SignMode::Sign),
            ("encrypt", crate::smime::SignMode::Encrypt),
            ("sign_encrypt", crate::smime::SignMode::SignEncrypt),
        ] {
            let config = parse(&format!("[smime]\ndefault_mode = \"{text}\"\n"))
                .expect("parse valid default_mode");
            assert_eq!(config.smime.default_mode, Some(expected));
            assert_eq!(config.smime.effective_default_mode(), expected);
        }
        assert_eq!(
            SmimeConfig::default().effective_default_mode(),
            crate::smime::SignMode::Plain
        );

        let err = parse("[smime]\ndefault_mode = \"bogus\"\n").expect_err("invalid default_mode");
        let message = err.to_string();
        assert!(
            message.contains("default_mode") || message.contains("unknown variant"),
            "message={message}"
        );

        let with_mode = SmimeConfig {
            default_mode: Some(crate::smime::SignMode::SignEncrypt),
            ..SmimeConfig::default()
        };
        assert!(!with_mode.is_default());
        let serialized = toml::to_string(&with_mode).expect("serialize");
        assert!(
            serialized.contains("default_mode = \"sign_encrypt\""),
            "serialized={serialized}"
        );
    }
}
