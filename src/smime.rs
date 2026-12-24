//! S/MIME 收信：检测、解密、验签与 MIME 解析（P8a）。
//!
//! 后端：
//! - 配置了 `[smime] pfx_path` 时优先用 `openssl`（PKCS#12 提取临时密钥/证书 + `openssl cms -decrypt`），
//!   不触碰钥匙串、不弹窗。p12 密码只从环境变量读取，并通过子进程 env + `-passin env:VAR` 传递，
//!   绝不写入 argv / 日志 / 错误信息。
//! - 未配置 `pfx_path` 时：macOS 用自带 `security cms -D -i <file>`（登录钥匙串身份）；
//!   Windows 用原生证书库 `CurrentUser\My`（`smime_windows.rs`，见 DESIGN §8.3）。
//! - 解密结果若内层是 PKCS#7 signedData 或 `multipart/signed`，继续验签；
//!   未配置 `[smime] ca_file` 时仅验签名并标注「未校验证书链」。
//!
//! 所有子进程调用通过 [`CommandRunner`] 抽象，便于离线单测（mock runner）。
//! 临时文件均位于 0700 临时目录、文件权限 0600，离开作用域自动清理。

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::config::SmimeConfig;
use crate::eml_import::decode_rfc2047;
use crate::error::{Error, Result};
use crate::store::{is_non_whitespace_html, StoredAttachment, StoredMessage};

/// openssl 命令超时。
pub const OPENSSL_TIMEOUT: Duration = Duration::from_secs(30);
/// `security cms` 可能触发钥匙串授权弹窗，给更长的等待时间。
#[cfg(not(windows))]
pub const SECURITY_TIMEOUT: Duration = Duration::from_secs(90);

/// MIME 递归最大深度（P15a 起同时用于内层 MIME 收集）。
pub const MAX_MIME_DEPTH: usize = 16;
/// 内层 MIME 收集的最大 part 数（P15a）。
pub const MAX_MIME_PARTS: usize = 1000;
/// 内层 MIME 收集的内容总字节上限（P15a，64 MiB）。
pub const MAX_MIME_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// 单个签名 part 的 MIME 头大小上限（瞬态头不占用内容预算，但避免无界分配）。
const MAX_SIGNATURE_HEADER_BYTES: usize = 64 * 1024;
const DIAGNOSTIC_MAX_CHARS: usize = 400;

/// 发信安全模式（`send --sign/--encrypt` 与 `[smime] default_mode`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignMode {
    /// 明文（不签名、不加密）。
    Plain,
    /// 仅签名（opaque `application/pkcs7-mime; smime-type=signed-data`）。
    Sign,
    /// 仅加密（`application/pkcs7-mime; smime-type=enveloped-data`）。
    Encrypt,
    /// 先签名再加密（sign-then-encrypt，opaque signedData 作为加密内容）。
    SignEncrypt,
}

impl SignMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Sign => "sign",
            Self::Encrypt => "encrypt",
            Self::SignEncrypt => "sign_encrypt",
        }
    }

    pub fn needs_sign(self) -> bool {
        matches!(self, Self::Sign | Self::SignEncrypt)
    }

    pub fn needs_encrypt(self) -> bool {
        matches!(self, Self::Encrypt | Self::SignEncrypt)
    }

    /// 外层 MIME 类型：返回 `(smime-type, filename)`；明文模式返回 `None`。
    pub fn outer_kind(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Plain => None,
            Self::Sign => Some(("signed-data", "smime.p7s")),
            Self::Encrypt | Self::SignEncrypt => Some(("enveloped-data", "smime.p7m")),
        }
    }
}

impl std::fmt::Display for SignMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// 输出模型
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SmimeKind {
    Encrypted,
    Signed,
}

impl SmimeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Encrypted => "encrypted",
            Self::Signed => "signed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "encrypted" | "enveloped" | "enveloped-data" => Some(Self::Encrypted),
            "signed" | "signed-data" => Some(Self::Signed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SmimeStatus {
    DecryptedAndVerified,
    Decrypted,
    Verified,
    VerificationFailed,
    Unverified,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SignerInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

/// 内层 MIME 的附件/内嵌资源（P15a）。`data` 仅在内存中持有，不落盘、不写库、不序列化。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InnerPart {
    /// 规范化后的 `Content-ID`（去掉尖括号与首尾空白）；缺失为 `None`。
    pub content_id: Option<String>,
    pub filename: Option<String>,
    pub mime: String,
    pub size: usize,
    pub data: Vec<u8>,
}

/// 内层 MIME part 在 `inline_parts` / `attachments` 中的位置（统一遍历顺序条目）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InnerPartSlot {
    pub inline: bool,
    pub index: usize,
}

/// 解密/验签后的内层 MIME（P15a，供 P15c–P15f 的读信模式使用）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InnerMime {
    pub html: Option<String>,
    pub text: Option<String>,
    pub inline_parts: Vec<InnerPart>,
    pub attachments: Vec<InnerPart>,
    pub warnings: Vec<String>,
    /// 所有 part 在原始 MIME 树中的统一遍历顺序（引用 `inline_parts` / `attachments` 下标）。
    /// 手工构造为空时调用方回退为 inline 后 attachments 的顺序。
    pub part_order: Vec<InnerPartSlot>,
}

impl InnerMime {
    /// 追加 part 并记录统一遍历顺序。
    fn push_part(&mut self, part: InnerPart, inline: bool) {
        if inline {
            let index = self.inline_parts.len();
            self.inline_parts.push(part);
            self.part_order.push(InnerPartSlot {
                inline: true,
                index,
            });
        } else {
            let index = self.attachments.len();
            self.attachments.push(part);
            self.part_order.push(InnerPartSlot {
                inline: false,
                index,
            });
        }
    }

    /// 按原始 MIME 遍历顺序返回所有 part 及其 inline 标记。
    pub fn ordered_parts(&self) -> Vec<(&InnerPart, bool)> {
        if self.part_order.is_empty() {
            return self
                .inline_parts
                .iter()
                .map(|part| (part, true))
                .chain(self.attachments.iter().map(|part| (part, false)))
                .collect();
        }
        self.part_order
            .iter()
            .filter_map(|slot| {
                let part = if slot.inline {
                    self.inline_parts.get(slot.index)
                } else {
                    self.attachments.get(slot.index)
                };
                part.map(|part| (part, slot.inline))
            })
            .collect()
    }

    /// 按 CID 查找内嵌资源：先去尖括号/首尾空白精确匹配，未命中再做一次 ASCII 大小写不敏感匹配。
    /// 同时接受 `cid:` 前缀引用。
    #[allow(dead_code)] // P15c–P15f 读信模式使用
    pub fn find_inline_part_by_cid(&self, cid: &str) -> Option<&InnerPart> {
        let trimmed = cid.trim();
        let trimmed = match trimmed.get(..4) {
            Some(prefix) if prefix.eq_ignore_ascii_case("cid:") => &trimmed[4..],
            _ => trimmed,
        };
        let wanted = normalize_content_id(trimmed)?;
        if let Some(part) = self
            .inline_parts
            .iter()
            .find(|part| part.content_id.as_deref() == Some(wanted.as_str()))
        {
            return Some(part);
        }
        self.inline_parts.iter().find(|part| {
            part.content_id
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case(&wanted))
        })
    }
}

/// 规范化 `Content-ID` / `cid:`：去掉首尾空白与包裹的尖括号；空值返回 `None`。
pub fn normalize_content_id(value: &str) -> Option<String> {
    let mut current = value.trim();
    loop {
        if let Some(rest) = current.strip_prefix('<') {
            current = rest.trim_start();
            continue;
        }
        if let Some(rest) = current.strip_suffix('>') {
            current = rest.trim_end();
            continue;
        }
        break;
    }
    if current.is_empty() {
        None
    } else {
        Some(current.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SmimeResult {
    pub kind: SmimeKind,
    pub status: SmimeStatus,
    /// 实际使用的 S/MIME 后端（解密或验签）；无法确定时为 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<SmimeBackend>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signer: Option<SignerInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 当前 S/MIME 结果已提供权威正文来源（opaque attached signedData，或成功解密后的
    /// 内层载荷）：此时 `body_text` 是唯一可信正文，展示层不得回退到消息缓存的外部
    /// 正文/HTML（即使正文为空/仅附件；JSON 不输出该内部标记）。
    #[serde(skip)]
    pub body_authoritative: bool,
    /// P15a 内层 MIME 结构；仅解密/验签（含顶层 opaque signedData）成功后填充，
    /// 顶层 detached 签名为 `None`。不序列化进 `--json`。
    #[serde(skip)]
    pub inner: Option<InnerMime>,
}

impl SmimeResult {
    pub fn error_result(kind: SmimeKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            status: SmimeStatus::Unverified,
            backend: None,
            signer: None,
            body_text: None,
            warning: None,
            error: Some(message.into()),
            body_authoritative: false,
            inner: None,
        }
    }

    /// P15 读信模式使用的内层 MIME 访问器。
    #[allow(dead_code)] // P15c–P15f 读信模式使用
    pub fn inner_mime(&self) -> Option<&InnerMime> {
        self.inner.as_ref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SmimeBackend {
    OpensslPfx,
    #[cfg_attr(not(windows), allow(dead_code))]
    Openssl,
    #[cfg_attr(windows, allow(dead_code))]
    SecurityCms,
    #[cfg_attr(not(windows), allow(dead_code))]
    WindowsStore,
}

/// 验签实际使用的后端：Windows 未配置 pfx 时为原生证书库，其余走 openssl。
pub fn verify_backend(config: &SmimeConfig) -> SmimeBackend {
    if config.pfx_path.is_none() && cfg!(windows) {
        SmimeBackend::WindowsStore
    } else {
        SmimeBackend::Openssl
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecryptedSmime {
    pub bytes: Vec<u8>,
    pub backend: SmimeBackend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SmimeVerifyStatus {
    Valid,
    Invalid,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyOutcome {
    pub status: SmimeVerifyStatus,
    pub signer: Option<SignerInfo>,
    pub warning: Option<String>,
    pub error: Option<String>,
}

impl VerifyOutcome {
    pub(crate) fn error(status: SmimeVerifyStatus, message: impl Into<String>) -> Self {
        Self {
            status,
            signer: None,
            warning: None,
            error: Some(message.into()),
        }
    }
}

/// 解密后内容（可能是内层 signedData、multipart/signed 或普通 MIME）的检查结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectedPayload {
    pub body_text: Option<String>,
    /// 内层载荷是否已作为权威正文来源（成功解密后为 true；即使正文为空/仅附件，
    /// 也不应回退到外层缓存正文或 HTML）。
    pub body_authoritative: bool,
    pub verify: Option<VerifyOutcome>,
    /// 仅承载 payload 解析级别的 warning（如内层 signed MIME 解析失败）；
    /// 验签 warning 由 `verify.warning` 持有，不在此重复。
    pub warning: Option<String>,
    pub error: Option<String>,
    /// P15a 内层 MIME 树（解密载荷或内层 signedData/`multipart/signed` 的权威内容）。
    pub inner: Option<InnerMime>,
}

// ---------------------------------------------------------------------------
// 检测
// ---------------------------------------------------------------------------

fn name_basename(name: &str) -> &str {
    name.trim().rsplit(['/', '\\']).next().unwrap_or("")
}

fn name_is_p7m(name: &str) -> bool {
    let basename = name_basename(name).to_lowercase();
    basename == "smime.p7m" || basename.ends_with(".p7m")
}

fn name_is_p7s(name: &str) -> bool {
    let basename = name_basename(name).to_lowercase();
    basename == "smime.p7s" || basename.ends_with(".p7s")
}

/// 根据 `smime` 字段与附件名（display_name / file_reference）判断 S/MIME 类型。
///
/// 加密优先于签名（加密邮件内层可能还带签名）。
pub fn detect_kind_from_names<'a>(
    smime_field: Option<&str>,
    names: impl IntoIterator<Item = &'a str>,
) -> Option<SmimeKind> {
    let mut encrypted = smime_field
        .and_then(SmimeKind::parse)
        .is_some_and(|kind| kind == SmimeKind::Encrypted);
    let mut signed = smime_field
        .and_then(SmimeKind::parse)
        .is_some_and(|kind| kind == SmimeKind::Signed);
    for name in names {
        if name_is_p7m(name) {
            encrypted = true;
        } else if name_is_p7s(name) {
            signed = true;
        }
    }
    if encrypted {
        Some(SmimeKind::Encrypted)
    } else if signed {
        Some(SmimeKind::Signed)
    } else {
        None
    }
}

/// 检测一条已缓存消息是否为 S/MIME（加密/签名）。
pub fn detect_smime(message: &StoredMessage) -> Option<SmimeKind> {
    let names = message.attachments.iter().flat_map(|attachment| {
        [
            attachment.display_name.as_deref(),
            Some(attachment.file_reference.as_str()),
        ]
        .into_iter()
        .flatten()
    });
    detect_kind_from_names(message.smime.as_deref(), names)
}

/// 按类型查找对应的 S/MIME 附件（`smime.p7m` 或 `smime.p7s`）。
pub fn find_smime_attachment(
    message: &StoredMessage,
    kind: SmimeKind,
) -> Option<&StoredAttachment> {
    message.attachments.iter().find(|attachment| {
        let matched = [
            attachment.display_name.as_deref(),
            Some(attachment.file_reference.as_str()),
        ]
        .into_iter()
        .flatten()
        .any(|name| match kind {
            SmimeKind::Encrypted => name_is_p7m(name),
            SmimeKind::Signed => name_is_p7s(name),
        });
        matched
    })
}

/// 查找任意扩展名为 `.p7m` / `.p7s` 的 S/MIME 候选附件（不依赖文件名推断内容类型）。
pub fn find_any_smime_attachment(message: &StoredMessage) -> Option<&StoredAttachment> {
    message.attachments.iter().find(|attachment| {
        [
            attachment.display_name.as_deref(),
            Some(attachment.file_reference.as_str()),
        ]
        .into_iter()
        .flatten()
        .any(|name| name_is_p7m(name) || name_is_p7s(name))
    })
}

// ---------------------------------------------------------------------------
// 命令执行抽象
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub status: Option<i32>,
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    #[cfg(test)]
    pub fn success(stdout: Vec<u8>) -> Self {
        Self {
            status: Some(0),
            success: true,
            stdout,
            stderr: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn failure(code: i32, stderr: impl Into<Vec<u8>>) -> Self {
        Self {
            status: Some(code),
            success: false,
            stdout: Vec::new(),
            stderr: stderr.into(),
        }
    }
}

pub trait CommandRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: &[(String, String)],
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<CommandOutput>;
}

/// 真实系统命令执行器（带超时；超时杀子进程）。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: &[(String, String)],
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<CommandOutput> {
        let mut command = Command::new(program);
        command
            .args(args)
            .envs(
                env.iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin.is_some() {
            command.stdin(Stdio::piped());
        } else {
            command.stdin(Stdio::null());
        }
        let mut child = command.spawn().map_err(|err| {
            // 不输出 args/env：其中可能含密码变量名或路径。
            Error::Protocol(format!("failed to launch {program}: {err}"))
        })?;

        let stdin_handle = child.stdin.take();
        let stdin_bytes = stdin.map(|bytes| bytes.to_vec());
        let writer = thread::spawn(move || {
            if let (Some(mut pipe), Some(bytes)) = (stdin_handle, stdin_bytes) {
                let _ = pipe.write_all(&bytes);
                let _ = pipe.flush();
            }
        });
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let stdout_reader = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = stdout_pipe.as_mut() {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });
        let stderr_reader = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = stderr_pipe.as_mut() {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });

        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if started.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        // 读线程会在子进程被杀死、管道关闭后自行退出。
                        return Err(Error::Protocol(format!(
                            "command timed out after {}s: {program}",
                            timeout.as_secs()
                        )));
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::Protocol(format!(
                        "failed to wait for {program}: {err}"
                    )));
                }
            }
        };

        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        let _ = writer.join();
        Ok(CommandOutput {
            status: status.code(),
            success: status.success(),
            stdout,
            stderr,
        })
    }
}

/// 脱敏诊断输出：替换敏感值、压平控制字符并截断。
pub fn sanitize_diagnostic(bytes: &[u8], secrets: &[&str]) -> String {
    let mut text = String::from_utf8_lossy(bytes).into_owned();
    for secret in secrets {
        if !secret.is_empty() {
            text = text.replace(secret, "[REDACTED]");
        }
    }
    let cleaned: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(DIAGNOSTIC_MAX_CHARS).collect();
    if collapsed.chars().count() > DIAGNOSTIC_MAX_CHARS {
        out.push('…');
    }
    out
}

// ---------------------------------------------------------------------------
// 临时目录 / 文件（0700 / 0600，Drop 清理）
// ---------------------------------------------------------------------------

struct TempWorkspace {
    dir: PathBuf,
}

impl TempWorkspace {
    fn new(prefix: &str) -> Result<Self> {
        let dir = crate::secure_fs::create_private_temp_dir(prefix)?;
        Ok(Self { dir })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn write_file(&self, name: &str, bytes: &[u8]) -> Result<PathBuf> {
        let path = self.dir.join(name);
        crate::secure_fs::write_private_file(&path, bytes)?;
        Ok(path)
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn path_to_string(path: &Path, label: &str) -> Result<String> {
    path.to_str().map(str::to_string).ok_or_else(|| {
        Error::Config(format!(
            "{label} path is not valid UTF-8: {}",
            path.display()
        ))
    })
}

fn run_checked(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[String],
    env: &[(String, String)],
    secrets: &[&str],
    timeout: Duration,
    context: &str,
) -> Result<CommandOutput> {
    let output = runner.run(program, args, env, None, timeout)?;
    if output.success {
        Ok(output)
    } else {
        let diag = sanitize_diagnostic(&output.stderr, secrets);
        let detail = if diag.is_empty() {
            match output.status {
                Some(code) => format!("exit status {code}"),
                None => "terminated by signal".to_string(),
            }
        } else {
            diag
        };
        Err(Error::Protocol(format!("{context}: {detail}")))
    }
}

// ---------------------------------------------------------------------------
// 解密后端
// ---------------------------------------------------------------------------

fn default_identity_backend_hint() -> &'static str {
    if cfg!(windows) {
        "use the Windows certificate store"
    } else {
        "use the macOS keychain (security cms)"
    }
}

/// 解密 `smime.p7m`（DER PKCS#7 enveloped-data）。
///
/// 配置了 `pfx_path` 时从 `pfx_password_env`（默认 `EAS_PFX_PASSWORD`）读取 p12 密码并用 openssl；
/// 未配置 `pfx_path` 时：Windows 使用原生证书库 `CurrentUser\\My`，macOS 使用
/// `security cms -D -i <file>`（登录钥匙串身份）。
pub fn decrypt_p7m_bytes(
    p7m_der: &[u8],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> Result<DecryptedSmime> {
    if config.pfx_path.is_none() {
        #[cfg(windows)]
        {
            return crate::smime_windows::decrypt_p7m_native(p7m_der);
        }
        #[cfg(not(windows))]
        {
            return decrypt_with_security_cms(p7m_der, runner);
        }
    }
    let env_name = config.effective_pfx_password_env();
    let password = match std::env::var(env_name) {
        Ok(value) if !value.is_empty() => value,
        Ok(_) => {
            return Err(Error::Config(format!(
                "[smime] pfx_path is configured but environment variable {env_name} is empty; \
                 export {env_name} or unset pfx_path to {}",
                default_identity_backend_hint()
            )))
        }
        Err(std::env::VarError::NotPresent) => {
            return Err(Error::Config(format!(
                "[smime] pfx_path is configured but environment variable {env_name} is not set; \
                 export {env_name} or unset pfx_path to {}",
                default_identity_backend_hint()
            )))
        }
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(Error::Config(format!(
                "environment variable {env_name} is not valid UTF-8"
            )))
        }
    };
    decrypt_p7m_bytes_with_password(p7m_der, config, Some(&password), runner)
}

/// 显式传入 p12 密码的解密入口（测试用；行为同 [`decrypt_p7m_bytes`]）。
pub fn decrypt_p7m_bytes_with_password(
    p7m_der: &[u8],
    config: &SmimeConfig,
    password: Option<&str>,
    runner: &dyn CommandRunner,
) -> Result<DecryptedSmime> {
    if p7m_der.is_empty() {
        return Err(Error::InvalidInput(
            "S/MIME encrypted payload is empty".to_string(),
        ));
    }
    if p7m_der.len() > MAX_MIME_TOTAL_BYTES {
        return Err(Error::InvalidInput(format!(
            "S/MIME encrypted payload exceeds size limit ({MAX_MIME_TOTAL_BYTES} bytes)"
        )));
    }
    match &config.pfx_path {
        Some(pfx_path) => {
            let password = password.ok_or_else(|| {
                Error::Config(format!(
                    "[smime] pfx_path is configured but environment variable {} is not set",
                    config.effective_pfx_password_env()
                ))
            })?;
            decrypt_with_openssl_pfx(p7m_der, pfx_path, config, password, runner)
        }
        None => {
            #[cfg(windows)]
            {
                crate::smime_windows::decrypt_p7m_native(p7m_der)
            }
            #[cfg(not(windows))]
            {
                decrypt_with_security_cms(p7m_der, runner)
            }
        }
    }
}

fn run_pkcs12_with_legacy_fallback(
    runner: &dyn CommandRunner,
    args: &[String],
    env: &[(String, String)],
    secrets: &[&str],
    timeout: Duration,
    context: &str,
) -> Result<()> {
    match run_checked(runner, "openssl", args, env, secrets, timeout, context) {
        Ok(_) => Ok(()),
        Err(first_err) => {
            let mut legacy_args = args.to_vec();
            legacy_args.insert(1, "-legacy".to_string());
            match run_checked(
                runner,
                "openssl",
                &legacy_args,
                env,
                secrets,
                timeout,
                context,
            ) {
                Ok(_) => Ok(()),
                Err(legacy_err) => Err(Error::Protocol(format!(
                    "{first_err}; retry with -legacy also failed: {legacy_err}"
                ))),
            }
        }
    }
}

fn decrypt_with_openssl_pfx(
    p7m_der: &[u8],
    pfx_path: &Path,
    config: &SmimeConfig,
    password: &str,
    runner: &dyn CommandRunner,
) -> Result<DecryptedSmime> {
    if !pfx_path.is_file() {
        return Err(Error::Config(format!(
            "S/MIME pfx file not found: {}",
            pfx_path.display()
        )));
    }
    let pfx_str = path_to_string(pfx_path, "pfx")?;
    let env_name = config.effective_pfx_password_env().to_string();
    if env_name.is_empty() {
        return Err(Error::Config(
            "[smime] pfx_password_env must not be empty".to_string(),
        ));
    }
    let workspace = TempWorkspace::new("smime-decrypt")?;
    let p7m_path = workspace.write_file("input.p7m", p7m_der)?;
    let p7m_str = path_to_string(&p7m_path, "p7m")?;
    let key_path = workspace.path("key.pem");
    let key_str = path_to_string(&key_path, "key")?;
    let cert_path = workspace.path("cert.pem");
    let cert_str = path_to_string(&cert_path, "cert")?;
    let out_path = workspace.path("decrypted.bin");
    let out_str = path_to_string(&out_path, "output")?;

    let env = vec![(env_name.clone(), password.to_string())];
    let passin = format!("env:{env_name}");
    let secrets = [password];

    let key_args = vec![
        "pkcs12".to_string(),
        "-in".to_string(),
        pfx_str.clone(),
        "-nocerts".to_string(),
        "-nodes".to_string(),
        "-passin".to_string(),
        passin.clone(),
        "-out".to_string(),
        key_str.clone(),
    ];
    run_pkcs12_with_legacy_fallback(
        runner,
        &key_args,
        &env,
        &secrets,
        OPENSSL_TIMEOUT,
        "openssl pkcs12 private key extraction failed",
    )?;
    tighten_file_permissions(&key_path)?;
    ensure_non_empty_file(&key_path, "private key")?;

    let cert_args = vec![
        "pkcs12".to_string(),
        "-in".to_string(),
        pfx_str,
        "-nokeys".to_string(),
        "-clcerts".to_string(),
        "-passin".to_string(),
        passin,
        "-out".to_string(),
        cert_str.clone(),
    ];
    run_pkcs12_with_legacy_fallback(
        runner,
        &cert_args,
        &env,
        &secrets,
        OPENSSL_TIMEOUT,
        "openssl pkcs12 certificate extraction failed",
    )?;
    tighten_file_permissions(&cert_path)?;
    ensure_non_empty_file(
        &cert_path,
        "signer certificate (does the pfx contain a client certificate?)",
    )?;

    let decrypt_args = vec![
        "cms".to_string(),
        "-decrypt".to_string(),
        "-binary".to_string(),
        "-inform".to_string(),
        "DER".to_string(),
        "-in".to_string(),
        p7m_str,
        "-inkey".to_string(),
        key_str,
        "-recip".to_string(),
        cert_str,
        "-out".to_string(),
        out_str,
    ];
    run_checked(
        runner,
        "openssl",
        &decrypt_args,
        &[],
        &secrets,
        OPENSSL_TIMEOUT,
        "openssl cms decrypt failed",
    )?;
    tighten_file_permissions(&out_path)?;

    let bytes = fs::read(&out_path).map_err(|err| {
        Error::Protocol(format!(
            "openssl cms decrypt reported success but output is missing: {err}"
        ))
    })?;
    Ok(DecryptedSmime {
        bytes,
        backend: SmimeBackend::OpensslPfx,
    })
}

fn tighten_file_permissions(path: &Path) -> Result<()> {
    crate::secure_fs::tighten_file_permissions(path)
}

fn ensure_non_empty_file(path: &Path, label: &str) -> Result<()> {
    let len = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    if len == 0 {
        return Err(Error::Protocol(format!(
            "openssl produced an empty {label} during S/MIME decryption"
        )));
    }
    Ok(())
}

#[cfg(not(windows))]
fn decrypt_with_security_cms(p7m_der: &[u8], runner: &dyn CommandRunner) -> Result<DecryptedSmime> {
    let workspace = TempWorkspace::new("smime-decrypt")?;
    let p7m_path = workspace.write_file("input.p7m", p7m_der)?;
    let p7m_str = path_to_string(&p7m_path, "p7m")?;
    let args = vec![
        "cms".to_string(),
        "-D".to_string(),
        "-i".to_string(),
        p7m_str,
    ];
    let output = runner.run("security", &args, &[], None, SECURITY_TIMEOUT)?;
    if !output.success {
        let diag = sanitize_diagnostic(&output.stderr, &[]);
        let detail = if diag.is_empty() {
            match output.status {
                Some(code) => format!("exit status {code}"),
                None => "terminated by signal".to_string(),
            }
        } else {
            diag
        };
        return Err(Error::Protocol(format!(
            "security cms failed: {detail}; unlock the macOS keychain and allow access, \
             or configure [smime] pfx_path and {} to decrypt without keychain prompts",
            crate::config::DEFAULT_PFX_PASSWORD_ENV
        )));
    }
    if output.stdout.is_empty() {
        return Err(Error::Protocol(
            "security cms produced no output (empty decrypted payload)".to_string(),
        ));
    }
    Ok(DecryptedSmime {
        bytes: output.stdout,
        backend: SmimeBackend::SecurityCms,
    })
}

// ---------------------------------------------------------------------------
// 验签
// ---------------------------------------------------------------------------

fn trust_arguments(
    config: &SmimeConfig,
) -> std::result::Result<(Vec<String>, Option<String>), String> {
    match &config.ca_file {
        Some(ca_file) => {
            if !ca_file.is_file() {
                return Err(format!("[smime] ca_file not found: {}", ca_file.display()));
            }
            let ca_str = ca_file.to_str().ok_or_else(|| {
                format!(
                    "[smime] ca_file path is not valid UTF-8: {}",
                    ca_file.display()
                )
            })?;
            Ok((
                vec![
                    "-CAfile".to_string(),
                    ca_str.to_string(),
                    "-purpose".to_string(),
                    "smimesign".to_string(),
                ],
                None,
            ))
        }
        None => Ok((
            vec!["-noverify".to_string()],
            Some("certificate chain was not verified (no [smime] ca_file configured)".to_string()),
        )),
    }
}

pub(crate) fn signer_info_from_parts(
    subject: Option<String>,
    issuer: Option<String>,
) -> Option<SignerInfo> {
    let subject = subject.filter(|value| !value.is_empty());
    let issuer = issuer.filter(|value| !value.is_empty());
    if subject.is_none() && issuer.is_none() {
        return None;
    }
    let email = subject.as_deref().and_then(extract_email_from_dn);
    Some(SignerInfo {
        subject,
        issuer,
        email,
    })
}

fn parse_pkcs7_certs(text: &str) -> Vec<SignerInfo> {
    let mut certs: Vec<(Option<String>, Option<String>)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = strip_prefix_ignore_case(line, "subject=") {
            let value = rest.trim();
            let value = (!value.is_empty()).then(|| value.to_string());
            match certs.last_mut() {
                Some(last) if last.0.is_none() => last.0 = value,
                _ => certs.push((value, None)),
            }
        } else if let Some(rest) = strip_prefix_ignore_case(line, "issuer=") {
            let value = rest.trim();
            let value = (!value.is_empty()).then(|| value.to_string());
            match certs.last_mut() {
                Some(last) if last.1.is_none() => last.1 = value,
                _ => certs.push((None, value)),
            }
        }
    }
    certs
        .into_iter()
        .filter_map(|(subject, issuer)| signer_info_from_parts(subject, issuer))
        .collect()
}

#[cfg(test)]
fn signer_info_from_text(text: &str) -> Option<SignerInfo> {
    parse_pkcs7_certs(text).into_iter().next()
}

fn leading_indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

fn cmsout_field_value<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    strip_prefix_ignore_case(line.trim(), name).map(str::trim)
}

fn normalize_serial(serial: &str) -> String {
    serial
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X")
        .to_ascii_uppercase()
}

fn normalize_dn_key(dn: &str) -> String {
    dn.trim().to_ascii_lowercase()
}

fn parse_cmsout_certificates(text: &str) -> Vec<(String, String, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut certs = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if line.trim() != "d.certificate:" {
            index += 1;
            continue;
        }
        let base_indent = leading_indent(line);
        let mut serial: Option<String> = None;
        let mut issuer: Option<String> = None;
        let mut subject: Option<String> = None;
        let mut next = index + 1;
        while next < lines.len() {
            let current = lines[next];
            let trimmed = current.trim();
            if !trimmed.is_empty() && leading_indent(current) <= base_indent {
                break;
            }
            if serial.is_none() {
                if let Some(value) = cmsout_field_value(trimmed, "serialNumber:") {
                    if !value.is_empty() {
                        serial = Some(value.to_string());
                    }
                }
            }
            if issuer.is_none() {
                if let Some(value) = cmsout_field_value(trimmed, "issuer:") {
                    if !value.is_empty() {
                        issuer = Some(value.to_string());
                    }
                }
            }
            if subject.is_none() {
                if let Some(value) = cmsout_field_value(trimmed, "subject:") {
                    if !value.is_empty() {
                        subject = Some(value.to_string());
                    }
                }
            }
            next += 1;
        }
        if let (Some(serial), Some(issuer), Some(subject)) = (serial, issuer, subject) {
            certs.push((serial, issuer, subject));
        }
        index = next;
    }
    certs
}

fn parse_cmsout_signer_identifier(text: &str) -> Option<(String, String)> {
    let lines: Vec<&str> = text.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed != "d.issuerAndSerialNumber:" && trimmed != "issuerAndSerialNumber:" {
            continue;
        }
        let base_indent = leading_indent(line);
        let mut issuer: Option<String> = None;
        let mut serial: Option<String> = None;
        for next in &lines[index + 1..] {
            let next_trimmed = next.trim();
            if next_trimmed.is_empty() {
                continue;
            }
            if leading_indent(next) <= base_indent {
                break;
            }
            if issuer.is_none() {
                if let Some(value) = cmsout_field_value(next_trimmed, "issuer:") {
                    if !value.is_empty() {
                        issuer = Some(value.to_string());
                    }
                }
            }
            if serial.is_none() {
                if let Some(value) = cmsout_field_value(next_trimmed, "serialNumber:") {
                    if !value.is_empty() {
                        serial = Some(value.to_string());
                    }
                }
            }
            if issuer.is_some() && serial.is_some() {
                break;
            }
        }
        if let (Some(issuer), Some(serial)) = (issuer, serial) {
            return Some((issuer, serial));
        }
    }
    None
}

fn select_signer_from_cmsout_text(text: &str) -> Option<SignerInfo> {
    let (signer_issuer, signer_serial) = parse_cmsout_signer_identifier(text)?;
    let certs = parse_cmsout_certificates(text);
    let chosen = certs.into_iter().find(|(serial, issuer, _subject)| {
        normalize_serial(serial) == normalize_serial(&signer_serial)
            && normalize_dn_key(issuer) == normalize_dn_key(&signer_issuer)
    })?;
    let (_serial, issuer, subject) = chosen;
    signer_info_from_parts(Some(subject), Some(issuer))
}

fn signer_info_via_cmsout(der_path: &str, runner: &dyn CommandRunner) -> Option<SignerInfo> {
    let args = vec![
        "cms".to_string(),
        "-cmsout".to_string(),
        "-print".to_string(),
        "-inform".to_string(),
        "DER".to_string(),
        "-in".to_string(),
        der_path.to_string(),
    ];
    let output = runner
        .run("openssl", &args, &[], None, OPENSSL_TIMEOUT)
        .ok()?;
    if !output.success {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    select_signer_from_cmsout_text(&text)
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    if text.len() < prefix.len() {
        return None;
    }
    let (head, tail) = text.split_at(prefix.len());
    if head.eq_ignore_ascii_case(prefix) {
        Some(tail)
    } else {
        None
    }
}

pub(crate) fn extract_email_from_dn(dn: &str) -> Option<String> {
    for part in dn.split(',') {
        if let Some((key, value)) = part.split_once('=') {
            let key = key.trim().trim_start_matches('\\');
            if key.eq_ignore_ascii_case("emailAddress")
                || key.eq_ignore_ascii_case("email")
                || key.eq_ignore_ascii_case("E")
            {
                let value = value.trim().trim_matches('"').trim();
                if value.contains('@') && !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

fn extract_signer_info(der: &[u8], runner: &dyn CommandRunner) -> Option<SignerInfo> {
    let workspace = TempWorkspace::new("smime-signer").ok()?;
    let der_path = workspace.write_file("sig.der", der).ok()?;
    let der_str = der_path.to_str()?.to_string();
    let args = vec![
        "pkcs7".to_string(),
        "-inform".to_string(),
        "DER".to_string(),
        "-in".to_string(),
        der_str.clone(),
        "-print_certs".to_string(),
        "-noout".to_string(),
    ];
    let output = runner
        .run("openssl", &args, &[], None, OPENSSL_TIMEOUT)
        .ok()?;
    if !output.success {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let certs = parse_pkcs7_certs(&text);
    if certs.len() <= 1 {
        return certs.into_iter().next();
    }
    if let Some(signer) = signer_info_via_cmsout(&der_str, runner) {
        return Some(signer);
    }
    certs.into_iter().next()
}

/// DER ContentInfo 中 signedData 的 OID：1.2.840.113549.1.7.2。
const DER_SIGNED_DATA_OID: [u8; 11] = [
    0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02,
];

/// DER ContentInfo 中 enveloped-data 的 OID：1.2.840.113549.1.7.3。
const DER_ENVELOPED_DATA_OID: [u8; 11] = [
    0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x03,
];

/// CMS ContentInfo 的顶层载荷类型（按 OID，而非 MIME `smime-type` 参数判断）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmsContentKind {
    SignedData,
    EnvelopedData,
}

fn cms_content_info_kind(bytes: &[u8]) -> Option<CmsContentKind> {
    let top = ber_tlv(bytes, 0, 0)?;
    if top.tag != 0x30 || top.next != bytes.len() {
        return None;
    }
    let children = der_child_tlvs(top.value, 0, 1)?;
    if children.len() != 2
        || children[0].0 != 0x06
        || children[1].0 != 0xa0
        || children[1].1.is_empty()
    {
        return None;
    }
    if children[0].1 == &DER_SIGNED_DATA_OID[2..] {
        Some(CmsContentKind::SignedData)
    } else if children[0].1 == &DER_ENVELOPED_DATA_OID[2..] {
        Some(CmsContentKind::EnvelopedData)
    } else {
        None
    }
}

#[cfg(test)]
#[allow(dead_code)]
fn is_der_enveloped_data(bytes: &[u8]) -> bool {
    matches!(
        cms_content_info_kind(bytes),
        Some(CmsContentKind::EnvelopedData)
    )
}

fn der_length(bytes: &[u8], offset: usize) -> Option<(usize, usize)> {
    let first = *bytes.get(offset)?;
    if first < 0x80 {
        return Some((offset + 1, first as usize));
    }
    let count = (first & 0x7f) as usize;
    if count == 0 || count > std::mem::size_of::<usize>() || offset + 1 + count > bytes.len() {
        return None;
    }
    if bytes[offset + 1] == 0 {
        return None;
    }
    let mut len = 0usize;
    for byte in &bytes[offset + 1..offset + 1 + count] {
        len = len.checked_mul(256)?.checked_add(*byte as usize)?;
    }
    // DER 要求最短长度编码：<128 必须用短形式。
    if len < 0x80 {
        return None;
    }
    Some((offset + 1 + count, len))
}

/// 解析一个 BER/DER TLV：定长部分沿用严格 DER 长度校验，另支持 BER 不定长
/// （仅 constructed 标签，以 `00 00` EOC 结束，限制嵌套深度）。
struct BerTlv<'a> {
    tag: u8,
    value: &'a [u8],
    next: usize,
}

const MAX_BER_DEPTH: usize = 64;

fn ber_tlv(bytes: &[u8], offset: usize, depth: usize) -> Option<BerTlv<'_>> {
    if depth > MAX_BER_DEPTH {
        return None;
    }
    let tag = *bytes.get(offset)?;
    // 不支持高标签号形式（本项目需要的 CMS 结构均为单字节标签）。
    if tag & 0x1f == 0x1f {
        return None;
    }
    let length_first = *bytes.get(offset + 1)?;
    if length_first == 0x80 {
        if tag & 0x20 == 0 {
            return None;
        }
        let value_start = offset + 2;
        let mut pos = value_start;
        loop {
            if pos + 2 > bytes.len() {
                return None;
            }
            if bytes[pos] == 0x00 && bytes[pos + 1] == 0x00 {
                return Some(BerTlv {
                    tag,
                    value: &bytes[value_start..pos],
                    next: pos + 2,
                });
            }
            let child = ber_tlv(bytes, pos, depth + 1)?;
            pos = child.next;
        }
    }
    let (value_start, value_len) = der_length(bytes, offset + 1)?;
    let value_end = value_start.checked_add(value_len)?;
    if value_end > bytes.len() {
        return None;
    }
    Some(BerTlv {
        tag,
        value: &bytes[value_start..value_end],
        next: value_end,
    })
}

/// 判断解密后的字节是否是 PKCS#7/CMS ContentInfo signedData（DER 或 BER 不定长）。
///
/// 仅看首字节 `0x30` 会把以 ASCII `'0'` 开头的纯文本误判为 DER；
/// 这里校验顶层 SEQUENCE 的长度、signedData OID 以及 `[0]` EXPLICIT 内容。
#[cfg(test)]
fn is_der_signed_data(bytes: &[u8]) -> bool {
    matches!(
        cms_content_info_kind(bytes),
        Some(CmsContentKind::SignedData)
    )
}

fn der_child_tlvs(bytes: &[u8], mut offset: usize, depth: usize) -> Option<Vec<(u8, &[u8])>> {
    let mut children = Vec::new();
    while offset < bytes.len() {
        let tlv = ber_tlv(bytes, offset, depth)?;
        children.push((tlv.tag, tlv.value));
        offset = tlv.next;
    }
    Some(children)
}

/// 判断 PKCS#7/CMS signedData 的结构是否内嵌 eContent。
///
/// 返回 `Some(true)` 表示结构完整且含 eContent（opaque signed-data）；
/// `Some(false)` 表示结构完整且 EncapsulatedContentInfo 没有 eContent（结构上
/// 已证明 detached）；`None` 表示不是可解析的 SignedData 结构，调用方必须
/// fail-closed，不能把它当作 detached。
///
/// `SignedData ::= SEQUENCE { version, digestAlgorithms, encapContentInfo,
/// certificates?, crls?, signerInfos }`；
/// `EncapsulatedContentInfo ::= SEQUENCE { eContentType OID, eContent [0] EXPLICIT OCTET STRING OPTIONAL }`。
fn der_sequence_children(bytes: &[u8], depth: usize) -> Option<Vec<(u8, &[u8])>> {
    let top = ber_tlv(bytes, 0, depth)?;
    if top.tag != 0x30 || top.next != bytes.len() {
        return None;
    }
    der_child_tlvs(top.value, 0, depth + 1)
}

fn signed_data_embedding(der: &[u8]) -> Option<bool> {
    let ci_children = der_sequence_children(der, 0)?;
    if ci_children.len() != 2
        || ci_children[0].0 != 0x06
        || ci_children[0].1 != &DER_SIGNED_DATA_OID[2..]
        || ci_children[1].0 != 0xa0
    {
        return None;
    }
    let sd_seq = der_child_tlvs(ci_children[1].1, 0, 2)?;
    if sd_seq.len() != 1 || sd_seq[0].0 != 0x30 {
        return None;
    }
    let sd_children = der_child_tlvs(sd_seq[0].1, 0, 3)?;
    // version INTEGER, digestAlgorithms SET, encapContentInfo SEQUENCE,
    // 可选 certificates/crls，最后 signerInfos SET。
    if sd_children.len() < 4
        || sd_children[0].0 != 0x02
        || sd_children[1].0 != 0x31
        || sd_children[2].0 != 0x30
        || sd_children.last().map(|(tag, _)| *tag) != Some(0x31)
    {
        return None;
    }
    let encap_children = der_child_tlvs(sd_children[2].1, 0, 4)?;
    if encap_children.is_empty() || encap_children[0].0 != 0x06 {
        return None;
    }
    match encap_children.len() {
        1 => Some(false),
        2 => {
            let (tag, explicit) = encap_children[1];
            if tag != 0xa0 {
                return None;
            }
            let inner = der_child_tlvs(explicit, 0, 5)?;
            if inner.len() == 1 && matches!(inner[0].0, 0x04 | 0x24) {
                Some(true)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// DER/Base64 规范化失败原因；`Oversized` 必须与普通畸形区分，
/// 避免调用方把它当作“非 opaque”回退 detached 验签或外层正文。
#[derive(Debug, Clone, PartialEq, Eq)]
enum DerNormalizeError {
    Oversized,
    Invalid(String),
}

/// 顶层/裸 DER PKCS#7 载荷的尺寸受检分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pkcs7PayloadKind {
    /// detached signedData，携带已规范化的 DER，供验签直接使用。
    Detached(Vec<u8>),
    /// opaque signedData，携带已规范化的 DER，供提取 eContent 使用。
    Opaque(Vec<u8>),
    Enveloped,
    /// 输入不是可解析的 PKCS#7 DER/base64/MIME，携带拒绝原因。
    Invalid(String),
    Oversized,
}

/// 已解密/内嵌裸 DER 载荷的借用分类（不复制 DER）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawPkcs7Kind<'a> {
    Detached,
    #[allow(dead_code)] // 保留与顶层分类一致的显式 Opaque 标记
    Opaque(&'a [u8]),
    Enveloped,
    Oversized,
}

/// 内层/解密后原始载荷的显式三态分类：合法 CMS、已识别但畸形/不支持的 CMS、
/// 普通非 CMS 内容。顶层已用 `Pkcs7PayloadKind::Invalid` 做同类 fail-closed 判定；
/// 内层不能把前两者混为 `None` 后降级成正文或附件。
#[derive(Debug, Clone, PartialEq, Eq)]
enum RawPkcs7Classification<'a> {
    Valid(RawPkcs7Kind<'a>),
    Invalid(String),
    NotCms,
}

/// 仅用于区分以 `0x30` 开头的二进制/畸形 DER 与正常文本（例如 ASCII `'0'` 开头正文）。
fn pkcs7_bytes_look_like_plain_text(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|text| {
        text.chars()
            .all(|ch| !ch.is_control() || matches!(ch, '\r' | '\n' | '\t'))
    })
}

/// 原始 PKCS#7 载荷核心分类：不做 ASCII `'0'` 前缀兼容，也不调用外层包装器，
/// 对任意二进制/文本输入都只执行单趟有界解析（无递归分类调用）。
fn classify_raw_pkcs7_core(bytes: &[u8], max_bytes: usize) -> RawPkcs7Classification<'_> {
    // PKCS#7 ContentInfo 顶层必须是 DER SEQUENCE（0x30）。
    if bytes.first() != Some(&0x30) {
        return RawPkcs7Classification::NotCms;
    }
    let top = match ber_tlv(bytes, 0, 0) {
        Some(top) => top,
        None => {
            if pkcs7_bytes_look_like_plain_text(bytes) {
                return RawPkcs7Classification::NotCms;
            }
            return RawPkcs7Classification::Invalid(
                "PKCS#7 ContentInfo is malformed DER (truncated or invalid TLV)".to_string(),
            );
        }
    };
    if top.tag != 0x30 || top.next != bytes.len() {
        if pkcs7_bytes_look_like_plain_text(bytes) {
            return RawPkcs7Classification::NotCms;
        }
        return RawPkcs7Classification::Invalid(
            "PKCS#7 ContentInfo is malformed DER (trailing or incomplete data)".to_string(),
        );
    }
    let children = match der_child_tlvs(top.value, 0, 1) {
        Some(children) => children,
        None => {
            if pkcs7_bytes_look_like_plain_text(bytes) {
                return RawPkcs7Classification::NotCms;
            }
            return RawPkcs7Classification::Invalid(
                "PKCS#7 ContentInfo contains malformed DER children".to_string(),
            );
        }
    };
    let Some((first_tag, oid)) = children.first().copied() else {
        return RawPkcs7Classification::NotCms;
    };
    if first_tag != 0x06 {
        // 普通非 CMS DER（例如证书或其他 ASN.1 结构）保持非 CMS 语义。
        return RawPkcs7Classification::NotCms;
    }
    let shape_ok = children.len() == 2 && children[1].0 == 0xa0 && !children[1].1.is_empty();
    if oid == &DER_SIGNED_DATA_OID[2..] {
        if !shape_ok {
            return RawPkcs7Classification::Invalid(
                "PKCS#7 SignedData ContentInfo is malformed".to_string(),
            );
        }
        return match signed_data_embedding(bytes) {
            Some(true) => {
                if bytes.len() > max_bytes {
                    RawPkcs7Classification::Valid(RawPkcs7Kind::Oversized)
                } else {
                    RawPkcs7Classification::Valid(RawPkcs7Kind::Opaque(bytes))
                }
            }
            Some(false) => {
                if bytes.len() > max_bytes {
                    RawPkcs7Classification::Valid(RawPkcs7Kind::Oversized)
                } else {
                    RawPkcs7Classification::Valid(RawPkcs7Kind::Detached)
                }
            }
            None => RawPkcs7Classification::Invalid(
                "signature data is not a structurally valid PKCS#7 SignedData".to_string(),
            ),
        };
    }
    if oid == &DER_ENVELOPED_DATA_OID[2..] {
        if !shape_ok {
            return RawPkcs7Classification::Invalid(
                "PKCS#7 EnvelopedData ContentInfo is malformed".to_string(),
            );
        }
        if bytes.len() > max_bytes {
            return RawPkcs7Classification::Valid(RawPkcs7Kind::Oversized);
        }
        return RawPkcs7Classification::Valid(RawPkcs7Kind::Enveloped);
    }
    // PKCS#7 OID 前缀 1.2.840.113549.1.7.*，或其余呈现 ContentInfo 形状
    // （OID + 非空 [0] EXPLICIT）的输入，均视为已识别但不支持的 CMS 结构。
    const PKCS7_OID_PREFIX: [u8; 8] = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07];
    if oid.starts_with(&PKCS7_OID_PREFIX) || shape_ok {
        return RawPkcs7Classification::Invalid(
            "PKCS#7 ContentInfo uses an unsupported/unknown content type OID".to_string(),
        );
    }
    RawPkcs7Classification::NotCms
}

/// 外层分类：先跑核心分类；仅当核心返回 `Invalid` 时做一次跳过首个 ASCII `'0'`
/// 前缀的检查（兼容 `'0' + 合法 PKCS#7 DER` 文本，使用原始 `max_bytes`）。
///
/// 只调用核心函数一次、绝不递归调用包装器，避免大量 `0x30` 字节触发递归或
/// 近似 O(n²) 路径；`0x30` 同时是 ASCII `'0'` 与 DER SEQUENCE tag，合法 DER
/// 在核心阶段即返回 `Valid`，不会被前缀检查误伤。
fn classify_raw_pkcs7(bytes: &[u8], max_bytes: usize) -> RawPkcs7Classification<'_> {
    let core = classify_raw_pkcs7_core(bytes, max_bytes);
    if matches!(core, RawPkcs7Classification::Invalid(_))
        && bytes.first() == Some(&b'0')
        && bytes.len() > 1
        && bytes[1] == 0x30
        && matches!(
            classify_raw_pkcs7_core(&bytes[1..], max_bytes),
            RawPkcs7Classification::Valid(_)
        )
    {
        return RawPkcs7Classification::NotCms;
    }
    core
}

fn classify_normalized_der(der: Vec<u8>) -> Pkcs7PayloadKind {
    match cms_content_info_kind(&der) {
        Some(CmsContentKind::SignedData) => match signed_data_embedding(&der) {
            Some(true) => Pkcs7PayloadKind::Opaque(der),
            Some(false) => Pkcs7PayloadKind::Detached(der),
            None => Pkcs7PayloadKind::Invalid(
                "signature data is not a structurally valid PKCS#7 SignedData".to_string(),
            ),
        },
        Some(CmsContentKind::EnvelopedData) => Pkcs7PayloadKind::Enveloped,
        // 未知/非 CMS ContentInfo 结构必须 fail-closed，不能降级为结构上已证明 detached。
        None => Pkcs7PayloadKind::Invalid(
            "signature data is not a supported PKCS#7 ContentInfo (signed-data/enveloped-data)"
                .to_string(),
        ),
    }
}

fn classify_pkcs7_mime_entity(entity: &MimeEntity<'_>, max_bytes: usize) -> Pkcs7PayloadKind {
    match decode_pkcs7_entity_with_limit(entity, max_bytes) {
        Ok(Some(der)) => match cms_content_info_kind(&der) {
            Some(CmsContentKind::SignedData) => match signed_data_embedding(&der) {
                Some(true) => Pkcs7PayloadKind::Opaque(der),
                Some(false) => Pkcs7PayloadKind::Detached(der),
                None => Pkcs7PayloadKind::Invalid(
                    "MIME-wrapped signature is not a structurally valid PKCS#7 SignedData"
                        .to_string(),
                ),
            },
            Some(CmsContentKind::EnvelopedData) => Pkcs7PayloadKind::Enveloped,
            // 不能信任伪造的 MIME `smime-type` 参数；只按 DER OID 结构判定。
            None => Pkcs7PayloadKind::Invalid(
                "MIME-wrapped signature is not a supported PKCS#7 ContentInfo (signed-data/enveloped-data)"
                    .to_string(),
            ),
        },
        Ok(None) => Pkcs7PayloadKind::Oversized,
        Err(message) => Pkcs7PayloadKind::Invalid(message),
    }
}

/// 尺寸受检的顶层 PKCS#7 分类：支持裸 DER/base64 或 `application/pkcs7-mime` 包封。
///
/// 所有复制/解码/规范化都在 `max_bytes` 检查之后；Oversized 不会被压成 `Detached`。
pub(crate) fn classify_top_level_pkcs7_payload(bytes: &[u8], max_bytes: usize) -> Pkcs7PayloadKind {
    if looks_like_mime(bytes) {
        if let Ok(entity) = parse_entity(bytes) {
            let (mime, _params) = entity_content_type(&entity);
            if mime == "application/pkcs7-mime" || mime == "application/x-pkcs7-mime" {
                return classify_pkcs7_mime_entity(&entity, max_bytes);
            }
        }
    }
    match normalize_der_bytes(bytes, max_bytes) {
        Ok(der) => classify_normalized_der(der),
        Err(DerNormalizeError::Oversized) => Pkcs7PayloadKind::Oversized,
        Err(DerNormalizeError::Invalid(message)) => Pkcs7PayloadKind::Invalid(message),
    }
}

/// 若 `bytes` 是内嵌内容的 opaque signedData，返回规范化后的 DER；detached/畸形/超限返回 `None`。
#[cfg(test)]
pub(crate) fn opaque_signed_data_der(bytes: &[u8]) -> Option<Vec<u8>> {
    let der = normalize_der_bytes(bytes, MAX_MIME_TOTAL_BYTES).ok()?;
    (signed_data_embedding(&der) == Some(true)).then_some(der)
}

fn normalize_der_bytes(
    bytes: &[u8],
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, DerNormalizeError> {
    if bytes.is_empty() {
        return Err(DerNormalizeError::Invalid(
            "signature data is empty".to_string(),
        ));
    }
    if bytes.first() == Some(&0x30) {
        if bytes.len() > max_bytes {
            return Err(DerNormalizeError::Oversized);
        }
        return Ok(bytes.to_vec());
    }
    let Some(first) = bytes.iter().find(|byte| !byte.is_ascii_whitespace()) else {
        return Err(DerNormalizeError::Invalid(
            "signature data is empty".to_string(),
        ));
    };
    if *first == 0x30 {
        let cleaned_len = bytes
            .iter()
            .filter(|byte| !byte.is_ascii_whitespace())
            .count();
        if cleaned_len > max_bytes {
            return Err(DerNormalizeError::Oversized);
        }
        let cleaned: Vec<u8> = bytes
            .iter()
            .copied()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        return Ok(cleaned);
    }
    let estimate = base64_decoded_len_estimate(bytes);
    if estimate > max_bytes {
        return Err(DerNormalizeError::Oversized);
    }
    let decoded = decode_base64_loose(bytes).map_err(|_| {
        DerNormalizeError::Invalid("signature data is not valid DER PKCS#7".to_string())
    })?;
    if decoded.len() > max_bytes {
        return Err(DerNormalizeError::Oversized);
    }
    if decoded.first() == Some(&0x30) {
        Ok(decoded)
    } else {
        Err(DerNormalizeError::Invalid(
            "signature data is not DER PKCS#7".to_string(),
        ))
    }
}

fn normalize_der_vec(
    bytes: Vec<u8>,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, DerNormalizeError> {
    if bytes.is_empty() {
        return Err(DerNormalizeError::Invalid(
            "signature data is empty".to_string(),
        ));
    }
    if bytes.first() == Some(&0x30) && bytes.len() <= max_bytes {
        return Ok(bytes);
    }
    normalize_der_bytes(&bytes, max_bytes)
}

/// 用候选原文（如本地正文原样、CRLF、LF 变体）验证 detached `smime.p7s`（DER）。
///
/// 不把失败/未验证标成 valid：
/// - 任一候选验证通过 → `Valid`；
/// - 提供了候选但全部失败 → `Invalid`；
/// - 没有候选原文/输入畸形/配置错误 → `Unverified`。
///
/// 无论成功与否都会尽力从签名中提取签名者证书的 subject/issuer/email。
pub fn verify_detached_p7s_candidates(
    sig_der: &[u8],
    candidates: &[Vec<u8>],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> VerifyOutcome {
    let refs: Vec<&[u8]> = candidates.iter().map(Vec::as_slice).collect();
    verify_detached_p7s_slices(sig_der, &refs, config, runner)
}

fn verify_detached_p7s_slices(
    sig_der: &[u8],
    candidates: &[&[u8]],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> VerifyOutcome {
    let der = match normalize_der_bytes(sig_der, MAX_MIME_TOTAL_BYTES) {
        Ok(der) => der,
        Err(DerNormalizeError::Oversized) => {
            return VerifyOutcome::error(
                SmimeVerifyStatus::Unverified,
                format!("S/MIME signature exceeds size limit ({MAX_MIME_TOTAL_BYTES} bytes)"),
            )
        }
        Err(DerNormalizeError::Invalid(message)) => {
            return VerifyOutcome::error(SmimeVerifyStatus::Unverified, message)
        }
    };
    #[cfg(windows)]
    if config.pfx_path.is_none() {
        return crate::smime_windows::verify_detached_slices_native(&der, candidates, config);
    }
    let signer = extract_signer_info(&der, runner);

    let workspace = match TempWorkspace::new("smime-verify") {
        Ok(workspace) => workspace,
        Err(err) => {
            return VerifyOutcome {
                signer,
                ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, err.to_string())
            }
        }
    };
    let sig_path = match workspace.write_file("sig.der", &der) {
        Ok(path) => path,
        Err(err) => {
            return VerifyOutcome {
                signer,
                ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, err.to_string())
            }
        }
    };
    let sig_str = match path_to_string(&sig_path, "signature") {
        Ok(value) => value,
        Err(err) => {
            return VerifyOutcome {
                signer,
                ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, err.to_string())
            }
        }
    };
    let (trust_args, no_ca_warning) = match trust_arguments(config) {
        Ok(args) => args,
        Err(message) => {
            return VerifyOutcome {
                signer,
                ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, message)
            }
        }
    };

    if candidates.is_empty() {
        return VerifyOutcome {
            status: SmimeVerifyStatus::Unverified,
            signer,
            warning: Some(
                "original signed content is not available; detached signature was not verified"
                    .to_string(),
            ),
            error: None,
        };
    }

    let mut last_diagnostic = String::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let content_path = match workspace.write_file(&format!("content-{index}.bin"), candidate) {
            Ok(path) => path,
            Err(err) => {
                return VerifyOutcome {
                    signer,
                    ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, err.to_string())
                }
            }
        };
        let content_str = match path_to_string(&content_path, "content") {
            Ok(value) => value,
            Err(err) => {
                return VerifyOutcome {
                    signer,
                    ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, err.to_string())
                }
            }
        };
        let out_path = workspace.path(&format!("verified-{index}.out"));
        let out_str = match path_to_string(&out_path, "verify output") {
            Ok(value) => value,
            Err(err) => {
                return VerifyOutcome {
                    signer,
                    ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, err.to_string())
                }
            }
        };
        let mut args = vec![
            "cms".to_string(),
            "-verify".to_string(),
            "-binary".to_string(),
            "-inform".to_string(),
            "DER".to_string(),
            "-in".to_string(),
            sig_str.clone(),
            "-content".to_string(),
            content_str,
            "-out".to_string(),
            out_str,
        ];
        args.extend(trust_args.iter().cloned());
        let output = match runner.run("openssl", &args, &[], None, OPENSSL_TIMEOUT) {
            Ok(output) => output,
            Err(err) => {
                return VerifyOutcome {
                    signer,
                    ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, err.to_string())
                }
            }
        };
        if output.success {
            let _ = tighten_file_permissions(&out_path);
            return VerifyOutcome {
                status: SmimeVerifyStatus::Valid,
                signer,
                warning: no_ca_warning,
                error: None,
            };
        }
        last_diagnostic = sanitize_diagnostic(&output.stderr, &[]);
    }

    let detail = if last_diagnostic.is_empty() {
        "openssl cms -verify failed".to_string()
    } else {
        last_diagnostic
    };
    VerifyOutcome {
        status: SmimeVerifyStatus::Invalid,
        signer,
        warning: None,
        error: Some(format!("detached signature verification failed: {detail}")),
    }
}

/// 用单个候选原文验证 detached `smime.p7s`（DER）；`None` 表示没有原文可验证。
#[cfg(test)]
pub fn verify_detached_p7s(
    sig_der: &[u8],
    candidate_content: Option<&[u8]>,
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> VerifyOutcome {
    match candidate_content {
        Some(content) => {
            verify_detached_p7s_candidates(sig_der, &[content.to_vec()], config, runner)
        }
        None => verify_detached_p7s_candidates(sig_der, &[], config, runner),
    }
}

pub(crate) struct OpaqueVerify {
    pub(crate) outcome: VerifyOutcome,
    pub(crate) content: Option<Vec<u8>>,
}

pub(crate) fn verify_opaque_signed_data(
    der: &[u8],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> OpaqueVerify {
    #[cfg(windows)]
    if config.pfx_path.is_none() {
        return crate::smime_windows::verify_opaque_native(der, config);
    }
    let signer = extract_signer_info(der, runner);
    let workspace = match TempWorkspace::new("smime-opaque") {
        Ok(workspace) => workspace,
        Err(err) => {
            return OpaqueVerify {
                outcome: VerifyOutcome {
                    signer,
                    ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, err.to_string())
                },
                content: None,
            }
        }
    };
    let sig_path = match workspace.write_file("sig.der", der) {
        Ok(path) => path,
        Err(err) => {
            return OpaqueVerify {
                outcome: VerifyOutcome {
                    signer,
                    ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, err.to_string())
                },
                content: None,
            }
        }
    };
    let sig_str = match path_to_string(&sig_path, "signature") {
        Ok(value) => value,
        Err(err) => {
            return OpaqueVerify {
                outcome: VerifyOutcome {
                    signer,
                    ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, err.to_string())
                },
                content: None,
            }
        }
    };

    let has_ca = config.ca_file.is_some();
    let (trust_args, no_ca_warning) = match trust_arguments(config) {
        Ok(args) => args,
        Err(message) => {
            return OpaqueVerify {
                outcome: VerifyOutcome {
                    signer,
                    ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, message)
                },
                content: None,
            }
        }
    };

    let run_verify = |out_name: &str,
                      extra: &[String]|
     -> std::result::Result<(bool, Option<Vec<u8>>, String), Error> {
        let out_path = workspace.path(out_name);
        let out_str = path_to_string(&out_path, "verify output")?;
        let mut args = vec![
            "cms".to_string(),
            "-verify".to_string(),
            "-binary".to_string(),
            "-inform".to_string(),
            "DER".to_string(),
            "-in".to_string(),
            sig_str.clone(),
            "-out".to_string(),
            out_str,
        ];
        args.extend(extra.iter().cloned());
        let output = runner.run("openssl", &args, &[], None, OPENSSL_TIMEOUT)?;
        if output.success {
            let _ = tighten_file_permissions(&out_path);
            let content = fs::read(&out_path).ok();
            Ok((true, content, String::new()))
        } else {
            Ok((false, None, sanitize_diagnostic(&output.stderr, &[])))
        }
    };

    let primary = match run_verify("verified.out", &trust_args) {
        Ok(result) => result,
        Err(err) => {
            return OpaqueVerify {
                outcome: VerifyOutcome {
                    signer,
                    ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, err.to_string())
                },
                content: None,
            }
        }
    };
    if primary.0 {
        return OpaqueVerify {
            outcome: VerifyOutcome {
                status: SmimeVerifyStatus::Valid,
                signer,
                warning: no_ca_warning,
                error: None,
            },
            content: primary.1,
        };
    }

    let primary_diag = if primary.2.is_empty() {
        "openssl cms -verify failed".to_string()
    } else {
        primary.2
    };

    if has_ca {
        // 证书链校验失败时用 -noverify 再试一次，以便仍能展示解密后的内层正文。
        let noverify = vec!["-noverify".to_string()];
        match run_verify("verified-noverify.out", &noverify) {
            Ok((true, content, _)) => OpaqueVerify {
                outcome: VerifyOutcome {
                    status: SmimeVerifyStatus::Invalid,
                    signer,
                    warning: Some(
                        "signed content extracted with -noverify; certificate chain verification failed"
                            .to_string(),
                    ),
                    error: Some(format!(
                        "certificate chain verification failed: {primary_diag}"
                    )),
                },
                content,
            },
            Ok((false, _, fallback_diag)) => {
                let detail = if fallback_diag.is_empty() {
                    primary_diag
                } else {
                    format!("{primary_diag}; without chain verification: {fallback_diag}")
                };
                OpaqueVerify {
                    outcome: VerifyOutcome {
                        status: SmimeVerifyStatus::Invalid,
                        signer,
                        warning: None,
                        error: Some(format!("signature verification failed: {detail}")),
                    },
                    content: None,
                }
            }
            Err(err) => OpaqueVerify {
                outcome: VerifyOutcome {
                    signer,
                    ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, err.to_string())
                },
                content: None,
            },
        }
    } else {
        OpaqueVerify {
            outcome: VerifyOutcome {
                status: SmimeVerifyStatus::Invalid,
                signer,
                warning: None,
                error: Some(format!("signature verification failed: {primary_diag}")),
            },
            content: None,
        }
    }
}

// ---------------------------------------------------------------------------
// MIME 解析 / 解码
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct MimeEntity<'a> {
    headers: Vec<(String, String)>,
    body: &'a [u8],
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn split_header_body(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let crlf = find_bytes(bytes, b"\r\n\r\n").map(|index| (index, 4));
    let lf = find_bytes(bytes, b"\n\n").map(|index| (index, 2));
    let (index, sep_len) = match (crlf, lf) {
        (Some(a), Some(b)) => {
            if a.0 <= b.0 {
                a
            } else {
                b
            }
        }
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    Some((&bytes[..index], &bytes[index + sep_len..]))
}

fn header_name(line: &str) -> Option<&str> {
    let (name, _) = line.split_once(':')?;
    let name = name.trim();
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return None;
    }
    Some(name)
}

fn sniff_mime_headers(raw: &[u8]) -> bool {
    if raw.iter().take(4096).any(|byte| *byte == 0) {
        return false;
    }
    let mut first = true;
    let mut pos = 0;
    while pos < raw.len() {
        let (line, next) = line_slice(raw, pos);
        if line.iter().all(|byte| byte.is_ascii_whitespace()) {
            break;
        }
        if matches!(line.first(), Some(b' ' | b'\t')) {
            if first {
                return false;
            }
            pos = next;
            continue;
        }
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            if first {
                return false;
            }
            pos = next;
            continue;
        };
        let raw_name = &line[..colon];
        let mut start = 0;
        while start < raw_name.len() && raw_name[start].is_ascii_whitespace() {
            start += 1;
        }
        let mut end = raw_name.len();
        while end > start && raw_name[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        let name = &raw_name[start..end];
        if name.is_empty()
            || !name
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_')
        {
            if first {
                return false;
            }
            pos = next;
            continue;
        }
        first = false;
        const KNOWN: [&[u8]; 6] = [
            b"content-type",
            b"mime-version",
            b"content-transfer-encoding",
            b"content-disposition",
            b"content-id",
            b"content-description",
        ];
        if KNOWN
            .iter()
            .any(|known| name.len() == known.len() && name.eq_ignore_ascii_case(known))
        {
            return true;
        }
        pos = next;
    }
    false
}

/// 内容是否看起来像 MIME（头部块含 Content-Type / MIME-Version 等字段）。
pub fn looks_like_mime(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let header_bytes = match split_header_body(bytes) {
        Some((headers, _)) => headers,
        None => bytes,
    };
    sniff_mime_headers(header_bytes)
}

fn parse_headers(raw: &[u8]) -> std::result::Result<Vec<(String, String)>, String> {
    if raw.contains(&0) {
        return Err("MIME headers contain a NUL byte".to_string());
    }
    let text = String::from_utf8_lossy(raw);
    let mut headers: Vec<(String, String)> = Vec::new();
    for (index, line) in text.split('\n').enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            let Some((_, value)) = headers.last_mut() else {
                return Err(format!(
                    "MIME header continuation line without preceding header (line {})",
                    index + 1
                ));
            };
            let continuation = line.trim();
            if !continuation.is_empty() {
                if !value.is_empty() {
                    value.push(' ');
                }
                value.push_str(continuation);
            }
        } else {
            let Some(name) = header_name(line) else {
                return Err(format!("malformed MIME header line {}", index + 1));
            };
            let (_, value) = line.split_once(':').unwrap_or((line, ""));
            headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Ok(headers)
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let lower = name.to_ascii_lowercase();
    headers
        .iter()
        .find(|(key, _)| *key == lower)
        .map(|(_, value)| value.as_str())
}

fn parse_entity<'a>(bytes: &'a [u8]) -> std::result::Result<MimeEntity<'a>, String> {
    if looks_like_mime(bytes) {
        let (header_bytes, body) = match split_header_body(bytes) {
            Some((headers, body)) => (headers, body),
            None => (bytes, &[][..]),
        };
        let headers = parse_headers(header_bytes)?;
        Ok(MimeEntity { headers, body })
    } else {
        Ok(MimeEntity {
            headers: Vec::new(),
            body: bytes,
        })
    }
}

/// 解析 `Content-Type` 值：返回小写 mime 与参数表（参数名小写，去掉引号）。
pub fn parse_content_type(value: &str) -> (String, Vec<(String, String)>) {
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            ';' if !in_quotes => {
                segments.push(current.clone());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    segments.push(current);

    let mime = segments
        .first()
        .map(|segment| segment.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let mut params = Vec::new();
    for segment in segments.iter().skip(1) {
        if let Some((key, value)) = segment.split_once('=') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            let value = if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
                unescape_quoted(&value[1..value.len() - 1])
            } else {
                value.to_string()
            };
            if !key.is_empty() {
                params.push((key, value));
            }
        }
    }
    (mime, params)
}

fn unescape_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn param_value<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let lower = name.to_ascii_lowercase();
    params
        .iter()
        .find(|(key, _)| *key == lower)
        .map(|(_, value)| value.as_str())
}

/// 按字节跳过 ASCII whitespace 的宽松 Base64 解码：
/// 不做 UTF-8 lossy 转换，也不构造过滤后的 owned 副本。
fn decode_base64_loose(input: &[u8]) -> std::result::Result<Vec<u8>, String> {
    const STANDARD: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
    const NO_PAD: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD_NO_PAD;

    let mut out = Vec::new();
    let mut quad = [0u8; 4];
    let mut qlen = 0usize;
    let mut finished_padding = false;
    let mut buffer = [0u8; 3];
    for &byte in input {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if finished_padding {
            return Err("invalid base64: data after padding".to_string());
        }
        quad[qlen] = byte;
        qlen += 1;
        if qlen == 4 {
            let decoded = if quad[3] == b'=' {
                if quad[2] == b'=' {
                    NO_PAD
                        .decode_slice(&quad[..2], &mut buffer)
                        .map_err(|err| format!("invalid base64: {err}"))?
                } else {
                    NO_PAD
                        .decode_slice(&quad[..3], &mut buffer)
                        .map_err(|err| format!("invalid base64: {err}"))?
                }
            } else if quad.contains(&b'=') {
                return Err("invalid base64: misplaced padding".to_string());
            } else {
                STANDARD
                    .decode_slice(&quad[..4], &mut buffer)
                    .map_err(|err| format!("invalid base64: {err}"))?
            };
            out.extend_from_slice(&buffer[..decoded]);
            if quad[3] == b'=' {
                finished_padding = true;
            }
            qlen = 0;
        }
    }
    if qlen == 0 {
        return Ok(out);
    }
    let mut end = qlen;
    while end > 0 && quad[end - 1] == b'=' {
        end -= 1;
    }
    if end == 0 {
        return Ok(out);
    }
    if end == 1 {
        return Err("invalid base64: invalid length".to_string());
    }
    let decoded = NO_PAD
        .decode_slice(&quad[..end], &mut buffer)
        .map_err(|err| format!("invalid base64: {err}"))?;
    out.extend_from_slice(&buffer[..decoded]);
    Ok(out)
}

/// 无分配精确计算 Base64 解码输出字节数（跳过 ASCII whitespace，扣掉尾部 padding）。
fn base64_decoded_len_estimate(body: &[u8]) -> usize {
    let mut non_ws = 0usize;
    let mut trailing_padding = 0usize;
    for &byte in body {
        if byte.is_ascii_whitespace() {
            continue;
        }
        non_ws = non_ws.saturating_add(1);
        if byte == b'=' {
            trailing_padding = trailing_padding.saturating_add(1);
        } else {
            trailing_padding = 0;
        }
    }
    let data = non_ws.saturating_sub(trailing_padding);
    let groups = data / 4;
    let remainder = data % 4;
    groups.saturating_mul(3).saturating_add(match remainder {
        0 | 1 => 0,
        2 => 1,
        _ => 2,
    })
}

/// 无分配精确计算 Quoted-Printable 解码输出字节数（`=XX` 计 1 字节，软换行计 0）。
fn quoted_printable_decoded_len(input: &[u8]) -> usize {
    let mut len = 0usize;
    let mut index = 0usize;
    while index < input.len() {
        let byte = input[index];
        if byte == b'=' {
            if index + 1 < input.len() && input[index + 1] == b'\n' {
                index += 2;
                continue;
            }
            if index + 2 < input.len() && input[index + 1] == b'\r' && input[index + 2] == b'\n' {
                index += 3;
                continue;
            }
            if index + 2 < input.len()
                && hex_value(input[index + 1]).is_some()
                && hex_value(input[index + 2]).is_some()
            {
                len = len.saturating_add(1);
                index += 3;
                continue;
            }
            len = len.saturating_add(1);
            index += 1;
        } else {
            len = len.saturating_add(1);
            index += 1;
        }
    }
    len
}

fn decode_quoted_printable(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(quoted_printable_decoded_len(input));
    let mut index = 0;
    while index < input.len() {
        let byte = input[index];
        if byte == b'=' {
            // 软换行：=\r\n 或 =\n
            if index + 1 < input.len() && input[index + 1] == b'\n' {
                index += 2;
                continue;
            }
            if index + 2 < input.len() && input[index + 1] == b'\r' && input[index + 2] == b'\n' {
                index += 3;
                continue;
            }
            if index + 2 < input.len() {
                if let (Some(high), Some(low)) =
                    (hex_value(input[index + 1]), hex_value(input[index + 2]))
                {
                    out.push((high << 4) | low);
                    index += 3;
                    continue;
                }
            }
            out.push(byte);
            index += 1;
        } else {
            out.push(byte);
            index += 1;
        }
    }
    out
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_cte(body: &[u8], encoding: Option<&str>) -> std::result::Result<Vec<u8>, String> {
    let encoding = encoding
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match encoding.as_str() {
        "" | "7bit" | "8bit" | "binary" => Ok(body.to_vec()),
        "base64" => decode_base64_loose(body),
        "quoted-printable" => Ok(decode_quoted_printable(body)),
        other => Err(format!("unsupported Content-Transfer-Encoding: {other}")),
    }
}

fn normalize_charset(charset: Option<&str>) -> String {
    charset
        .map(|value| value.trim().trim_matches('"').to_ascii_lowercase())
        .unwrap_or_default()
}

fn utf8_lossy_output_len(bytes: &[u8]) -> usize {
    let mut len = 0usize;
    for chunk in bytes.utf8_chunks() {
        len = len.saturating_add(chunk.valid().len());
        if !chunk.invalid().is_empty() {
            // 每个非法序列由一个 U+FFFD 替代，UTF-8 编码为 3 字节。
            len = len.saturating_add(3);
        }
    }
    len
}

/// 预计算 `decode_charset` 输出 String 的 UTF-8 字节长度（不分配 String）。
fn decoded_charset_utf8_len(bytes: &[u8], charset: Option<&str>) -> usize {
    let charset = normalize_charset(charset);
    match charset.as_str() {
        "iso-8859-1" | "latin1" | "latin-1" | "iso8859-1" => {
            bytes.iter().fold(0usize, |len, byte| {
                len.saturating_add(if *byte < 0x80 { 1 } else { 2 })
            })
        }
        "windows-1252" | "cp1252" => bytes.iter().fold(0usize, |len, byte| {
            let char_len = match byte {
                0x80 | 0x91..=0x97 => 3,
                other if *other < 0x80 => 1,
                _ => 2,
            };
            len.saturating_add(char_len)
        }),
        // utf-8 / us-ascii / 未知 charset：合法 UTF-8 精确等于原始长度，
        // 非法序列按 from_utf8_lossy 的替换结果累计。
        _ => utf8_lossy_output_len(bytes),
    }
}

fn decode_charset(bytes: &[u8], charset: Option<&str>) -> String {
    let charset = normalize_charset(charset);
    match charset.as_str() {
        "iso-8859-1" | "latin1" | "latin-1" | "iso8859-1" => {
            bytes.iter().map(|byte| *byte as char).collect()
        }
        "windows-1252" | "cp1252" => bytes
            .iter()
            .map(|byte| match byte {
                0x80 => '\u{20AC}',
                0x91 => '\u{2018}',
                0x92 => '\u{2019}',
                0x93 => '\u{201C}',
                0x94 => '\u{201D}',
                0x95 => '\u{2022}',
                0x96 => '\u{2013}',
                0x97 => '\u{2014}',
                other => *other as char,
            })
            .collect(),
        // utf-8 / us-ascii / 未知 charset：lossy 解码，不 panic。
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn starts_with_ignore_ascii_case(value: &str, prefix: &[u8]) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= prefix.len()
        && bytes[..prefix.len()]
            .iter()
            .zip(prefix)
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
}

fn match_html_entity(rest: &str) -> Option<(&'static str, usize)> {
    const ENTITIES: [(&str, &str); 7] = [
        ("&nbsp;", " "),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&apos;", "'"),
        ("&amp;", "&"),
    ];
    ENTITIES.iter().find_map(|(entity, replacement)| {
        rest.strip_prefix(entity)
            .map(|_| (*replacement, entity.len()))
    })
}

/// 单遍 HTML 去标签与实体替换；超过 `max_len` 字节时返回 `None`，不产生整串中间副本。
fn html_to_text_with_limit(html: &str, max_len: usize) -> Option<String> {
    let mut out = String::with_capacity(html.len().min(max_len));
    let bytes = html.as_bytes();
    let mut index = 0usize;
    let mut in_tag = false;
    let mut tag_start = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_tag {
            if byte == b'>' {
                let tag = html[tag_start..index].trim();
                if starts_with_ignore_ascii_case(tag, b"br")
                    || starts_with_ignore_ascii_case(tag, b"/p")
                    || starts_with_ignore_ascii_case(tag, b"/div")
                    || starts_with_ignore_ascii_case(tag, b"/tr")
                    || starts_with_ignore_ascii_case(tag, b"/li")
                    || starts_with_ignore_ascii_case(tag, b"hr")
                {
                    if out.len().saturating_add(1) > max_len {
                        return None;
                    }
                    out.push('\n');
                }
                in_tag = false;
                index += 1;
            } else {
                index += 1;
            }
        } else if byte == b'<' {
            in_tag = true;
            tag_start = index + 1;
            index += 1;
        } else if byte == b'&' {
            if let Some((replacement, consumed)) = match_html_entity(&html[index..]) {
                if out.len().saturating_add(replacement.len()) > max_len {
                    return None;
                }
                out.push_str(replacement);
                index += consumed;
            } else {
                if out.len().saturating_add(1) > max_len {
                    return None;
                }
                out.push('&');
                index += 1;
            }
        } else {
            let start = index;
            while index < bytes.len() && bytes[index] != b'<' && bytes[index] != b'&' {
                index += 1;
            }
            let chunk = &html[start..index];
            if out.len().saturating_add(chunk.len()) > max_len {
                return None;
            }
            out.push_str(chunk);
        }
    }
    Some(out)
}

/// 极简 HTML 去标签（保留基本换行与常见实体），保证不丢正文、不 panic。
pub fn html_to_text(html: &str) -> String {
    html_to_text_with_limit(html, usize::MAX)
        .expect("unlimited html_to_text output cannot exceed usize::MAX bytes")
}

fn trim_ascii_ws_end(mut line: &[u8]) -> &[u8] {
    while matches!(line.last(), Some(b' ' | b'\t' | b'\r')) {
        line = &line[..line.len() - 1];
    }
    line
}

fn line_slice(body: &[u8], start: usize) -> (&[u8], usize) {
    let end = body[start..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|offset| start + offset)
        .unwrap_or(body.len());
    let next = if end < body.len() { end + 1 } else { end };
    let mut line = &body[start..end];
    if line.ends_with(b"\r") {
        line = &line[..line.len() - 1];
    }
    (line, next)
}

fn strip_line_ending_slice(mut slice: &[u8]) -> &[u8] {
    if slice.ends_with(b"\r\n") {
        slice = &slice[..slice.len() - 2];
    } else if slice.ends_with(b"\n") {
        slice = &slice[..slice.len() - 1];
    }
    slice
}

/// 惰性 multipart 扫描器：按需返回每个 part 的原始切片，不预先复制全部 part。
/// 调用方可按 part 逐个检查深度/数量/字节预算，超限时立即停止。
struct MultipartParts<'a> {
    body: &'a [u8],
    boundary: String,
    delimiter: Vec<u8>,
    closing: Vec<u8>,
    pos: usize,
    part_start: Option<usize>,
    saw_boundary: bool,
    saw_closing: bool,
    finished: bool,
}

impl<'a> MultipartParts<'a> {
    fn new(body: &'a [u8], boundary: &str) -> Self {
        Self {
            body,
            boundary: boundary.to_string(),
            delimiter: format!("--{boundary}").into_bytes(),
            closing: format!("--{boundary}--").into_bytes(),
            pos: 0,
            part_start: None,
            saw_boundary: false,
            saw_closing: false,
            finished: false,
        }
    }

    fn next_part(&mut self) -> Option<&'a [u8]> {
        if self.finished {
            return None;
        }
        while self.pos < self.body.len() {
            let line_start = self.pos;
            let (line, next) = line_slice(self.body, self.pos);
            let trimmed_line = trim_ascii_ws_end(line);
            if trimmed_line == self.delimiter.as_slice() {
                self.saw_boundary = true;
                let yielded = self
                    .part_start
                    .take()
                    .map(|start| strip_line_ending_slice(&self.body[start..line_start]));
                self.part_start = Some(next);
                self.pos = next;
                if yielded.is_some() {
                    return yielded;
                }
                continue;
            }
            if trimmed_line == self.closing.as_slice() {
                self.saw_boundary = true;
                self.saw_closing = true;
                self.finished = true;
                let yielded = self
                    .part_start
                    .take()
                    .map(|start| strip_line_ending_slice(&self.body[start..line_start]));
                self.pos = next;
                return yielded;
            }
            self.pos = next;
        }
        self.finished = true;
        None
    }

    fn status(&self) -> std::result::Result<(), String> {
        if self.boundary.is_empty() {
            return Err("multipart boundary is empty".to_string());
        }
        if !self.saw_boundary {
            return Err(format!("multipart boundary --{} not found", self.boundary));
        }
        if !self.saw_closing {
            return Err(format!(
                "multipart closing boundary --{}-- missing",
                self.boundary
            ));
        }
        Ok(())
    }
}

fn decode_body_text(entity: &MimeEntity) -> std::result::Result<String, String> {
    let content_type = header_value(&entity.headers, "content-type").unwrap_or("text/plain");
    let (_, params) = parse_content_type(content_type);
    let charset = param_value(&params, "charset");
    let encoding = header_value(&entity.headers, "content-transfer-encoding");
    let decoded = decode_cte(entity.body, encoding)?;
    Ok(decode_charset(&decoded, charset))
}

fn extract_entity_text(
    entity: &MimeEntity,
    depth: usize,
) -> std::result::Result<Option<String>, String> {
    if depth > MAX_MIME_DEPTH {
        return Err("MIME nesting too deep".to_string());
    }
    let content_type = header_value(&entity.headers, "content-type").unwrap_or("text/plain");
    let (mime, params) = parse_content_type(content_type);
    if mime.starts_with("multipart/") {
        let boundary = param_value(&params, "boundary")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("multipart entity ({mime}) missing boundary parameter"))?;
        let subtype = mime.trim_start_matches("multipart/");
        let child_type = |part: &MimeEntity| -> String {
            let value = header_value(&part.headers, "content-type").unwrap_or("text/plain");
            parse_content_type(value).0
        };
        let is_signature_part = |part: &MimeEntity| -> bool {
            matches!(
                child_type(part).as_str(),
                "application/pkcs7-signature"
                    | "application/x-pkcs7-signature"
                    | "application/pkcs7-mime"
                    | "application/x-pkcs7-mime"
            )
        };
        if subtype == "alternative" {
            let mut scanner = MultipartParts::new(entity.body, boundary);
            while let Some(raw) = scanner.next_part() {
                let part = parse_entity(raw)?;
                if child_type(&part) == "text/plain" {
                    let text = decode_body_text(&part)?;
                    if !text.is_empty() {
                        while scanner.next_part().is_some() {}
                        scanner.status()?;
                        return Ok(Some(text));
                    }
                }
            }
            scanner.status()?;
            let mut scanner = MultipartParts::new(entity.body, boundary);
            while let Some(raw) = scanner.next_part() {
                let part = parse_entity(raw)?;
                if child_type(&part) == "text/html" {
                    let text = html_to_text(&decode_body_text(&part)?);
                    if !text.is_empty() {
                        while scanner.next_part().is_some() {}
                        scanner.status()?;
                        return Ok(Some(text));
                    }
                }
            }
            scanner.status()?;
        }
        let mut fallback: Option<String> = None;
        let mut scanner = MultipartParts::new(entity.body, boundary);
        while let Some(raw) = scanner.next_part() {
            let part = parse_entity(raw)?;
            if is_signature_part(&part) {
                continue;
            }
            let ctype = child_type(&part);
            let text = if ctype == "text/plain" {
                Some(decode_body_text(&part)?)
            } else if ctype == "text/html" {
                Some(html_to_text(&decode_body_text(&part)?))
            } else if ctype.starts_with("multipart/") {
                extract_entity_text(&part, depth + 1)?
            } else {
                None
            };
            if let Some(text) = text {
                if !text.is_empty() {
                    while scanner.next_part().is_some() {}
                    scanner.status()?;
                    return Ok(Some(text));
                }
                if fallback.is_none() {
                    fallback = Some(text);
                }
            }
        }
        scanner.status()?;
        Ok(fallback)
    } else if mime == "text/plain" {
        Ok(Some(decode_body_text(entity)?))
    } else if mime == "text/html" {
        Ok(Some(html_to_text(&decode_body_text(entity)?)))
    } else {
        Ok(None)
    }
}

/// 解析 MIME 字节并选出正文（优先 text/plain，其次 text/html）。
#[allow(dead_code)] // 旧兼容辅助函数（保留供测试/后续调用）
pub fn parse_mime_body_text(bytes: &[u8]) -> std::result::Result<Option<String>, String> {
    let entity = parse_entity(bytes)?;
    extract_entity_text(&entity, 0)
}

#[allow(dead_code)] // 旧兼容辅助函数
pub(crate) fn body_text_from_content(bytes: &[u8]) -> std::result::Result<Option<String>, String> {
    if bytes.is_empty() {
        return Ok(None);
    }
    if looks_like_mime(bytes) {
        parse_mime_body_text(bytes)
    } else {
        Ok(Some(String::from_utf8_lossy(bytes).into_owned()))
    }
}

/// 借用输入切片返回 `multipart/signed` 的第一个（正文）与第二个（签名）part；
/// 扫描过程不复制 part body，调用方必须先检查预算再解码/验签。
fn parse_multipart_signed_parts<'data>(
    entity: &MimeEntity<'data>,
) -> std::result::Result<(&'data [u8], &'data [u8]), String> {
    let content_type = header_value(&entity.headers, "content-type").unwrap_or("");
    let (mime, params) = parse_content_type(content_type);
    if mime != "multipart/signed" {
        return Err(format!("expected multipart/signed, got {mime:?}"));
    }
    let boundary = param_value(&params, "boundary")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "multipart/signed missing boundary parameter".to_string())?;
    let mut scanner = MultipartParts::new(entity.body, boundary);
    let first = match scanner.next_part() {
        Some(part) => part,
        None => {
            scanner.status()?;
            return Err(
                "multipart/signed requires 2 parts (content + signature), got 0".to_string(),
            );
        }
    };
    let second = match scanner.next_part() {
        Some(part) => part,
        None => {
            scanner.status()?;
            return Err(
                "multipart/signed requires 2 parts (content + signature), got 1".to_string(),
            );
        }
    };
    while scanner.next_part().is_some() {}
    scanner.status()?;
    Ok((first, second))
}

/// 最多构造一个换行变体：原文以 CRLF 结尾时不再构造；否则仅追加一个 CRLF 变体。
fn signed_newline_variant(content: &[u8], remaining: usize) -> Option<Vec<u8>> {
    if content.ends_with(b"\r\n") {
        return None;
    }
    let len = content.len().checked_add(2)?;
    if len > remaining {
        return None;
    }
    let mut variant = Vec::with_capacity(len);
    variant.extend_from_slice(content);
    variant.extend_from_slice(b"\r\n");
    Some(variant)
}

// ---------------------------------------------------------------------------
// P15a：内层 MIME 树收集
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct InnerMimeLimits {
    max_depth: usize,
    max_parts: usize,
    max_total_bytes: usize,
}

impl Default for InnerMimeLimits {
    fn default() -> Self {
        Self {
            max_depth: MAX_MIME_DEPTH,
            max_parts: MAX_MIME_PARTS,
            max_total_bytes: MAX_MIME_TOTAL_BYTES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeafMode {
    Auto,
    Inline,
    Attachment,
}

fn push_inner_warning(inner: &mut InnerMime, message: impl Into<String>) {
    let message = message.into();
    if !inner.warnings.iter().any(|existing| existing == &message) {
        inner.warnings.push(message);
    }
}

fn append_inner_warnings(inner: &mut InnerMime, warnings: impl IntoIterator<Item = String>) {
    for warning in warnings {
        push_inner_warning(inner, warning);
    }
}

fn merge_inner_body(out: &mut InnerMime, temp: &mut InnerMime) {
    if out.html.is_none() {
        if let Some(html) = temp.html.take() {
            if is_non_whitespace_html(&html) {
                out.html = Some(html);
            }
        }
    }
    if out.text.is_none() {
        if let Some(text) = temp.text.take() {
            if !text.is_empty() {
                out.text = Some(text);
            }
        }
    }
}

fn parts_are_duplicate(left: &InnerPart, right: &InnerPart) -> bool {
    left.content_id == right.content_id
        && left.size == right.size
        && left.filename == right.filename
}

fn push_inner_part_dedup(out: &mut InnerMime, part: InnerPart, inline: bool) {
    let duplicate = if inline {
        out.inline_parts
            .iter()
            .any(|existing| parts_are_duplicate(existing, &part))
    } else {
        out.attachments
            .iter()
            .any(|existing| parts_are_duplicate(existing, &part))
    };
    if !duplicate {
        out.push_part(part, inline);
    }
}

fn take_inner_part_slot(
    inline_parts: &mut [Option<InnerPart>],
    attachments: &mut [Option<InnerPart>],
    slot: InnerPartSlot,
) -> Option<InnerPart> {
    if slot.inline {
        inline_parts.get_mut(slot.index).and_then(Option::take)
    } else {
        attachments.get_mut(slot.index).and_then(Option::take)
    }
}

/// 按 `src` 的原始 MIME 遍历顺序把 part 合并进 `out`；`dedup` 对同列表去重。
fn merge_inner_parts(out: &mut InnerMime, src: &mut InnerMime, dedup: bool) {
    let order = std::mem::take(&mut src.part_order);
    let mut inline_parts: Vec<Option<InnerPart>> = std::mem::take(&mut src.inline_parts)
        .into_iter()
        .map(Some)
        .collect();
    let mut attachments: Vec<Option<InnerPart>> = std::mem::take(&mut src.attachments)
        .into_iter()
        .map(Some)
        .collect();
    let mut slots = order;
    // 防御：手工构造的 part_order 可能遗漏条目，剩余 part 仍按原列表顺序合并。
    slots.extend((0..inline_parts.len()).map(|index| InnerPartSlot {
        inline: true,
        index,
    }));
    slots.extend((0..attachments.len()).map(|index| InnerPartSlot {
        inline: false,
        index,
    }));
    for slot in slots {
        let Some(part) = take_inner_part_slot(&mut inline_parts, &mut attachments, slot) else {
            continue;
        };
        if dedup {
            push_inner_part_dedup(out, part, slot.inline);
        } else {
            out.push_part(part, slot.inline);
        }
    }
}

/// 把 `src` 的全部 part 按原遍历顺序统一作为 inline 或普通附件合并进 `out`。
fn merge_inner_parts_as(out: &mut InnerMime, src: &mut InnerMime, inline: bool) {
    let order = std::mem::take(&mut src.part_order);
    let mut inline_parts: Vec<Option<InnerPart>> = std::mem::take(&mut src.inline_parts)
        .into_iter()
        .map(Some)
        .collect();
    let mut attachments: Vec<Option<InnerPart>> = std::mem::take(&mut src.attachments)
        .into_iter()
        .map(Some)
        .collect();
    if order.is_empty() {
        for part in inline_parts.into_iter().flatten() {
            out.push_part(part, inline);
        }
        for part in attachments.into_iter().flatten() {
            out.push_part(part, inline);
        }
        return;
    }
    for slot in order {
        if let Some(part) = take_inner_part_slot(&mut inline_parts, &mut attachments, slot) {
            out.push_part(part, inline);
        }
    }
    for part in inline_parts.into_iter().flatten() {
        out.push_part(part, inline);
    }
    for part in attachments.into_iter().flatten() {
        out.push_part(part, inline);
    }
}

fn entity_content_type(entity: &MimeEntity) -> (String, Vec<(String, String)>) {
    let value = header_value(&entity.headers, "content-type").unwrap_or("text/plain");
    parse_content_type(value)
}

fn entity_content_id(entity: &MimeEntity) -> Option<String> {
    header_value(&entity.headers, "content-id").and_then(normalize_content_id)
}

fn entity_disposition(entity: &MimeEntity) -> String {
    header_value(&entity.headers, "content-disposition")
        .map(|value| parse_content_type(value).0)
        .unwrap_or_default()
}

fn decode_filename_value(value: &str) -> Option<String> {
    let decoded = decode_rfc2047(value);
    let filename = decoded.trim();
    if filename.is_empty() {
        None
    } else {
        Some(filename.to_string())
    }
}

fn entity_filename(entity: &MimeEntity, params: &[(String, String)]) -> Option<String> {
    if let Some(disposition) = header_value(&entity.headers, "content-disposition") {
        let (_, disp_params) = parse_content_type(disposition);
        if let Some(filename) =
            param_value(&disp_params, "filename").or_else(|| param_value(&disp_params, "filename*"))
        {
            if let Some(filename) = decode_filename_value(filename) {
                return Some(filename);
            }
        }
    }
    param_value(params, "name").and_then(decode_filename_value)
}

fn multipart_scanner<'b>(
    entity: &'b MimeEntity,
    params: &[(String, String)],
    mime: &str,
) -> std::result::Result<MultipartParts<'b>, String> {
    let boundary = param_value(params, "boundary")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("multipart entity ({mime}) missing boundary parameter"))?;
    Ok(MultipartParts::new(entity.body, boundary))
}

fn raw_part_headers(raw: &[u8]) -> Option<Vec<(String, String)>> {
    let (header_bytes, _) = split_header_body(raw)?;
    parse_headers(header_bytes).ok()
}

fn raw_part_content_id(raw: &[u8]) -> Option<String> {
    let headers = raw_part_headers(raw)?;
    header_value(&headers, "content-id").and_then(normalize_content_id)
}

fn raw_part_mime(raw: &[u8]) -> String {
    let Some(headers) = raw_part_headers(raw) else {
        return "text/plain".to_string();
    };
    let value = header_value(&headers, "content-type").unwrap_or("text/plain");
    parse_content_type(value).0
}

fn estimate_decoded_len(body: &[u8], encoding: Option<&str>) -> usize {
    let encoding = encoding
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match encoding.as_str() {
        "base64" => base64_decoded_len_estimate(body),
        "quoted-printable" => quoted_printable_decoded_len(body),
        _ => body.len(),
    }
}

/// 在预算内解码 `application/pkcs7-mime` 的 body 并规范化 DER。
/// 超限时返回 `Ok(None)`，且不会在超限后继续解码/规范化或触发验签/解密。
fn decode_pkcs7_entity_with_limit(
    entity: &MimeEntity,
    max_bytes: usize,
) -> std::result::Result<Option<Vec<u8>>, String> {
    let encoding = header_value(&entity.headers, "content-transfer-encoding");
    let estimate = estimate_decoded_len(entity.body, encoding);
    if estimate > max_bytes {
        return Ok(None);
    }
    let raw = decode_cte(entity.body, encoding)?;
    if raw.len() > max_bytes {
        return Ok(None);
    }
    // 规范化前已限制输入 DER 大小；清理空白/base64 回退只会缩小或保持大小。
    let der = match normalize_der_vec(raw, max_bytes) {
        Ok(der) => der,
        Err(DerNormalizeError::Oversized) => return Ok(None),
        Err(DerNormalizeError::Invalid(message)) => return Err(message),
    };
    if der.len() > max_bytes {
        return Ok(None);
    }
    Ok(Some(der))
}

struct SignedInnerOutcome {
    verify: Option<VerifyOutcome>,
    parse_error: Option<String>,
}

struct InnerMimeParser<'a> {
    config: &'a SmimeConfig,
    runner: &'a dyn CommandRunner,
    limits: InnerMimeLimits,
    parts_seen: usize,
    total_bytes: usize,
    stopped: bool,
    warned_parts: bool,
    warned_bytes: bool,
    warned_depth: bool,
    verify: Option<VerifyOutcome>,
}

impl<'a> InnerMimeParser<'a> {
    fn new(
        config: &'a SmimeConfig,
        runner: &'a dyn CommandRunner,
        limits: InnerMimeLimits,
    ) -> Self {
        Self {
            config,
            runner,
            limits,
            parts_seen: 0,
            total_bytes: 0,
            stopped: false,
            warned_parts: false,
            warned_bytes: false,
            warned_depth: false,
            verify: None,
        }
    }

    fn note_depth_limit(&mut self, out: &mut InnerMime) {
        if !self.warned_depth {
            self.warned_depth = true;
            push_inner_warning(
                out,
                format!(
                    "MIME nesting exceeds depth limit ({}); nested parts were skipped",
                    self.limits.max_depth
                ),
            );
        }
    }

    fn enter_part(&mut self, out: &mut InnerMime, depth: usize) -> bool {
        if self.stopped {
            return false;
        }
        if depth > self.limits.max_depth {
            self.note_depth_limit(out);
            return false;
        }
        if self.parts_seen >= self.limits.max_parts {
            if !self.warned_parts {
                self.warned_parts = true;
                push_inner_warning(
                    out,
                    format!(
                        "MIME part limit ({}) exceeded; remaining parts were skipped",
                        self.limits.max_parts
                    ),
                );
            }
            self.stopped = true;
            return false;
        }
        self.parts_seen += 1;
        true
    }

    fn ensure_decoded_budget(&mut self, estimate: usize, out: &mut InnerMime) -> bool {
        if self.stopped {
            return false;
        }
        if self.total_bytes.saturating_add(estimate) > self.limits.max_total_bytes {
            self.note_byte_limit(out);
            return false;
        }
        true
    }

    fn charge_decoded(&mut self, actual: usize, out: &mut InnerMime) -> bool {
        if self.total_bytes.saturating_add(actual) > self.limits.max_total_bytes {
            self.note_byte_limit(out);
            return false;
        }
        self.total_bytes += actual;
        true
    }

    fn note_byte_limit(&mut self, out: &mut InnerMime) {
        if !self.warned_bytes {
            self.warned_bytes = true;
            push_inner_warning(
                out,
                format!(
                    "MIME content size limit ({} bytes) exceeded; remaining content was skipped",
                    self.limits.max_total_bytes
                ),
            );
        }
        self.stopped = true;
    }

    fn decode_entity_budget(
        &mut self,
        entity: &MimeEntity,
        out: &mut InnerMime,
    ) -> std::result::Result<Option<Vec<u8>>, String> {
        let encoding = header_value(&entity.headers, "content-transfer-encoding");
        let estimate = estimate_decoded_len(entity.body, encoding);
        if !self.ensure_decoded_budget(estimate, out) {
            return Ok(None);
        }
        let bytes = decode_cte(entity.body, encoding)?;
        if !self.charge_decoded(bytes.len(), out) {
            return Ok(None);
        }
        Ok(Some(bytes))
    }

    fn decode_text_entity_budget(
        &mut self,
        entity: &MimeEntity,
        charset: Option<&str>,
        out: &mut InnerMime,
    ) -> std::result::Result<Option<String>, String> {
        let encoding = header_value(&entity.headers, "content-transfer-encoding");
        let estimate = estimate_decoded_len(entity.body, encoding);
        if !self.ensure_decoded_budget(estimate, out) {
            return Ok(None);
        }
        let bytes = decode_cte(entity.body, encoding)?;
        // 字符集转换（lossy UTF-8、cp1252、latin1）可能膨胀 UTF-8 输出；
        // 在分配最终 String 前按精确输出长度检查并扣费。
        let final_len = decoded_charset_utf8_len(&bytes, charset);
        if !self.charge_decoded(final_len, out) {
            return Ok(None);
        }
        let text = decode_charset(&bytes, charset);
        debug_assert_eq!(text.len(), final_len);
        Ok(Some(text))
    }

    fn process_raw_text_bytes(
        &mut self,
        bytes: &[u8],
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        if bytes.is_empty() || self.stopped || out.text.is_some() {
            return Ok(());
        }
        let text = match std::str::from_utf8(bytes) {
            Ok(valid) => {
                // 合法 UTF-8：输出长度精确等于原始长度，不按 3 倍上界误拒。
                if !self.charge_decoded(valid.len(), out) {
                    return Ok(());
                }
                valid.to_owned()
            }
            Err(_) => {
                // 仅非法序列按 from_utf8_lossy 的实际替换长度计费。
                let final_len = utf8_lossy_output_len(bytes);
                if !self.charge_decoded(final_len, out) {
                    return Ok(());
                }
                String::from_utf8_lossy(bytes).into_owned()
            }
        };
        if !text.is_empty() {
            out.text = Some(text);
        }
        Ok(())
    }

    /// 由内层 MIME 推导旧兼容 `body_text`；克隆/HTML 去标签的驻留字节计入同一预算。
    fn derive_body_text(&mut self, inner: &mut InnerMime) -> Option<String> {
        let text_len = inner
            .text
            .as_ref()
            .filter(|text| !text.is_empty())
            .map(String::len);
        if let Some(len) = text_len {
            if !self.charge_decoded(len, inner) {
                return None;
            }
            return inner.text.clone();
        }
        let derived = inner.html.as_deref().map(|html| {
            let remaining = self.limits.max_total_bytes.saturating_sub(self.total_bytes);
            html_to_text_with_limit(html, remaining)
        });
        match derived {
            Some(Some(text)) => {
                self.total_bytes += text.len();
                Some(text)
            }
            Some(None) => {
                self.note_byte_limit(inner);
                None
            }
            None => None,
        }
    }

    fn decode_pkcs7_entity_budget(
        &mut self,
        entity: &MimeEntity,
        out: &mut InnerMime,
    ) -> std::result::Result<Option<Vec<u8>>, String> {
        if self.stopped {
            return Ok(None);
        }
        let remaining = self.limits.max_total_bytes.saturating_sub(self.total_bytes);
        match decode_pkcs7_entity_with_limit(entity, remaining)? {
            Some(der) => Ok(Some(der)),
            None => {
                self.note_byte_limit(out);
                Ok(None)
            }
        }
    }

    fn decode_signed_signature_part(
        &mut self,
        raw_signature_part: &[u8],
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<Option<Vec<u8>>, String> {
        if self.stopped {
            return Ok(None);
        }
        if !self.enter_part(out, depth) {
            return Ok(None);
        }
        // MIME 头是瞬态数据，不占用内容预算，但必须限制大小以避免无界分配。
        if looks_like_mime(raw_signature_part) {
            let headers = split_header_body(raw_signature_part)
                .map(|(headers, _)| headers)
                .unwrap_or(raw_signature_part);
            if headers.len() > MAX_SIGNATURE_HEADER_BYTES {
                self.parts_seen = self.parts_seen.saturating_sub(1);
                return Err(format!(
                    "signature part headers exceed size limit ({MAX_SIGNATURE_HEADER_BYTES} bytes)"
                ));
            }
        }
        let signature_entity = match parse_entity(raw_signature_part) {
            Ok(entity) => entity,
            Err(message) => {
                // 回退路径会重新扫描并计量该 part，此处撤销本次尝试计数。
                self.parts_seen = self.parts_seen.saturating_sub(1);
                return Err(message);
            }
        };
        let encoding = header_value(&signature_entity.headers, "content-transfer-encoding");
        let estimate = estimate_decoded_len(signature_entity.body, encoding);
        if !self.ensure_decoded_budget(estimate, out) {
            return Ok(None);
        }
        let sig_raw = match decode_cte(signature_entity.body, encoding) {
            Ok(raw) => raw,
            Err(message) => {
                self.parts_seen = self.parts_seen.saturating_sub(1);
                return Err(message);
            }
        };
        if sig_raw.len() > self.limits.max_total_bytes.saturating_sub(self.total_bytes) {
            self.note_byte_limit(out);
            return Ok(None);
        }
        let remaining = self.limits.max_total_bytes.saturating_sub(self.total_bytes);
        let sig_der = match normalize_der_vec(sig_raw, remaining) {
            Ok(der) => der,
            Err(DerNormalizeError::Oversized) => {
                self.note_byte_limit(out);
                return Ok(None);
            }
            Err(DerNormalizeError::Invalid(message)) => {
                self.parts_seen = self.parts_seen.saturating_sub(1);
                return Err(message);
            }
        };
        if !self.charge_decoded(sig_der.len(), out) {
            return Ok(None);
        }
        Ok(Some(sig_der))
    }

    fn verify_signed_detached(&self, content: &[u8], sig_der: &[u8]) -> VerifyOutcome {
        let remaining = self.limits.max_total_bytes.saturating_sub(self.total_bytes);
        let variant = signed_newline_variant(content, remaining);
        let mut candidates: Vec<&[u8]> = Vec::with_capacity(2);
        candidates.push(content);
        if let Some(variant) = variant.as_deref() {
            candidates.push(variant);
        }
        verify_detached_p7s_slices(sig_der, &candidates, self.config, self.runner)
    }

    fn process_multipart_signed_content(
        &mut self,
        entity: &MimeEntity,
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<SignedInnerOutcome, String> {
        let (content, raw_signature) = parse_multipart_signed_parts(entity)?;
        let sig_der = match self.decode_signed_signature_part(raw_signature, depth + 1, out)? {
            Some(sig_der) => sig_der,
            None => {
                return Ok(SignedInnerOutcome {
                    verify: None,
                    parse_error: None,
                })
            }
        };
        if !self.enter_part(out, depth + 1) {
            return Ok(SignedInnerOutcome {
                verify: None,
                parse_error: None,
            });
        }
        let parsed = self.parse_bytes_as_mime_entered(content, depth + 1, out);
        if self.stopped {
            return Ok(SignedInnerOutcome {
                verify: None,
                parse_error: parsed.err(),
            });
        }
        let outcome = self.verify_signed_detached(content, &sig_der);
        Ok(SignedInnerOutcome {
            verify: Some(outcome),
            parse_error: parsed.err(),
        })
    }

    fn handle_child_parse_failure(
        &mut self,
        out: &mut InnerMime,
        processed: usize,
        message: String,
    ) -> std::result::Result<(), String> {
        if processed > 0 {
            push_inner_warning(out, format!("failed to parse MIME part: {message}"));
            self.stopped = true;
            Ok(())
        } else {
            Err(message)
        }
    }

    fn finish_multipart_scan(
        &mut self,
        scanner: &MultipartParts<'_>,
        processed: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        match scanner.status() {
            Ok(()) => Ok(()),
            Err(message) => {
                if processed > 0 {
                    push_inner_warning(out, format!("failed to parse MIME part: {message}"));
                    self.stopped = true;
                    Ok(())
                } else {
                    Err(message)
                }
            }
        }
    }

    fn parse_entity_into(
        &mut self,
        entity: &MimeEntity,
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        if !self.enter_part(out, depth) {
            return Ok(());
        }
        self.process_entered_entity(entity, depth, out)
    }

    fn process_opaque_signed_der(
        &mut self,
        der: &[u8],
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        let opaque = verify_opaque_signed_data(der, self.config, self.runner);
        if self.verify.is_none() {
            self.verify = Some(opaque.outcome);
        }
        if let Some(content) = &opaque.content {
            if let Err(message) = self.parse_bytes_as_mime(content, depth + 1, out) {
                push_inner_warning(
                    out,
                    format!("failed to parse signed MIME content: {message}"),
                );
            }
        }
        Ok(())
    }

    fn process_enveloped_der(
        &mut self,
        der: &[u8],
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        if self.stopped {
            return Ok(());
        }
        if depth + 1 > self.limits.max_depth {
            self.note_depth_limit(out);
            return Ok(());
        }
        let decrypted = match decrypt_p7m_bytes(der, self.config, self.runner) {
            Ok(decrypted) => decrypted,
            Err(err) => {
                push_inner_warning(
                    out,
                    format!("failed to decrypt enveloped-data MIME content: {err}"),
                );
                return Ok(());
            }
        };
        if decrypted.bytes.is_empty() {
            push_inner_warning(out, "decrypted encrypted MIME content is empty".to_string());
            return Ok(());
        }
        if let Err(message) = self.parse_bytes_as_mime(&decrypted.bytes, depth + 1, out) {
            push_inner_warning(
                out,
                format!("failed to parse encrypted MIME content: {message}"),
            );
        }
        Ok(())
    }

    fn process_entered_entity(
        &mut self,
        entity: &MimeEntity,
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        let (mime, params) = entity_content_type(entity);
        if mime.starts_with("multipart/") {
            return match mime.as_str() {
                "multipart/alternative" => self.process_alternative(entity, &params, depth, out),
                "multipart/related" => self.process_related(entity, &params, depth, out),
                "multipart/mixed" => self.process_mixed(entity, &params, &mime, depth, out),
                "multipart/signed" => self.process_signed_inner(entity, &params, depth, out),
                _ => self.process_mixed(entity, &params, &mime, depth, out),
            };
        }
        if mime == "application/pkcs7-mime" || mime == "application/x-pkcs7-mime" {
            let smime_type = param_value(&params, "smime-type")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let decoded = self.decode_pkcs7_entity_budget(entity, out);
            return match decoded {
                Ok(None) => Ok(()),
                Ok(Some(der)) => {
                    let remaining = self.limits.max_total_bytes.saturating_sub(self.total_bytes);
                    match classify_raw_pkcs7(&der, remaining) {
                        RawPkcs7Classification::Valid(RawPkcs7Kind::Oversized) => {
                            self.note_byte_limit(out);
                            Ok(())
                        }
                        RawPkcs7Classification::Valid(RawPkcs7Kind::Enveloped) => {
                            self.process_enveloped_der(&der, depth, out)
                        }
                        RawPkcs7Classification::Valid(RawPkcs7Kind::Opaque(_))
                        | RawPkcs7Classification::Valid(RawPkcs7Kind::Detached) => {
                            self.process_opaque_signed_der(&der, depth, out)
                        }
                        RawPkcs7Classification::Invalid(reason) => {
                            push_inner_warning(
                                out,
                                format!("invalid nested S/MIME PKCS#7 content: {reason}"),
                            );
                            Ok(())
                        }
                        RawPkcs7Classification::NotCms => {
                            let label = if smime_type.is_empty() {
                                "unknown".to_string()
                            } else {
                                smime_type
                            };
                            push_inner_warning(
                                out,
                                format!(
                                    "invalid nested S/MIME PKCS#7 content: smime-type={label} payload is not a PKCS#7 ContentInfo"
                                ),
                            );
                            Ok(())
                        }
                    }
                }
                Err(message) => {
                    // 声明为 PKCS#7 但解码/规范化失败时绝不能降级成附件或正文。
                    if smime_type == "enveloped-data" {
                        push_inner_warning(
                            out,
                            format!("invalid enveloped-data MIME content: {message}"),
                        );
                        return Ok(());
                    }
                    if smime_type.is_empty() || smime_type == "signed-data" {
                        push_inner_warning(
                            out,
                            format!("invalid signed-data MIME content: {message}"),
                        );
                        return Ok(());
                    }
                    let label = if smime_type.is_empty() {
                        "unknown".to_string()
                    } else {
                        smime_type
                    };
                    push_inner_warning(
                        out,
                        format!(
                            "invalid nested S/MIME content: unsupported smime-type={label} ({message})"
                        ),
                    );
                    Ok(())
                }
            };
        }
        self.process_leaf(entity, &mime, &params, out, LeafMode::Auto)
    }

    fn process_leaf(
        &mut self,
        entity: &MimeEntity,
        mime: &str,
        params: &[(String, String)],
        out: &mut InnerMime,
        mode: LeafMode,
    ) -> std::result::Result<(), String> {
        let content_id = entity_content_id(entity);
        let filename = entity_filename(entity, params);
        if mode == LeafMode::Auto {
            if mime == "text/html" {
                if out.html.is_some() {
                    return Ok(());
                }
                let text = match self.decode_text_entity_budget(
                    entity,
                    param_value(params, "charset"),
                    out,
                )? {
                    Some(text) => text,
                    None => return Ok(()),
                };
                if is_non_whitespace_html(&text) {
                    out.html = Some(text);
                }
                return Ok(());
            }
            if mime == "text/plain" {
                if out.text.is_some() {
                    return Ok(());
                }
                let text = match self.decode_text_entity_budget(
                    entity,
                    param_value(params, "charset"),
                    out,
                )? {
                    Some(text) => text,
                    None => return Ok(()),
                };
                if !text.is_empty() {
                    out.text = Some(text);
                }
                return Ok(());
            }
        }
        let inline = match mode {
            LeafMode::Auto => {
                mime.starts_with("image/")
                    || content_id.is_some()
                    || entity_disposition(entity) == "inline"
            }
            LeafMode::Inline => true,
            LeafMode::Attachment => false,
        };
        let bytes = match self.decode_entity_budget(entity, out) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(()),
            Err(message) => {
                push_inner_warning(out, format!("failed to decode MIME part: {message}"));
                return Ok(());
            }
        };
        let part = InnerPart {
            content_id,
            filename,
            mime: mime.to_string(),
            size: bytes.len(),
            data: bytes,
        };
        out.push_part(part, inline);
        Ok(())
    }

    fn process_alternative(
        &mut self,
        entity: &MimeEntity,
        params: &[(String, String)],
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        let mut scanner = multipart_scanner(entity, params, "multipart/alternative")?;
        let mut processed = 0usize;
        let mut exhausted = true;
        while let Some(raw) = scanner.next_part() {
            if self.stopped {
                exhausted = false;
                break;
            }
            if !self.enter_part(out, depth + 1) {
                exhausted = false;
                break;
            }
            let child = match parse_entity(raw) {
                Ok(child) => child,
                Err(message) => {
                    self.handle_child_parse_failure(out, processed, message)?;
                    exhausted = false;
                    break;
                }
            };
            let mut temp = InnerMime::default();
            if let Err(message) = self.process_entered_entity(&child, depth + 1, &mut temp) {
                self.handle_child_parse_failure(out, processed, message)?;
                exhausted = false;
                break;
            }
            merge_inner_body(out, &mut temp);
            merge_inner_parts(out, &mut temp, true);
            append_inner_warnings(out, temp.warnings);
            processed += 1;
        }
        if exhausted && !self.stopped {
            self.finish_multipart_scan(&scanner, processed, out)?;
        }
        Ok(())
    }

    fn process_related(
        &mut self,
        entity: &MimeEntity,
        params: &[(String, String)],
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        let start = param_value(params, "start").and_then(normalize_content_id);
        let mut root_index = 0usize;
        if let Some(start) = start.as_deref() {
            let remaining = self.limits.max_parts.saturating_sub(self.parts_seen);
            if remaining > 0 {
                let mut scanner = multipart_scanner(entity, params, "multipart/related")?;
                let mut scanned = 0usize;
                let mut found = None;
                let mut saw_any = false;
                let mut hit_limit = false;
                while scanned < remaining {
                    let Some(raw) = scanner.next_part() else {
                        break;
                    };
                    saw_any = true;
                    if raw_part_content_id(raw)
                        .as_deref()
                        .is_some_and(|cid| cid.eq_ignore_ascii_case(start))
                    {
                        found = Some(scanned);
                        break;
                    }
                    scanned += 1;
                    if scanned >= remaining {
                        hit_limit = true;
                    }
                }
                if let Some(index) = found {
                    root_index = index;
                } else {
                    if !hit_limit {
                        scanner.status()?;
                        if !saw_any {
                            return Ok(());
                        }
                    }
                    push_inner_warning(
                        out,
                        format!(
                            "multipart/related start Content-ID <{start}> not found; using first part"
                        ),
                    );
                }
            }
        }

        let root_raw = {
            let mut scanner = multipart_scanner(entity, params, "multipart/related")?;
            let mut index = 0usize;
            let mut found = None;
            while let Some(raw) = scanner.next_part() {
                if index == root_index {
                    found = Some(raw);
                    break;
                }
                index += 1;
            }
            match found {
                Some(raw) => raw,
                None => {
                    scanner.status()?;
                    return Ok(());
                }
            }
        };
        if !self.enter_part(out, depth + 1) {
            return Ok(());
        }
        let child = parse_entity(root_raw)?;
        let mut temp = InnerMime::default();
        self.process_entered_entity(&child, depth + 1, &mut temp)?;
        merge_inner_body(out, &mut temp);
        merge_inner_parts(out, &mut temp, false);
        append_inner_warnings(out, temp.warnings);

        let mut scanner = multipart_scanner(entity, params, "multipart/related")?;
        let mut index = 0usize;
        let mut processed = 1usize;
        let mut exhausted = true;
        while let Some(raw) = scanner.next_part() {
            let current = index;
            index += 1;
            if current == root_index {
                continue;
            }
            if self.stopped {
                exhausted = false;
                break;
            }
            if !self.enter_part(out, depth + 1) {
                exhausted = false;
                break;
            }
            let child = match parse_entity(raw) {
                Ok(child) => child,
                Err(message) => {
                    self.handle_child_parse_failure(out, processed, message)?;
                    exhausted = false;
                    break;
                }
            };
            let cid = entity_content_id(&child);
            let mode = if cid.is_some() {
                LeafMode::Inline
            } else {
                LeafMode::Attachment
            };
            let (child_mime, child_params) = entity_content_type(&child);
            if child_mime.starts_with("multipart/") {
                let mut resource = InnerMime::default();
                if let Err(message) = self.process_entered_entity(&child, depth + 1, &mut resource)
                {
                    self.handle_child_parse_failure(out, processed, message)?;
                    exhausted = false;
                    break;
                }
                let as_inline = cid.is_some();
                let filename = entity_filename(&child, &child_params);
                if let Some(html) = resource.html.take() {
                    let data = html.into_bytes();
                    let part = InnerPart {
                        content_id: cid.clone(),
                        filename: filename.clone(),
                        mime: "text/html".to_string(),
                        size: data.len(),
                        data,
                    };
                    out.push_part(part, as_inline);
                }
                if let Some(text) = resource.text.take() {
                    let data = text.into_bytes();
                    let part = InnerPart {
                        content_id: cid.clone(),
                        filename,
                        mime: "text/plain".to_string(),
                        size: data.len(),
                        data,
                    };
                    out.push_part(part, as_inline);
                }
                merge_inner_parts_as(out, &mut resource, as_inline);
                append_inner_warnings(out, resource.warnings);
            } else if let Err(message) =
                self.process_leaf(&child, &child_mime, &child_params, out, mode)
            {
                self.handle_child_parse_failure(out, processed, message)?;
                exhausted = false;
                break;
            }
            processed += 1;
        }
        if exhausted && !self.stopped {
            self.finish_multipart_scan(&scanner, processed, out)?;
        }
        Ok(())
    }

    fn process_mixed(
        &mut self,
        entity: &MimeEntity,
        params: &[(String, String)],
        mime: &str,
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        let mut scanner = multipart_scanner(entity, params, mime)?;
        let mut body_found =
            out.html.as_deref().is_some_and(is_non_whitespace_html) || out.text.is_some();
        let mut processed = 0usize;
        let mut exhausted = true;
        while let Some(raw) = scanner.next_part() {
            if self.stopped {
                exhausted = false;
                break;
            }
            if !self.enter_part(out, depth + 1) {
                exhausted = false;
                break;
            }
            let child = match parse_entity(raw) {
                Ok(child) => child,
                Err(message) => {
                    self.handle_child_parse_failure(out, processed, message)?;
                    exhausted = false;
                    break;
                }
            };
            let (child_mime, child_params) = entity_content_type(&child);
            let is_text_leaf = child_mime == "text/html" || child_mime == "text/plain";
            if is_text_leaf && !child_mime.starts_with("multipart/") {
                if !body_found {
                    let text = match self.decode_text_entity_budget(
                        &child,
                        param_value(&child_params, "charset"),
                        out,
                    ) {
                        Ok(Some(text)) => text,
                        Ok(None) => {
                            processed += 1;
                            continue;
                        }
                        Err(message) => {
                            self.handle_child_parse_failure(out, processed, message)?;
                            exhausted = false;
                            break;
                        }
                    };
                    let usable = if child_mime == "text/html" {
                        is_non_whitespace_html(&text)
                    } else {
                        !text.is_empty()
                    };
                    if !usable {
                        processed += 1;
                        continue;
                    }
                    body_found = true;
                    if child_mime == "text/html" {
                        if out.html.is_none() {
                            out.html = Some(text);
                        }
                    } else if out.text.is_none() {
                        out.text = Some(text);
                    }
                    processed += 1;
                    continue;
                }
                let bytes = match self.decode_entity_budget(&child, out) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => {
                        processed += 1;
                        continue;
                    }
                    Err(message) => {
                        self.handle_child_parse_failure(out, processed, message)?;
                        exhausted = false;
                        break;
                    }
                };
                let blank_html = child_mime == "text/html"
                    && !is_non_whitespace_html(&decode_charset(
                        &bytes,
                        param_value(&child_params, "charset"),
                    ));
                if bytes.is_empty() || blank_html {
                    processed += 1;
                    continue;
                }
                push_inner_warning(
                    out,
                    "multipart/mixed contains multiple body parts; extra body part was treated as an attachment",
                );
                let part = InnerPart {
                    content_id: entity_content_id(&child),
                    filename: entity_filename(&child, &child_params),
                    mime: child_mime,
                    size: bytes.len(),
                    data: bytes,
                };
                out.push_part(part, false);
                processed += 1;
                continue;
            }
            let child_cid = entity_content_id(&child);
            let child_filename = entity_filename(&child, &child_params);
            let mut temp = InnerMime::default();
            if let Err(message) = self.process_entered_entity(&child, depth + 1, &mut temp) {
                self.handle_child_parse_failure(out, processed, message)?;
                exhausted = false;
                break;
            }
            let has_body =
                temp.html.as_deref().is_some_and(is_non_whitespace_html) || temp.text.is_some();
            if has_body {
                if !body_found {
                    body_found = true;
                    merge_inner_body(out, &mut temp);
                    merge_inner_parts(out, &mut temp, false);
                } else {
                    push_inner_warning(
                        out,
                        "multipart/mixed contains multiple body parts; extra body part was treated as an attachment",
                    );
                    if let Some(html) = temp.html.take() {
                        let data = html.into_bytes();
                        out.push_part(
                            InnerPart {
                                content_id: child_cid.clone(),
                                filename: child_filename.clone(),
                                mime: "text/html".to_string(),
                                size: data.len(),
                                data,
                            },
                            false,
                        );
                    }
                    if let Some(text) = temp.text.take() {
                        let data = text.into_bytes();
                        out.push_part(
                            InnerPart {
                                content_id: child_cid,
                                filename: child_filename,
                                mime: "text/plain".to_string(),
                                size: data.len(),
                                data,
                            },
                            false,
                        );
                    }
                    merge_inner_parts(out, &mut temp, false);
                }
            } else {
                merge_inner_parts(out, &mut temp, false);
            }
            append_inner_warnings(out, temp.warnings);
            processed += 1;
        }
        if exhausted && !self.stopped {
            self.finish_multipart_scan(&scanner, processed, out)?;
        }
        Ok(())
    }

    fn process_signed_inner(
        &mut self,
        entity: &MimeEntity,
        params: &[(String, String)],
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        match self.process_multipart_signed_content(entity, depth, out) {
            Ok(outcome) => {
                if let Some(outcome) = outcome.verify {
                    if self.verify.is_none() {
                        self.verify = Some(outcome);
                    }
                }
                if let Some(message) = outcome.parse_error {
                    push_inner_warning(
                        out,
                        format!("failed to parse signed MIME content: {message}"),
                    );
                }
                Ok(())
            }
            Err(message) if depth == 0 => {
                // 根 signed 节点失败时与直接解密载荷一致：返回错误且不保留正文。
                Err(format!("invalid multipart/signed content: {message}"))
            }
            Err(message) => {
                push_inner_warning(out, format!("invalid multipart/signed content: {message}"));
                self.process_children_ignoring_signature(entity, params, depth, out)
            }
        }
    }

    fn process_children_ignoring_signature(
        &mut self,
        entity: &MimeEntity,
        params: &[(String, String)],
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        let mut scanner = multipart_scanner(entity, params, "multipart/signed")?;
        let mut temp = InnerMime::default();
        let mut processed = 0usize;
        let mut exhausted = true;
        while let Some(raw) = scanner.next_part() {
            if self.stopped {
                exhausted = false;
                break;
            }
            let raw_mime = raw_part_mime(raw);
            if matches!(
                raw_mime.as_str(),
                "application/pkcs7-signature"
                    | "application/x-pkcs7-signature"
                    | "application/pkcs7-mime"
                    | "application/x-pkcs7-mime"
            ) {
                // 被忽略的签名 part 也计入 part 预算，避免跳过计量绕过限制。
                if !self.enter_part(out, depth + 1) {
                    exhausted = false;
                    break;
                }
                continue;
            }
            if !self.enter_part(out, depth + 1) {
                exhausted = false;
                break;
            }
            let child = match parse_entity(raw) {
                Ok(child) => child,
                Err(message) => {
                    self.handle_child_parse_failure(out, processed, message)?;
                    exhausted = false;
                    break;
                }
            };
            if let Err(message) = self.process_entered_entity(&child, depth + 1, &mut temp) {
                self.handle_child_parse_failure(out, processed, message)?;
                exhausted = false;
                break;
            }
            processed += 1;
        }
        if exhausted && !self.stopped {
            self.finish_multipart_scan(&scanner, processed, out)?;
        }
        merge_inner_body(out, &mut temp);
        merge_inner_parts(out, &mut temp, false);
        append_inner_warnings(out, temp.warnings);
        Ok(())
    }

    fn parse_bytes_as_mime(
        &mut self,
        bytes: &[u8],
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        if bytes.is_empty() || self.stopped {
            return Ok(());
        }
        if depth > self.limits.max_depth {
            self.note_depth_limit(out);
            return Ok(());
        }
        let remaining = self.limits.max_total_bytes.saturating_sub(self.total_bytes);
        match classify_raw_pkcs7(bytes, remaining) {
            RawPkcs7Classification::Valid(RawPkcs7Kind::Oversized) => {
                self.note_byte_limit(out);
                return Ok(());
            }
            RawPkcs7Classification::Valid(RawPkcs7Kind::Enveloped) => {
                return self.process_enveloped_der(bytes, depth, out)
            }
            RawPkcs7Classification::Valid(RawPkcs7Kind::Opaque(_))
            | RawPkcs7Classification::Valid(RawPkcs7Kind::Detached) => {
                return self.process_opaque_signed_der(bytes, depth, out)
            }
            RawPkcs7Classification::Invalid(reason) => {
                push_inner_warning(out, format!("invalid S/MIME PKCS#7 content: {reason}"));
                return Ok(());
            }
            RawPkcs7Classification::NotCms => {}
        }
        if !looks_like_mime(bytes) {
            return self.process_raw_text_bytes(bytes, out);
        }
        let entity = parse_entity(bytes)?;
        self.parse_entity_into(&entity, depth, out)
    }

    fn parse_bytes_as_mime_entered(
        &mut self,
        bytes: &[u8],
        depth: usize,
        out: &mut InnerMime,
    ) -> std::result::Result<(), String> {
        if bytes.is_empty() || self.stopped {
            return Ok(());
        }
        if depth > self.limits.max_depth {
            self.note_depth_limit(out);
            return Ok(());
        }
        let remaining = self.limits.max_total_bytes.saturating_sub(self.total_bytes);
        match classify_raw_pkcs7(bytes, remaining) {
            RawPkcs7Classification::Valid(RawPkcs7Kind::Oversized) => {
                self.note_byte_limit(out);
                return Ok(());
            }
            RawPkcs7Classification::Valid(RawPkcs7Kind::Enveloped) => {
                return self.process_enveloped_der(bytes, depth, out)
            }
            RawPkcs7Classification::Valid(RawPkcs7Kind::Opaque(_))
            | RawPkcs7Classification::Valid(RawPkcs7Kind::Detached) => {
                return self.process_opaque_signed_der(bytes, depth, out)
            }
            RawPkcs7Classification::Invalid(reason) => {
                push_inner_warning(out, format!("invalid S/MIME PKCS#7 content: {reason}"));
                return Ok(());
            }
            RawPkcs7Classification::NotCms => {}
        }
        if !looks_like_mime(bytes) {
            return self.process_raw_text_bytes(bytes, out);
        }
        let entity = parse_entity(bytes)?;
        self.process_entered_entity(&entity, depth, out)
    }
}

fn finalize_inner(inner: &mut InnerMime) {
    let html_available = inner.html.as_deref().is_some_and(is_non_whitespace_html);
    if !html_available {
        inner.html = None;
        if inner.text.as_deref().is_some_and(|text| !text.is_empty()) {
            push_inner_warning(
                inner,
                "S/MIME inner MIME contains only plain text; no HTML body is available",
            );
        }
    }
}

/// 解析验签/解密后的 eContent 为内层 MIME 结构（供顶层 opaque signedData 使用）。
#[cfg(test)]
pub(crate) fn parse_inner_mime_content(
    content: &[u8],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> std::result::Result<InnerMime, String> {
    parse_inner_mime_content_with_limits(content, config, runner, InnerMimeLimits::default())
}

/// 解析内层 MIME 并同时按同一预算派生旧兼容 `body_text`。
pub(crate) fn parse_inner_mime_content_with_body_text(
    content: &[u8],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> std::result::Result<(InnerMime, Option<String>), String> {
    let mut parser = InnerMimeParser::new(config, runner, InnerMimeLimits::default());
    let mut inner = InnerMime::default();
    parser.parse_bytes_as_mime(content, 0, &mut inner)?;
    finalize_inner(&mut inner);
    let body_text = parser.derive_body_text(&mut inner);
    Ok((inner, body_text))
}

#[cfg(test)]
fn parse_inner_mime_content_with_limits(
    content: &[u8],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
    limits: InnerMimeLimits,
) -> std::result::Result<InnerMime, String> {
    let mut parser = InnerMimeParser::new(config, runner, limits);
    let mut inner = InnerMime::default();
    parser.parse_bytes_as_mime(content, 0, &mut inner)?;
    finalize_inner(&mut inner);
    Ok(inner)
}

fn inspect_enveloped_payload(
    der: &[u8],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
    limits: InnerMimeLimits,
) -> InspectedPayload {
    let decrypted = match decrypt_p7m_bytes(der, config, runner) {
        Ok(decrypted) => decrypted,
        Err(err) => {
            return InspectedPayload {
                body_text: None,
                body_authoritative: true,
                verify: None,
                warning: None,
                error: Some(format!(
                    "failed to decrypt enveloped-data S/MIME content: {err}"
                )),
                inner: Some(InnerMime::default()),
            }
        }
    };
    let mut parser = InnerMimeParser::new(config, runner, limits);
    let mut inner = InnerMime::default();
    let parsed = if decrypted.bytes.is_empty() {
        Err("decrypted S/MIME payload is empty".to_string())
    } else {
        parser.parse_bytes_as_mime(&decrypted.bytes, 0, &mut inner)
    };
    finalize_inner(&mut inner);
    let (body_text, warning) = match parsed {
        Ok(()) => (parser.derive_body_text(&mut inner), None),
        Err(message) => (
            None,
            Some(format!("failed to parse encrypted MIME content: {message}")),
        ),
    };
    InspectedPayload {
        body_text,
        body_authoritative: true,
        verify: parser.verify.take(),
        warning,
        error: None,
        inner: Some(inner),
    }
}

/// 检查解密后的字节：可能是内层 DER signedData、`multipart/signed` MIME、
/// `application/pkcs7-mime; smime-type=signed-data`，或普通 MIME / 纯文本。
pub fn inspect_decrypted_payload(
    decrypted: &[u8],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> InspectedPayload {
    inspect_decrypted_payload_with_limits(decrypted, config, runner, InnerMimeLimits::default())
}

fn oversized_inspected_payload(limits: InnerMimeLimits) -> InspectedPayload {
    let mut inner = InnerMime::default();
    push_inner_warning(
        &mut inner,
        format!(
            "MIME content size limit ({} bytes) exceeded; remaining content was skipped",
            limits.max_total_bytes
        ),
    );
    InspectedPayload {
        body_text: None,
        body_authoritative: true,
        verify: None,
        warning: None,
        error: None,
        inner: Some(inner),
    }
}

fn inspect_decrypted_payload_with_limits(
    decrypted: &[u8],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
    limits: InnerMimeLimits,
) -> InspectedPayload {
    if decrypted.is_empty() {
        return InspectedPayload {
            body_text: None,
            body_authoritative: true,
            verify: None,
            warning: None,
            error: Some("decrypted S/MIME payload is empty".to_string()),
            inner: Some(InnerMime::default()),
        };
    }

    match classify_raw_pkcs7(decrypted, limits.max_total_bytes) {
        RawPkcs7Classification::Valid(RawPkcs7Kind::Oversized) => {
            return oversized_inspected_payload(limits)
        }
        RawPkcs7Classification::Valid(RawPkcs7Kind::Enveloped) => {
            return inspect_enveloped_payload(decrypted, config, runner, limits)
        }
        RawPkcs7Classification::Valid(RawPkcs7Kind::Opaque(_))
        | RawPkcs7Classification::Valid(RawPkcs7Kind::Detached) => {
            let opaque = verify_opaque_signed_data(decrypted, config, runner);
            let mut parser = InnerMimeParser::new(config, runner, limits);
            let mut inner = InnerMime::default();
            let parsed = match &opaque.content {
                Some(content) => parser.parse_bytes_as_mime(content, 0, &mut inner),
                None => Ok(()),
            };
            finalize_inner(&mut inner);
            let (body_text, warning) = match parsed {
                Ok(()) => (parser.derive_body_text(&mut inner), None),
                Err(message) => (
                    None,
                    Some(format!("failed to parse signed MIME content: {message}")),
                ),
            };
            return InspectedPayload {
                body_text,
                body_authoritative: true,
                verify: Some(opaque.outcome),
                warning,
                error: None,
                inner: Some(inner),
            };
        }
        RawPkcs7Classification::Invalid(reason) => {
            return InspectedPayload {
                body_text: None,
                body_authoritative: true,
                verify: None,
                warning: None,
                error: Some(format!("invalid decrypted S/MIME PKCS#7 content: {reason}")),
                inner: Some(InnerMime::default()),
            }
        }
        RawPkcs7Classification::NotCms => {}
    }

    if !looks_like_mime(decrypted) {
        let mut parser = InnerMimeParser::new(config, runner, limits);
        let mut inner = InnerMime::default();
        let _ = parser.process_raw_text_bytes(decrypted, &mut inner);
        finalize_inner(&mut inner);
        let body_text = parser.derive_body_text(&mut inner);
        return InspectedPayload {
            body_text,
            body_authoritative: true,
            verify: None,
            warning: None,
            error: None,
            inner: Some(inner),
        };
    }

    let entity = match parse_entity(decrypted) {
        Ok(entity) => entity,
        Err(message) => {
            return InspectedPayload {
                body_text: None,
                body_authoritative: true,
                verify: None,
                warning: None,
                error: Some(format!("invalid decrypted MIME content: {message}")),
                inner: Some(InnerMime::default()),
            }
        }
    };
    let content_type = header_value(&entity.headers, "content-type").unwrap_or("text/plain");
    let (mime, params) = parse_content_type(content_type);

    if mime == "multipart/signed" {
        let mut parser = InnerMimeParser::new(config, runner, limits);
        let mut inner = InnerMime::default();
        if !parser.enter_part(&mut inner, 0) {
            finalize_inner(&mut inner);
            let body_text = parser.derive_body_text(&mut inner);
            return InspectedPayload {
                body_text,
                body_authoritative: true,
                verify: None,
                warning: None,
                error: None,
                inner: Some(inner),
            };
        }
        return match parser.process_multipart_signed_content(&entity, 0, &mut inner) {
            Ok(outcome) => {
                let warning = outcome
                    .parse_error
                    .map(|message| format!("failed to parse signed MIME content: {message}"));
                finalize_inner(&mut inner);
                let body_text = if warning.is_some() {
                    None
                } else {
                    parser.derive_body_text(&mut inner)
                };
                InspectedPayload {
                    body_text,
                    body_authoritative: true,
                    verify: outcome.verify,
                    warning,
                    error: None,
                    inner: Some(inner),
                }
            }
            Err(message) => {
                finalize_inner(&mut inner);
                InspectedPayload {
                    body_text: None,
                    body_authoritative: true,
                    verify: None,
                    warning: None,
                    error: Some(format!("invalid multipart/signed content: {message}")),
                    inner: Some(inner),
                }
            }
        };
    }

    if mime == "application/pkcs7-mime" || mime == "application/x-pkcs7-mime" {
        let smime_type = param_value(&params, "smime-type")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let decoded = match decode_pkcs7_entity_with_limit(&entity, limits.max_total_bytes) {
            Ok(Some(der)) => Ok(der),
            Ok(None) => return oversized_inspected_payload(limits),
            Err(message) => Err(message),
        };
        return match decoded {
            Ok(der) => match classify_raw_pkcs7(&der, limits.max_total_bytes) {
                RawPkcs7Classification::Valid(RawPkcs7Kind::Oversized) => {
                    oversized_inspected_payload(limits)
                }
                RawPkcs7Classification::Valid(RawPkcs7Kind::Enveloped) => {
                    inspect_enveloped_payload(&der, config, runner, limits)
                }
                RawPkcs7Classification::Valid(RawPkcs7Kind::Opaque(_))
                | RawPkcs7Classification::Valid(RawPkcs7Kind::Detached) => {
                    let opaque = verify_opaque_signed_data(&der, config, runner);
                    let mut parser = InnerMimeParser::new(config, runner, limits);
                    let mut inner = InnerMime::default();
                    let parsed = match &opaque.content {
                        Some(content) => parser.parse_bytes_as_mime(content, 0, &mut inner),
                        None => Ok(()),
                    };
                    finalize_inner(&mut inner);
                    let (body_text, warning) = match parsed {
                        Ok(()) => (parser.derive_body_text(&mut inner), None),
                        Err(message) => (
                            None,
                            Some(format!("failed to parse signed MIME content: {message}")),
                        ),
                    };
                    InspectedPayload {
                        body_text,
                        body_authoritative: true,
                        verify: Some(opaque.outcome),
                        warning,
                        error: None,
                        inner: Some(inner),
                    }
                }
                RawPkcs7Classification::Invalid(reason) => InspectedPayload {
                    body_text: None,
                    body_authoritative: true,
                    verify: None,
                    warning: None,
                    error: Some(format!("invalid nested S/MIME content: {reason}")),
                    inner: Some(InnerMime::default()),
                },
                RawPkcs7Classification::NotCms => {
                    let label = if smime_type.is_empty() {
                        "unknown".to_string()
                    } else {
                        smime_type
                    };
                    InspectedPayload {
                        body_text: None,
                        body_authoritative: true,
                        verify: None,
                        warning: None,
                        error: Some(format!(
                            "invalid nested S/MIME PKCS#7 content: smime-type={label} payload is not a PKCS#7 ContentInfo"
                        )),
                        inner: Some(InnerMime::default()),
                    }
                }
            },
            Err(message) => {
                if smime_type.is_empty() || smime_type == "signed-data" {
                    InspectedPayload {
                        body_text: None,
                        body_authoritative: true,
                        verify: None,
                        warning: None,
                        error: Some(format!("invalid signed-data MIME content: {message}")),
                        inner: Some(InnerMime::default()),
                    }
                } else if smime_type == "enveloped-data" {
                    InspectedPayload {
                        body_text: None,
                        body_authoritative: true,
                        verify: None,
                        warning: None,
                        error: Some(format!("invalid enveloped-data MIME content: {message}")),
                        inner: Some(InnerMime::default()),
                    }
                } else {
                    InspectedPayload {
                        body_text: None,
                        body_authoritative: true,
                        verify: None,
                        warning: None,
                        error: Some(format!(
                            "unsupported nested S/MIME content type: smime-type={smime_type}"
                        )),
                        inner: Some(InnerMime::default()),
                    }
                }
            }
        };
    }

    let mut parser = InnerMimeParser::new(config, runner, limits);
    let mut inner = InnerMime::default();
    match parser.parse_entity_into(&entity, 0, &mut inner) {
        Ok(()) => {
            finalize_inner(&mut inner);
            let body_text = parser.derive_body_text(&mut inner);
            let verify = parser.verify.take();
            InspectedPayload {
                body_text,
                body_authoritative: true,
                verify,
                warning: None,
                error: None,
                inner: Some(inner),
            }
        }
        Err(message) => {
            finalize_inner(&mut inner);
            InspectedPayload {
                body_text: None,
                body_authoritative: true,
                verify: None,
                warning: None,
                error: Some(format!("failed to parse decrypted MIME content: {message}")),
                inner: Some(inner),
            }
        }
    }
}

pub fn append_warning(existing: Option<String>, addition: &str) -> String {
    match existing {
        Some(existing) if !existing.is_empty() => format!("{existing}; {addition}"),
        _ => addition.to_string(),
    }
}

// ---------------------------------------------------------------------------
// 发信：PEM 转换 / PKCS#12 提取 / CMS 签名与加密（P8b）
// ---------------------------------------------------------------------------

/// X.509 DER → PEM（`BEGIN CERTIFICATE`，base64 64 列，LF 行尾）。
pub fn der_to_pem_certificate(der: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(der);
    let mut pem = String::with_capacity(encoded.len() + encoded.len() / 64 + 64);
    pem.push_str("-----BEGIN CERTIFICATE-----\n");
    for chunk in encoded.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).expect("base64 output is ASCII"));
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

/// PEM 证书 → DER 列表（按顺序解析所有 `BEGIN CERTIFICATE` 块；忽略前后空白与文本）。
pub(crate) fn pem_certificates_to_der(pem: &[u8]) -> Result<Vec<Vec<u8>>> {
    let text = std::str::from_utf8(pem)
        .map_err(|_| Error::Protocol("PEM certificate is not valid UTF-8".to_string()))?;
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut certificates = Vec::new();
    let mut rest = text;
    while let Some(begin_index) = rest.find(BEGIN) {
        let after_begin = &rest[begin_index + BEGIN.len()..];
        let end_index = after_begin.find(END).ok_or_else(|| {
            Error::Protocol("PEM certificate missing END CERTIFICATE".to_string())
        })?;
        let body: String = after_begin[..end_index]
            .chars()
            .filter(|ch| !ch.is_ascii_whitespace())
            .collect();
        if body.is_empty() {
            return Err(Error::Protocol("PEM certificate body is empty".to_string()));
        }
        let der = base64::engine::general_purpose::STANDARD
            .decode(body.as_bytes())
            .map_err(|err| {
                Error::Protocol(format!("PEM certificate contains invalid base64: {err}"))
            })?;
        certificates.push(der);
        rest = &after_begin[end_index + END.len()..];
    }
    if certificates.is_empty() {
        return Err(Error::Protocol(
            "PEM certificate missing BEGIN CERTIFICATE".to_string(),
        ));
    }
    Ok(certificates)
}

/// PEM 证书 → DER（取第一段 `BEGIN CERTIFICATE`；忽略前后空白与文本）。
pub fn pem_certificate_to_der(pem: &[u8]) -> Result<Vec<u8>> {
    let mut certificates = pem_certificates_to_der(pem)?;
    Ok(certificates.remove(0))
}

fn ensure_non_empty_output_file(path: &Path, label: &str) -> Result<Vec<u8>> {
    let bytes = fs::read(path).map_err(|err| {
        Error::Protocol(format!(
            "openssl reported success but {label} output is missing: {err}"
        ))
    })?;
    if bytes.is_empty() {
        return Err(Error::Protocol(format!(
            "openssl produced empty {label} output during S/MIME signing/encryption"
        )));
    }
    Ok(bytes)
}

/// 从 PKCS#12 提取身份密钥与证书并用 `openssl cms -sign` 生成 opaque signedData DER。
///
/// - 密码 [pfx_password] 只通过子进程环境变量 + `-passin env:<pfx_env_name>` 传递，
///   不进入 argv / 错误信息；所有错误诊断会脱敏该密码；
/// - 临时目录 0700、文件 0600（`Drop` 自动清理；成功/失败都会清理）；
/// - 从 pfx 提取 `key.pem`、`signer.pem`，可选提取 `chain.pem`（非空时传 `-certfile`）；
/// - 签名参数：`openssl cms -sign -binary -nodetach -md sha256 -in content.eml -signer signer.pem
///   -inkey key.pem [-certfile chain.pem] -outform DER -out signed.p7s`。
pub fn sign_content(
    content_mime: &[u8],
    pfx_path: &Path,
    pfx_env_name: &str,
    pfx_password: &str,
    runner: &dyn CommandRunner,
) -> Result<Vec<u8>> {
    if pfx_password.is_empty() {
        return Err(Error::Config(
            "PKCS#12 password must not be empty".to_string(),
        ));
    }
    let env_name = pfx_env_name.trim();
    if env_name.is_empty() {
        return Err(Error::Config(
            "S/MIME pfx password environment variable name must not be empty".to_string(),
        ));
    }
    if !pfx_path.is_file() {
        return Err(Error::Config(format!(
            "S/MIME pfx file not found: {}",
            pfx_path.display()
        )));
    }
    let pfx_str = path_to_string(pfx_path, "pfx")?;
    let env = vec![(env_name.to_string(), pfx_password.to_string())];
    let passin = format!("env:{env_name}");
    let secrets = [pfx_password];

    let workspace = TempWorkspace::new("smime-sign")?;
    let content_path = workspace.write_file("content.eml", content_mime)?;
    tighten_file_permissions(&content_path)?;
    let content_str = path_to_string(&content_path, "content")?;
    let key_path = workspace.path("key.pem");
    let key_str = path_to_string(&key_path, "key")?;
    let signer_path = workspace.path("signer.pem");
    let signer_str = path_to_string(&signer_path, "signer")?;
    let chain_path = workspace.path("chain.pem");
    let chain_str = path_to_string(&chain_path, "chain")?;
    let signed_path = workspace.path("signed.p7s");
    let signed_str = path_to_string(&signed_path, "signed output")?;

    let key_args = vec![
        "pkcs12".to_string(),
        "-in".to_string(),
        pfx_str.clone(),
        "-nocerts".to_string(),
        "-nodes".to_string(),
        "-passin".to_string(),
        passin.clone(),
        "-out".to_string(),
        key_str.clone(),
    ];
    run_pkcs12_with_legacy_fallback(
        runner,
        &key_args,
        &env,
        &secrets,
        OPENSSL_TIMEOUT,
        "openssl pkcs12 private key extraction failed",
    )?;
    tighten_file_permissions(&key_path)?;
    ensure_non_empty_file(&key_path, "private key")?;

    let signer_args = vec![
        "pkcs12".to_string(),
        "-in".to_string(),
        pfx_str.clone(),
        "-nokeys".to_string(),
        "-clcerts".to_string(),
        "-passin".to_string(),
        passin.clone(),
        "-out".to_string(),
        signer_str.clone(),
    ];
    run_pkcs12_with_legacy_fallback(
        runner,
        &signer_args,
        &env,
        &secrets,
        OPENSSL_TIMEOUT,
        "openssl pkcs12 signer certificate extraction failed",
    )?;
    tighten_file_permissions(&signer_path)?;
    ensure_non_empty_file(
        &signer_path,
        "signer certificate (does the pfx contain a client certificate?)",
    )?;

    // 证书链是可选的：提取失败或为空时不传 -certfile，继续签名。
    let chain_args = vec![
        "pkcs12".to_string(),
        "-in".to_string(),
        pfx_str,
        "-nokeys".to_string(),
        "-cacerts".to_string(),
        "-passin".to_string(),
        passin,
        "-out".to_string(),
        chain_str.clone(),
    ];
    let has_chain = match run_pkcs12_with_legacy_fallback(
        runner,
        &chain_args,
        &env,
        &secrets,
        OPENSSL_TIMEOUT,
        "openssl pkcs12 chain extraction failed",
    ) {
        Ok(()) => {
            let _ = tighten_file_permissions(&chain_path);
            fs::metadata(&chain_path)
                .map(|meta| meta.len() > 0)
                .unwrap_or(false)
        }
        Err(_) => false,
    };

    let mut sign_args = vec![
        "cms".to_string(),
        "-sign".to_string(),
        "-binary".to_string(),
        "-nodetach".to_string(),
        "-md".to_string(),
        "sha256".to_string(),
        "-in".to_string(),
        content_str,
        "-signer".to_string(),
        signer_str,
        "-inkey".to_string(),
        key_str,
    ];
    if has_chain {
        sign_args.push("-certfile".to_string());
        sign_args.push(chain_str);
    }
    sign_args.extend([
        "-outform".to_string(),
        "DER".to_string(),
        "-out".to_string(),
        signed_str,
    ]);
    run_checked(
        runner,
        "openssl",
        &sign_args,
        &[],
        &secrets,
        OPENSSL_TIMEOUT,
        "openssl cms sign failed",
    )?;
    tighten_file_permissions(&signed_path)?;
    ensure_non_empty_output_file(&signed_path, "signedData")
}

/// 用收件人 DER 证书对内容做 CMS enveloped-data 加密（AES-128-CBC），返回 DER 字节。
///
/// 每个收件人 DER 转 PEM 后写临时目录（0700 / 0600，`Drop` 清理），并作为独立的
/// `-recip` 参数传给 `openssl cms -encrypt -binary -outform DER -aes128`。
pub fn encrypt_content(
    content_bytes: &[u8],
    recipient_certs_der: &[Vec<u8>],
    runner: &dyn CommandRunner,
) -> Result<Vec<u8>> {
    if recipient_certs_der.is_empty() {
        return Err(Error::InvalidInput(
            "at least one recipient certificate is required for S/MIME encryption".to_string(),
        ));
    }
    for (index, der) in recipient_certs_der.iter().enumerate() {
        if der.is_empty() {
            return Err(Error::InvalidInput(format!(
                "recipient certificate #{index} is empty"
            )));
        }
    }
    let workspace = TempWorkspace::new("smime-encrypt")?;
    let input_path = workspace.write_file("content.bin", content_bytes)?;
    tighten_file_permissions(&input_path)?;
    let input_str = path_to_string(&input_path, "input")?;
    let output_path = workspace.path("msg.p7m");
    let output_str = path_to_string(&output_path, "output")?;

    let mut recip_paths = Vec::with_capacity(recipient_certs_der.len());
    for (index, der) in recipient_certs_der.iter().enumerate() {
        let pem = der_to_pem_certificate(der);
        let path = workspace.write_file(&format!("cert-{index}.pem"), pem.as_bytes())?;
        tighten_file_permissions(&path)?;
        recip_paths.push(path_to_string(&path, "recipient certificate")?);
    }

    let mut args = vec![
        "cms".to_string(),
        "-encrypt".to_string(),
        "-binary".to_string(),
        "-outform".to_string(),
        "DER".to_string(),
        "-aes128".to_string(),
        "-in".to_string(),
        input_str,
    ];
    for path in &recip_paths {
        args.push("-recip".to_string());
        args.push(path.clone());
    }
    args.extend(["-out".to_string(), output_str]);
    run_checked(
        runner,
        "openssl",
        &args,
        &[],
        &[],
        OPENSSL_TIMEOUT,
        "openssl cms encrypt failed",
    )?;
    tighten_file_permissions(&output_path)?;
    ensure_non_empty_output_file(&output_path, "envelopedData")
}

/// 按配置选择 S/MIME 加密后端：
/// - Windows 且未配置 `pfx_path`：原生证书库 `CryptEncryptMessage`（AES-128-CBC）；
/// - 其余情况（含配置了 `pfx_path`）：`openssl cms -encrypt`。
pub fn encrypt_content_for_config(
    content_bytes: &[u8],
    recipient_certs_der: &[Vec<u8>],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> Result<Vec<u8>> {
    #[cfg(windows)]
    if config.pfx_path.is_none() {
        return crate::smime_windows::encrypt_native(content_bytes, recipient_certs_der);
    }
    let _ = config;
    encrypt_content(content_bytes, recipient_certs_der, runner)
}

/// 从 PKCS#12 提取 signer 证书（`-clcerts`）并返回 DER（自身证书兜底用）。
///
/// 密码只经 env + `-passin env:VAR` 传递；临时文件 0700/0600 并自动清理。
pub fn extract_signer_cert_der_from_pfx(
    pfx_path: &Path,
    pfx_env_name: &str,
    pfx_password: &str,
    runner: &dyn CommandRunner,
) -> Result<Vec<u8>> {
    if pfx_password.is_empty() {
        return Err(Error::Config(
            "PKCS#12 password must not be empty".to_string(),
        ));
    }
    let env_name = pfx_env_name.trim();
    if env_name.is_empty() {
        return Err(Error::Config(
            "S/MIME pfx password environment variable name must not be empty".to_string(),
        ));
    }
    if !pfx_path.is_file() {
        return Err(Error::Config(format!(
            "S/MIME pfx file not found: {}",
            pfx_path.display()
        )));
    }
    let pfx_str = path_to_string(pfx_path, "pfx")?;
    let env = vec![(env_name.to_string(), pfx_password.to_string())];
    let passin = format!("env:{env_name}");
    let secrets = [pfx_password];

    let workspace = TempWorkspace::new("smime-cert")?;
    let signer_path = workspace.path("signer.pem");
    let signer_str = path_to_string(&signer_path, "signer")?;
    let args = vec![
        "pkcs12".to_string(),
        "-in".to_string(),
        pfx_str,
        "-nokeys".to_string(),
        "-clcerts".to_string(),
        "-passin".to_string(),
        passin,
        "-out".to_string(),
        signer_str,
    ];
    run_pkcs12_with_legacy_fallback(
        runner,
        &args,
        &env,
        &secrets,
        OPENSSL_TIMEOUT,
        "openssl pkcs12 signer certificate extraction failed",
    )?;
    tighten_file_permissions(&signer_path)?;
    ensure_non_empty_file(&signer_path, "signer certificate")?;
    let pem = fs::read(&signer_path).map_err(|err| {
        Error::Protocol(format!(
            "openssl reported success but signer certificate output is missing: {err}"
        ))
    })?;
    let der = pem_certificate_to_der(&pem)?;
    if der.is_empty() {
        return Err(Error::Protocol(
            "extracted signer certificate is empty".to_string(),
        ));
    }
    Ok(der)
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[cfg(unix)]
    fn assert_mode(path: &Path, expected: u32) {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            expected,
            "{} permissions",
            path.display()
        );
    }

    #[cfg(not(unix))]
    fn assert_mode(_path: &Path, _expected: u32) {}

    /// 强制走 openssl 验签（而非 Windows 原生证书库）以测试既有 mock pipeline。
    fn openssl_verify_config(ca_file: Option<PathBuf>) -> SmimeConfig {
        SmimeConfig {
            pfx_path: Some(PathBuf::from("unused-verify-only.p12")),
            ca_file,
            ..SmimeConfig::default()
        }
    }

    #[derive(Debug, Clone)]
    struct Call {
        program: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    }

    type CallHandler<'a> = Box<dyn Fn(&Call) -> Result<CommandOutput> + 'a>;

    struct MockRunner<'a> {
        calls: RefCell<Vec<Call>>,
        handler: CallHandler<'a>,
    }

    impl<'a> MockRunner<'a> {
        fn new(handler: impl Fn(&Call) -> Result<CommandOutput> + 'a) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                handler: Box::new(handler),
            }
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.borrow().clone()
        }
    }

    impl<'a> CommandRunner for MockRunner<'a> {
        fn run(
            &self,
            program: &str,
            args: &[String],
            env: &[(String, String)],
            stdin: Option<&[u8]>,
            _timeout: Duration,
        ) -> Result<CommandOutput> {
            let _ = stdin;
            let call = Call {
                program: program.to_string(),
                args: args.to_vec(),
                env: env.to_vec(),
            };
            self.calls.borrow_mut().push(call.clone());
            (self.handler)(&call)
        }
    }

    fn arg_value<'a>(call: &'a Call, flag: &str) -> Option<&'a str> {
        call.args
            .iter()
            .position(|arg| arg == flag)
            .and_then(|index| call.args.get(index + 1))
            .map(String::as_str)
    }

    fn temp_test_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-smime-test-{}-{}-{name}",
            std::process::id(),
            counter
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_result() -> SmimeResult {
        SmimeResult {
            kind: SmimeKind::Encrypted,
            status: SmimeStatus::DecryptedAndVerified,
            backend: Some(SmimeBackend::OpensslPfx),
            signer: Some(SignerInfo {
                subject: Some("CN=Alice, emailAddress=alice@example.com".to_string()),
                issuer: Some("CN=Test CA".to_string()),
                email: Some("alice@example.com".to_string()),
            }),
            body_text: Some("decrypted body".to_string()),
            warning: Some("certificate chain was not verified".to_string()),
            error: None,
            body_authoritative: false,
            inner: None,
        }
    }

    /// 最小但结构完整的 DER ContentInfo(signedData)，EncapsulatedContentInfo 无 eContent
    ///（结构上已证明 detached），用于触发内层 DER 验签分支。
    fn signed_data_content_info_der() -> Vec<u8> {
        vec![
            0x30, 0x23, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02, 0xa0,
            0x16, 0x30, 0x14, 0x02, 0x01, 0x01, 0x31, 0x00, 0x30, 0x0b, 0x06, 0x09, 0x2a, 0x86,
            0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01, 0x31, 0x00,
        ]
    }

    /// 最小但结构完整的 DER ContentInfo(envelopedData)，用于触发内层 DER 解密分支。
    fn enveloped_data_content_info_der() -> Vec<u8> {
        vec![
            0x30, 0x10, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x03, 0xa0,
            0x03, 0x02, 0x01, 0x00,
        ]
    }

    #[test]
    fn result_serializes_with_snake_case_status_and_skips_none() {
        let json = serde_json::to_value(sample_result()).unwrap();
        assert_eq!(json["kind"], "encrypted");
        assert_eq!(json["status"], "decrypted_and_verified");
        assert_eq!(json["backend"], "openssl_pfx");
        assert_eq!(json["body_text"], "decrypted body");
        assert_eq!(json["signer"]["email"], "alice@example.com");
        assert!(json.get("error").is_none());
    }

    #[test]
    fn backend_serializes_platform_names() {
        assert_eq!(
            serde_json::to_string(&SmimeBackend::Openssl).unwrap(),
            "\"openssl\""
        );
        assert_eq!(
            serde_json::to_string(&SmimeBackend::OpensslPfx).unwrap(),
            "\"openssl_pfx\""
        );
        assert_eq!(
            serde_json::to_string(&SmimeBackend::SecurityCms).unwrap(),
            "\"security_cms\""
        );
        assert_eq!(
            serde_json::to_string(&SmimeBackend::WindowsStore).unwrap(),
            "\"windows_store\""
        );
    }

    #[test]
    fn detects_kind_from_field_and_attachment_names() {
        assert_eq!(detect_kind_from_names(None, Vec::<&str>::new()), None);
        assert_eq!(
            detect_kind_from_names(Some("encrypted"), Vec::<&str>::new()),
            Some(SmimeKind::Encrypted)
        );
        assert_eq!(
            detect_kind_from_names(Some("signed"), Vec::<&str>::new()),
            Some(SmimeKind::Signed)
        );
        assert_eq!(
            detect_kind_from_names(None, ["SMIME.P7M"]),
            Some(SmimeKind::Encrypted)
        );
        assert_eq!(
            detect_kind_from_names(None, ["smime.p7s"]),
            Some(SmimeKind::Signed)
        );
        assert_eq!(detect_kind_from_names(None, ["msg.txt"]), None);
        assert_eq!(detect_kind_from_names(None, ["smime.p7m.txt"]), None);
        assert_eq!(detect_kind_from_names(None, ["smime.p7s.txt"]), None);
        assert_eq!(
            detect_kind_from_names(None, ["dir/smime.p7m"]),
            Some(SmimeKind::Encrypted)
        );
        assert_eq!(
            detect_kind_from_names(None, ["C:\\Mail\\SMIME.P7S"]),
            Some(SmimeKind::Signed)
        );
        // 同时出现时加密优先。
        assert_eq!(
            detect_kind_from_names(None, ["smime.p7s", "smime.p7m"]),
            Some(SmimeKind::Encrypted)
        );
        assert_eq!(
            detect_kind_from_names(Some("unknown"), ["foo.p7s"]),
            Some(SmimeKind::Signed)
        );
    }

    #[test]
    fn sanitize_diagnostic_redacts_secrets_and_control_chars() {
        let cleaned = sanitize_diagnostic(b"bad password s3cr3t\nline\t\x01end", &["s3cr3t"]);
        assert!(!cleaned.contains("s3cr3t"));
        assert!(cleaned.contains("[REDACTED]"));
        assert!(!cleaned.contains('\n'));
        assert!(!cleaned.contains('\x01'));
        let long = "a".repeat(1000);
        let truncated = sanitize_diagnostic(long.as_bytes(), &[]);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn mime_header_parsing_is_case_insensitive_and_unfolds() {
        let headers = parse_headers(
            b"Content-Type: multipart/alternative;\r\n boundary=\"abc\"\r\nX-Thing: v1\r\nX-Thing: v2\r\n",
        )
        .unwrap();
        assert_eq!(
            header_value(&headers, "CONTENT-TYPE"),
            Some("multipart/alternative; boundary=\"abc\"")
        );
        assert_eq!(header_value(&headers, "x-thing"), Some("v1"));
        assert!(parse_headers(b"Bad Header\r\n").is_err());
        assert!(parse_headers(b" continuation\r\n").is_err());
    }

    #[test]
    fn content_type_params_handle_quotes_semicolons_and_case() {
        let (mime, params) = parse_content_type(
            "Multipart/Signed; Protocol=\"application/pkcs7-signature\"; boundary=\"a;b\"; charset=UTF-8",
        );
        assert_eq!(mime, "multipart/signed");
        assert_eq!(
            param_value(&params, "protocol"),
            Some("application/pkcs7-signature")
        );
        assert_eq!(param_value(&params, "boundary"), Some("a;b"));
        assert_eq!(param_value(&params, "charset"), Some("UTF-8"));
        let (mime, params) = parse_content_type("");
        assert_eq!(mime, "");
        assert!(params.is_empty());
    }

    #[test]
    fn decodes_base64_quoted_printable_and_charsets() {
        assert_eq!(
            decode_cte(b"SGVs\r\nbG8=", Some("base64")).unwrap(),
            b"Hello"
        );
        assert_eq!(decode_cte(b"aGVsbG8", Some("BASE64")).unwrap(), b"hello");
        assert_eq!(
            decode_cte(b"Hello=\r\n world=21", Some("quoted-printable")).unwrap(),
            b"Hello world!"
        );
        assert_eq!(decode_cte(b"raw", Some("7bit")).unwrap(), b"raw");
        assert_eq!(decode_cte(b"raw", Some("8bit")).unwrap(), b"raw");
        assert_eq!(decode_cte(b"raw", None).unwrap(), b"raw");
        assert!(decode_cte(b"x", Some("x-unknown")).is_err());
        assert!(decode_cte(b"!!!", Some("base64")).is_err());

        assert_eq!(decode_charset("héllo".as_bytes(), Some("utf-8")), "héllo");
        assert_eq!(decode_charset(&[0xe9], Some("iso-8859-1")), "é");
        assert_eq!(decode_charset(&[0x80], Some("windows-1252")), "\u{20AC}");
        assert_eq!(decode_charset(&[0xff, b'a'], Some("utf-8")), "\u{FFFD}a");
    }

    #[test]
    fn mime_prefers_text_plain_in_alternative_and_strips_html() {
        let raw = b"Content-Type: multipart/alternative; boundary=alt\r\n\r\n\
--alt\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
Content-Transfer-Encoding: quoted-printable\r\n\r\n\
Plain=20body\r\n\
--alt\r\n\
Content-Type: text/html; charset=utf-8\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
PHA+Qm9keTwvcD4=\r\n\
--alt--\r\n";
        let text = parse_mime_body_text(raw).unwrap().unwrap();
        assert_eq!(text, "Plain body");

        let html_only = b"Content-Type: multipart/alternative; boundary=alt\r\n\r\n\
--alt\r\n\
Content-Type: text/html\r\n\r\n\
<div>Only &amp; <b>HTML</b></div><br>line2\r\n\
--alt--\r\n";
        let text = parse_mime_body_text(html_only).unwrap().unwrap();
        assert!(text.contains("Only & HTML"));
        assert!(text.contains("line2"));
        assert!(!text.contains('<'));
    }

    #[test]
    fn mime_mixed_prefers_text_and_ignores_attachments() {
        let raw = b"Content-Type: multipart/mixed; boundary=mix\r\n\r\n\
--mix\r\n\
Content-Type: text/plain\r\n\r\n\
hello mixed\r\n\
--mix\r\n\
Content-Type: application/octet-stream\r\n\
Content-Disposition: attachment; filename=a.bin\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
AQID\r\n\
--mix--\r\n";
        let text = parse_mime_body_text(raw).unwrap().unwrap();
        assert_eq!(text, "hello mixed");
    }

    #[test]
    fn malformed_multipart_and_missing_boundary_return_errors_without_panicking() {
        let missing_boundary = b"Content-Type: multipart/mixed\r\n\r\nbody";
        assert!(parse_mime_body_text(missing_boundary).is_err());

        let unclosed = b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nhi";
        assert!(parse_mime_body_text(unclosed).is_err());

        let no_boundary = b"--x\r\nbody";
        let mut scanner = MultipartParts::new(no_boundary, "x");
        assert!(scanner.next_part().is_none());
        assert!(scanner.status().is_err());
        let mut empty = MultipartParts::new(b"", "x");
        assert!(empty.next_part().is_none());
        assert!(empty.status().is_err());
        let mut closed = MultipartParts::new(b"--x--\r\n", "x");
        assert!(closed.next_part().is_none());
        assert!(closed.status().is_ok());
        assert_eq!(parse_mime_body_text(b"").unwrap(), Some(String::new()));
        // 畸形头部不 panic。
        let malformed = b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nBadLineWithoutColon\r\n\r\nhi\r\n--x--\r\n";
        let _ = parse_mime_body_text(malformed);
    }

    #[test]
    fn multipart_signed_parts_are_split_exactly() {
        let sig_b64 =
            base64::engine::general_purpose::STANDARD.encode([0x30, 0x03, 0x02, 0x01, 0x00]);
        let raw = format!(
            "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; micalg=sha-256; boundary=\"sig\"\r\n\r\n\
--sig\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
Hello signed\r\n\
--sig\r\n\
Content-Type: application/pkcs7-signature; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
{sig_b64}\r\n\
--sig--\r\n"
        );
        let entity = parse_entity(raw.as_bytes()).unwrap();
        let (content, sig_part) = parse_multipart_signed_parts(&entity).unwrap();
        assert!(String::from_utf8_lossy(content).contains("Hello signed"));
        let sig_entity = parse_entity(sig_part).unwrap();
        let sig_raw = decode_cte(
            sig_entity.body,
            header_value(&sig_entity.headers, "content-transfer-encoding"),
        )
        .unwrap();
        let sig = normalize_der_bytes(&sig_raw, MAX_MIME_TOTAL_BYTES).unwrap();
        assert_eq!(sig, vec![0x30, 0x03, 0x02, 0x01, 0x00]);

        let bad = parse_entity(
            b"Content-Type: multipart/signed; boundary=s\r\n\r\n--s\r\nContent-Type: text/plain\r\n\r\nonly\r\n--s--\r\n",
        )
        .unwrap();
        assert!(parse_multipart_signed_parts(&bad).is_err());
    }

    #[test]
    fn plain_text_and_signature_content_are_preserved() {
        let inspected = inspect_decrypted_payload(
            b"just plain text\r\nwith lines",
            &SmimeConfig::default(),
            &MockRunner::new(|_| Ok(CommandOutput::success(Vec::new()))),
        );
        assert_eq!(
            inspected.body_text.as_deref(),
            Some("just plain text\r\nwith lines")
        );
        assert!(inspected.verify.is_none());
        assert!(inspected.error.is_none());
    }

    #[test]
    fn decrypted_plaintext_starting_with_ascii_zero_is_preserved_not_sniffed_as_der() {
        let runner = MockRunner::new(|_| {
            Err(Error::Protocol(
                "openssl must not run for plaintext starting with 0".to_string(),
            ))
        });
        for input in [
            &b"0 plain text body\r\nsecond line"[..],
            &b"0"[..],
            &b"0Content-Type: text/plain\r\n\r\nzero-prefixed text"[..],
        ] {
            let inspected = inspect_decrypted_payload(input, &SmimeConfig::default(), &runner);
            assert!(inspected.verify.is_none(), "input={input:?}");
            assert!(inspected.error.is_none(), "input={input:?}");
            assert_eq!(
                inspected.body_text.as_deref(),
                Some(std::str::from_utf8(input).unwrap())
            );
        }
        assert!(runner.calls().is_empty());

        // 以 '0' 开头、后面紧跟合法 DER 字节的整体不是 DER，不得误判为 signedData。
        let mut prefixed = vec![b'0'];
        prefixed.extend_from_slice(&signed_data_content_info_der());
        let inspected = inspect_decrypted_payload(&prefixed, &SmimeConfig::default(), &runner);
        assert!(inspected.verify.is_none());
        assert!(inspected.error.is_none());
        assert!(runner.calls().is_empty());

        // 首字节 0x30 但长度/结构不合法的输入同样不触发 DER 验签。
        let malformed = [0x30u8, 0x82, 0x01];
        let inspected = inspect_decrypted_payload(&malformed, &SmimeConfig::default(), &runner);
        assert!(inspected.verify.is_none());
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn der_signed_data_sniffing_requires_content_info_structure() {
        let der = signed_data_content_info_der();
        assert!(is_der_signed_data(&der));
        assert!(!is_der_signed_data(b"0 plain text"));
        assert!(!is_der_signed_data(&der[..der.len() - 1]));
        assert!(!is_der_signed_data(&[0x30, 0x80, 0x06, 0x09]));

        // 非最短长度编码（0x81 0x10 表示 16）不是 DER。
        let mut non_minimal = vec![0x30, 0x81, 0x10];
        non_minimal.extend_from_slice(&der[2..]);
        assert!(!is_der_signed_data(&non_minimal));

        // 不是 signedData OID 的 DER SEQUENCE 不应被当作内层签名。
        let mut wrong_oid = der.clone();
        let oid_last = 2 + 11 - 1;
        wrong_oid[oid_last] = 0x01;
        assert!(!is_der_signed_data(&wrong_oid));

        // 真实结构仍能进入验签分支。
        let runner = MockRunner::new(|call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=CA\n".to_vec(),
                ));
            }
            Ok(CommandOutput::success(Vec::new()))
        });
        let inspected = inspect_decrypted_payload(&der, &SmimeConfig::default(), &runner);
        assert!(inspected.verify.is_some());
    }

    #[test]
    fn signed_data_sniffing_accepts_valid_ber_indefinite_length() {
        let mut minimal = vec![0x30, 0x80];
        minimal.extend_from_slice(&DER_SIGNED_DATA_OID);
        minimal.extend_from_slice(&[0xa0, 0x80, 0x30, 0x80, 0x02, 0x01, 0x00, 0x00, 0x00]);
        minimal.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        assert!(is_der_signed_data(&minimal));
        assert!(!is_der_signed_data(&minimal[..minimal.len() - 1]));

        // 完整 opaque signedData：嵌套 SEQUENCE 与 [0] eContent 均为 BER 不定长。
        let mut econtent = vec![0xa0, 0x80, 0x04, 0x03, b'a', b'b', b'c'];
        econtent.extend_from_slice(&[0x00, 0x00]);
        let mut encap = vec![0x30, 0x80];
        encap.extend_from_slice(&[
            0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01,
        ]);
        encap.extend_from_slice(&econtent);
        encap.extend_from_slice(&[0x00, 0x00]);
        let mut signed_data = vec![0x30, 0x80, 0x02, 0x01, 0x01, 0x31, 0x00];
        signed_data.extend_from_slice(&encap);
        signed_data.extend_from_slice(&[0x31, 0x00, 0x00, 0x00]);
        let mut content_info = vec![0x30, 0x80];
        content_info.extend_from_slice(&DER_SIGNED_DATA_OID);
        content_info.extend_from_slice(&[0xa0, 0x80]);
        content_info.extend_from_slice(&signed_data);
        content_info.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        assert!(is_der_signed_data(&content_info));
        assert_eq!(
            opaque_signed_data_der(&content_info),
            Some(content_info.clone())
        );
        assert_eq!(opaque_signed_data_der(&minimal), None);
    }

    #[test]
    fn signed_data_sniffing_rejects_malformed_and_deep_ber() {
        // primitive 标签不允许不定长（constructed 位必须置位）。
        assert!(ber_tlv(&[0x04, 0x80, 0x00, 0x00], 0, 0).is_none());
        // 缺失内层 EOC。
        assert!(ber_tlv(&[0x30, 0x80, 0x02, 0x01, 0x00], 0, 0).is_none());
        // 超过深度上限的嵌套不定长结构。
        fn wrap_indefinite(inner: &[u8]) -> Vec<u8> {
            let mut out = vec![0x30, 0x80];
            out.extend_from_slice(inner);
            out.extend_from_slice(&[0x00, 0x00]);
            out
        }
        let mut deep = Vec::new();
        for _ in 0..(MAX_BER_DEPTH + 2) {
            deep = wrap_indefinite(&deep);
        }
        assert!(ber_tlv(&deep, 0, 0).is_none());
        // der_child_tlvs 必须延续传入深度，不能每层重置为 0。
        let nested = [0x30u8, 0x80, 0x30, 0x80, 0x00, 0x00, 0x00, 0x00];
        assert!(der_child_tlvs(&nested, 0, MAX_BER_DEPTH).is_none());

        // ContentInfo 内层非最短长度编码仍按 DER 拒绝。
        let mut nested_non_minimal = vec![0x30, 0x11, 0x06, 0x09];
        nested_non_minimal.extend_from_slice(&DER_SIGNED_DATA_OID[2..]);
        nested_non_minimal.extend_from_slice(&[0xa0, 0x81, 0x03, 0x02, 0x01, 0x00]);
        assert!(!is_der_signed_data(&nested_non_minimal));

        // 错误 constructed 标志：OID 带 constructed 位、[0] 缺 constructed 位均拒绝。
        let der = signed_data_content_info_der();
        let mut constructed_oid = der.clone();
        constructed_oid[2] = 0x26;
        assert!(!is_der_signed_data(&constructed_oid));
        let mut primitive_explicit = der;
        primitive_explicit[13] = 0x80;
        assert!(!is_der_signed_data(&primitive_explicit));
    }

    #[test]
    fn pfx_decrypt_uses_env_password_and_cleans_temp_files() {
        let dir = temp_test_dir("pfx_decrypt");
        let pfx = dir.join("id.p12");
        fs::write(&pfx, b"fake-p12").unwrap();
        let plain = b"Content-Type: text/plain\r\n\r\nDecrypted body\r\n".to_vec();
        let plain_for_handler = plain.clone();
        let seen: RefCell<Vec<PathBuf>> = RefCell::new(Vec::new());
        let seen_ref = &seen;

        let runner = MockRunner::new(move |call| {
            assert_eq!(call.program, "openssl");
            let out = arg_value(call, "-out").unwrap().to_string();
            if call.args.first().map(String::as_str) == Some("pkcs12") {
                assert!(call.args.iter().any(|arg| arg == "-passin"));
                assert!(call.args.iter().any(|arg| arg == "env:MY_P12_ENV"));
                assert!(!call.args.iter().any(|arg| arg.contains("s3cr3t")));
                assert_eq!(
                    call.env,
                    vec![("MY_P12_ENV".to_string(), "s3cr3t".to_string())]
                );
                if call.args.iter().any(|arg| arg == "-nocerts") {
                    fs::write(&out, b"-----BEGIN PRIVATE KEY-----\n").unwrap();
                } else {
                    fs::write(&out, b"-----BEGIN CERTIFICATE-----\n").unwrap();
                }
                Ok(CommandOutput::success(Vec::new()))
            } else {
                assert_eq!(call.args.get(1).map(String::as_str), Some("-decrypt"));
                assert!(call.args.iter().any(|arg| arg == "-binary"));
                let input = PathBuf::from(arg_value(call, "-in").unwrap());
                let key = PathBuf::from(arg_value(call, "-inkey").unwrap());
                let recip = PathBuf::from(arg_value(call, "-recip").unwrap());
                let dir = input.parent().unwrap();
                // 所有临时文件都在同一 0700 目录中且 0600。
                assert_mode(dir, 0o700);
                for path in [&input, &key, &recip] {
                    assert_mode(path, 0o600);
                }
                seen_ref.borrow_mut().push(dir.to_path_buf());
                assert_eq!(fs::read(&input).unwrap(), b"p7m-der-bytes");
                assert_eq!(call.env, Vec::<(String, String)>::new());
                fs::write(&out, &plain_for_handler).unwrap();
                Ok(CommandOutput::success(Vec::new()))
            }
        });

        let config = SmimeConfig {
            pfx_path: Some(pfx.clone()),
            pfx_password_env: Some("MY_P12_ENV".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let decrypted =
            decrypt_p7m_bytes_with_password(b"p7m-der-bytes", &config, Some("s3cr3t"), &runner)
                .expect("decrypt should succeed");
        assert_eq!(decrypted.bytes, plain);
        assert_eq!(decrypted.backend, SmimeBackend::OpensslPfx);

        let calls = runner.calls();
        assert_eq!(calls.len(), 3);
        for call in &calls {
            assert!(!call.args.iter().any(|arg| arg.contains("s3cr3t")));
        }
        let seen = seen.borrow();
        assert_eq!(seen.len(), 1);
        // 临时目录在返回后已清理。
        assert!(!seen[0].exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pfx_decrypt_failure_is_sanitized_and_cleans_temp_files() {
        let dir = temp_test_dir("pfx_fail");
        let pfx = dir.join("id.p12");
        fs::write(&pfx, b"fake-p12").unwrap();
        let captured_dir: RefCell<Option<PathBuf>> = RefCell::new(None);
        let captured_ref = &captured_dir;
        let runner = MockRunner::new(move |call| {
            let out = arg_value(call, "-out").unwrap().to_string();
            if call.args.first().map(String::as_str) == Some("pkcs12") {
                fs::write(&out, b"pem").unwrap();
                Ok(CommandOutput::success(Vec::new()))
            } else {
                let input = PathBuf::from(arg_value(call, "-in").unwrap());
                *captured_ref.borrow_mut() = Some(input.parent().unwrap().to_path_buf());
                Ok(CommandOutput::failure(
                    1,
                    b"decrypt failed for password s3cr3t; bad mac".to_vec(),
                ))
            }
        });
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("MY_P12_ENV".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let err = decrypt_p7m_bytes_with_password(b"p7m", &config, Some("s3cr3t"), &runner)
            .expect_err("should fail");
        let message = err.to_string();
        assert!(message.contains("openssl cms decrypt failed"));
        assert!(message.contains("bad mac"));
        assert!(!message.contains("s3cr3t"), "message={message}");
        assert!(message.contains("[REDACTED]"), "message={message}");
        let captured = captured_dir.borrow().clone().expect("captured temp dir");
        assert!(!captured.exists(), "temp dir should be cleaned on failure");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pkcs12_extraction_retries_with_legacy_and_stays_sanitized() {
        let dir = temp_test_dir("pfx_legacy");
        let pfx = dir.join("id.p12");
        fs::write(&pfx, b"fake-p12").unwrap();
        let plain = b"Content-Type: text/plain\r\n\r\nLegacy decrypted\r\n".to_vec();
        let plain_clone = plain.clone();
        let pkcs12_calls: RefCell<Vec<Vec<String>>> = RefCell::new(Vec::new());
        let calls_ref = &pkcs12_calls;
        let runner = MockRunner::new(move |call| {
            assert_eq!(call.program, "openssl");
            if call.args.first().map(String::as_str) == Some("pkcs12") {
                calls_ref.borrow_mut().push(call.args.clone());
                if !call.args.iter().any(|arg| arg == "-legacy") {
                    return Ok(CommandOutput::failure(
                        1,
                        b"pkcs12: unsupported algorithm (pass s3cr3t)".to_vec(),
                    ));
                }
                let out = arg_value(call, "-out").unwrap();
                if call.args.iter().any(|arg| arg == "-nocerts") {
                    fs::write(out, b"-----BEGIN PRIVATE KEY-----\n").unwrap();
                } else {
                    fs::write(out, b"-----BEGIN CERTIFICATE-----\n").unwrap();
                }
                return Ok(CommandOutput::success(Vec::new()));
            }
            assert_eq!(call.args.get(1).map(String::as_str), Some("-decrypt"));
            assert!(call.args.iter().any(|arg| arg == "-binary"));
            fs::write(arg_value(call, "-out").unwrap(), &plain_clone).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("MY_P12_ENV".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let decrypted = decrypt_p7m_bytes_with_password(b"p7m", &config, Some("s3cr3t"), &runner)
            .expect("legacy fallback should succeed");
        assert_eq!(decrypted.bytes, plain);
        let calls = pkcs12_calls.borrow();
        assert_eq!(calls.len(), 4);
        assert!(!calls[0].iter().any(|arg| arg == "-legacy"));
        assert!(calls[1].iter().any(|arg| arg == "-legacy"));
        assert!(!calls[2].iter().any(|arg| arg == "-legacy"));
        assert!(calls[3].iter().any(|arg| arg == "-legacy"));
        for call in calls.iter() {
            assert!(!call.iter().any(|arg| arg.contains("s3cr3t")));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pkcs12_legacy_double_failure_reports_sanitized_error() {
        let dir = temp_test_dir("pfx_legacy_fail");
        let pfx = dir.join("id.p12");
        fs::write(&pfx, b"fake-p12").unwrap();
        let runner = MockRunner::new(|call| {
            if call.args.first().map(String::as_str) == Some("pkcs12") {
                Ok(CommandOutput::failure(
                    1,
                    b"bad decrypt for s3cr3t; unsupported".to_vec(),
                ))
            } else {
                Err(Error::Protocol("cms must not run".to_string()))
            }
        });
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("MY_P12_ENV".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let err = decrypt_p7m_bytes_with_password(b"p7m", &config, Some("s3cr3t"), &runner)
            .expect_err("both attempts should fail");
        let message = err.to_string();
        assert!(message.contains("openssl pkcs12 private key extraction failed"));
        assert!(message.contains("-legacy"));
        assert!(!message.contains("s3cr3t"), "message={message}");
        assert!(message.contains("[REDACTED]"), "message={message}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn decrypt_errors_for_empty_input_missing_pfx_missing_password_env() {
        let runner = MockRunner::new(|_| Err(Error::Protocol("should not run".to_string())));
        let config = SmimeConfig::default();
        let err = decrypt_p7m_bytes_with_password(b"", &config, None, &runner).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));

        let dir = temp_test_dir("missing_pfx");
        let config = SmimeConfig {
            pfx_path: Some(dir.join("missing.p12")),
            pfx_password_env: Some("MY_P12_ENV".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let err = decrypt_p7m_bytes_with_password(b"p7m", &config, Some("x"), &runner).unwrap_err();
        assert!(err.to_string().contains("pfx file not found"));

        let config = SmimeConfig {
            pfx_path: Some(dir.join("a.p12")),
            pfx_password_env: Some("DEFINITELY_UNSET_EAS_TEST_ENV".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let err = decrypt_p7m_bytes(b"p7m", &config, &runner).unwrap_err();
        assert!(err.to_string().contains("DEFINITELY_UNSET_EAS_TEST_ENV"));
        assert!(err.to_string().contains("pfx_path"));
        assert!(runner.calls().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(not(windows))]
    fn security_cms_backend_uses_stdout_and_cleans_temp_file() {
        let plain = b"Content-Type: text/plain\r\n\r\nFrom keychain\r\n".to_vec();
        let plain_clone = plain.clone();
        let captured: RefCell<Option<PathBuf>> = RefCell::new(None);
        let captured_ref = &captured;
        let runner = MockRunner::new(move |call| {
            assert_eq!(call.program, "security");
            assert_eq!(call.args.first().map(String::as_str), Some("cms"));
            assert_eq!(call.args.get(1).map(String::as_str), Some("-D"));
            let path = PathBuf::from(arg_value(call, "-i").unwrap());
            assert_mode(&path, 0o600);
            assert_eq!(fs::read(&path).unwrap(), b"enveloped-der");
            *captured_ref.borrow_mut() = Some(path.parent().unwrap().to_path_buf());
            Ok(CommandOutput::success(plain_clone.clone()))
        });
        let decrypted = decrypt_p7m_bytes_with_password(
            b"enveloped-der",
            &SmimeConfig::default(),
            None,
            &runner,
        )
        .expect("decrypt");
        assert_eq!(decrypted.bytes, plain);
        assert_eq!(decrypted.backend, SmimeBackend::SecurityCms);
        let path = captured.borrow().clone().unwrap();
        assert!(!path.exists());

        let failing = MockRunner::new(|_| {
            Ok(CommandOutput::failure(
                1,
                b"security: SecKeychainItemCopyContent: keychain locked".to_vec(),
            ))
        });
        let err = decrypt_p7m_bytes_with_password(
            b"enveloped-der",
            &SmimeConfig::default(),
            None,
            &failing,
        )
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("security cms failed"));
        assert!(message.contains("pfx_path"));
        assert!(message.contains("keychain"));
    }

    #[test]
    fn opaque_signed_payload_without_ca_verifies_and_marks_chain_unverified() {
        let content = b"Content-Type: text/plain; charset=utf-8\r\n\r\nVerified body\r\n";
        let content_clone = content.to_vec();
        let runner = MockRunner::new(move |call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=Test CA\n"
                        .to_vec(),
                ));
            }
            assert_eq!(call.args.get(1).map(String::as_str), Some("-verify"));
            assert!(call.args.iter().any(|arg| arg == "-noverify"));
            assert!(!call.args.iter().any(|arg| arg == "-CAfile"));
            let out = arg_value(call, "-out").unwrap();
            fs::write(out, &content_clone).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let inspected = inspect_decrypted_payload(
            &signed_data_content_info_der(),
            &openssl_verify_config(None),
            &runner,
        );
        assert_eq!(inspected.body_text.as_deref(), Some("Verified body\r\n"));
        let verify = inspected.verify.expect("verify outcome");
        assert_eq!(verify.status, SmimeVerifyStatus::Valid);
        assert!(verify
            .warning
            .as_deref()
            .unwrap()
            .contains("certificate chain was not verified"));
        let signer = verify.signer.expect("signer");
        assert_eq!(signer.email.as_deref(), Some("alice@example.com"));
        assert_eq!(signer.issuer.as_deref(), Some("CN=Test CA"));
    }

    #[test]
    fn inspect_decrypted_payload_keeps_verify_warning_out_of_payload_warning() {
        let content = b"Content-Type: text/plain\r\n\r\nInner signed body\r\n".to_vec();
        let runner = MockRunner::new(move |call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=Test CA\n"
                        .to_vec(),
                ));
            }
            fs::write(arg_value(call, "-out").unwrap(), &content).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let inspected = inspect_decrypted_payload(
            &signed_data_content_info_der(),
            &openssl_verify_config(None),
            &runner,
        );
        assert_eq!(
            inspected.body_text.as_deref(),
            Some("Inner signed body\r\n")
        );
        assert_eq!(inspected.warning, None);
        let verify = inspected.verify.expect("verify outcome");
        assert_eq!(
            verify.warning.as_deref(),
            Some("certificate chain was not verified (no [smime] ca_file configured)")
        );
    }

    #[test]
    fn inspect_decrypted_payload_keeps_parse_failure_warning_separate_from_verify_warning() {
        let malformed = b"Content-Type: text/plain\r\nmalformed header line\r\n\r\nbody".to_vec();
        let runner = MockRunner::new(move |call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=Test CA\n".to_vec(),
                ));
            }
            fs::write(arg_value(call, "-out").unwrap(), &malformed).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let inspected = inspect_decrypted_payload(
            &signed_data_content_info_der(),
            &openssl_verify_config(None),
            &runner,
        );
        assert_eq!(inspected.body_text, None);
        assert!(inspected.error.is_none());
        let warning = inspected.warning.expect("payload parse warning");
        assert!(
            warning.starts_with("failed to parse signed MIME content: "),
            "warning={warning}"
        );
        assert!(!warning.contains("certificate chain"), "warning={warning}");
        let verify = inspected.verify.expect("verify outcome");
        assert_eq!(
            verify.warning.as_deref(),
            Some("certificate chain was not verified (no [smime] ca_file configured)")
        );
    }

    #[test]
    fn mime_signed_payload_branches_keep_parse_and_verify_warnings_separate() {
        // multipart/signed：验签 warning 只由 verify.warning 持有。
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode([0x30, 0x82, 0x03]);
        let multipart = format!(
            "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=s\r\n\r\n\
--s\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Signed inner body\r\n\
--s\r\n\
Content-Type: application/pkcs7-signature\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{sig_b64}\r\n\
--s--\r\n"
        );
        let runner = MockRunner::new(|call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=Test CA\n"
                        .to_vec(),
                ));
            }
            Ok(CommandOutput::success(Vec::new()))
        });
        let inspected =
            inspect_decrypted_payload(multipart.as_bytes(), &openssl_verify_config(None), &runner);
        assert_eq!(inspected.body_text.as_deref(), Some("Signed inner body"));
        assert_eq!(inspected.warning, None);
        let verify = inspected.verify.expect("multipart verify");
        assert_eq!(
            verify.warning.as_deref(),
            Some("certificate chain was not verified (no [smime] ca_file configured)")
        );

        // application/pkcs7-mime; smime-type=signed-data：解析失败 warning 保留，且不含验签 warning。
        let der_b64 =
            base64::engine::general_purpose::STANDARD.encode(signed_data_content_info_der());
        let pkcs7_mime = format!(
            "Content-Type: application/pkcs7-mime; smime-type=signed-data; name=smime.p7s\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{der_b64}\r\n"
        );
        let malformed = b"Content-Type: text/plain\r\nmalformed header line\r\n\r\nbody".to_vec();
        let parse_fail_runner = MockRunner::new(move |call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=Test CA\n".to_vec(),
                ));
            }
            fs::write(arg_value(call, "-out").unwrap(), &malformed).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let inspected = inspect_decrypted_payload(
            pkcs7_mime.as_bytes(),
            &openssl_verify_config(None),
            &parse_fail_runner,
        );
        assert_eq!(inspected.body_text, None);
        let warning = inspected.warning.expect("payload parse warning");
        assert!(
            warning.starts_with("failed to parse signed MIME content: "),
            "warning={warning}"
        );
        assert!(!warning.contains("certificate chain"), "warning={warning}");
        let verify = inspected.verify.expect("pkcs7-mime verify");
        assert_eq!(
            verify.warning.as_deref(),
            Some("certificate chain was not verified (no [smime] ca_file configured)")
        );
    }

    #[test]
    fn opaque_signed_payload_with_ca_uses_cafile_and_handles_chain_failure_fallback() {
        let dir = temp_test_dir("ca");
        let ca = dir.join("ca.pem");
        fs::write(&ca, b"-----BEGIN CERTIFICATE-----\n").unwrap();
        let config = openssl_verify_config(Some(ca));
        let content = b"Content-Type: text/plain\r\n\r\nChain fallback body\r\n";
        let content_clone = content.to_vec();
        let seen_args: RefCell<Vec<Vec<String>>> = RefCell::new(Vec::new());
        let seen_ref = &seen_args;
        let runner = MockRunner::new(move |call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=Test CA\n".to_vec(),
                ));
            }
            seen_ref.borrow_mut().push(call.args.clone());
            if call.args.iter().any(|arg| arg == "-CAfile") {
                assert!(call.args.iter().any(|arg| arg == "-purpose"));
                assert!(!call.args.iter().any(|arg| arg == "-noverify"));
                Ok(CommandOutput::failure(
                    1,
                    b"certificate verify error: unable to get local issuer".to_vec(),
                ))
            } else {
                assert!(call.args.iter().any(|arg| arg == "-noverify"));
                let out = arg_value(call, "-out").unwrap();
                fs::write(out, &content_clone).unwrap();
                Ok(CommandOutput::success(Vec::new()))
            }
        });
        let inspected =
            inspect_decrypted_payload(&signed_data_content_info_der(), &config, &runner);
        assert_eq!(
            inspected.body_text.as_deref(),
            Some("Chain fallback body\r\n")
        );
        let verify = inspected.verify.expect("verify");
        assert_eq!(verify.status, SmimeVerifyStatus::Invalid);
        assert!(verify.error.as_deref().unwrap().contains("chain"));
        assert!(verify.warning.is_some());
        assert_eq!(seen_args.borrow().len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multipart_signed_payload_verifies_detached_signature_and_keeps_body_on_failure() {
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode([0x30, 0x82, 0x03]);
        let raw = format!(
            "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=s\r\n\r\n\
--s\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Signed inner body\r\n\
--s\r\n\
Content-Type: application/pkcs7-signature\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{sig_b64}\r\n\
--s--\r\n"
        );
        let raw_bytes = raw.as_bytes().to_vec();
        let sig_b64_clone = sig_b64.clone();
        let content_seen: RefCell<Vec<Vec<u8>>> = RefCell::new(Vec::new());
        let seen_ref = &content_seen;
        let runner = MockRunner::new(move |call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            let sig_path = PathBuf::from(arg_value(call, "-in").unwrap());
            assert_eq!(fs::read(&sig_path).unwrap(), vec![0x30, 0x82, 0x03]);
            let content_path = PathBuf::from(arg_value(call, "-content").unwrap());
            let content = fs::read(&content_path).unwrap();
            seen_ref.borrow_mut().push(content.clone());
            let text = String::from_utf8_lossy(&content);
            assert!(text.contains("Signed inner body"));
            assert!(!text.contains(&sig_b64_clone));
            Ok(CommandOutput::success(Vec::new()))
        });

        let inspected =
            inspect_decrypted_payload(&raw_bytes, &openssl_verify_config(None), &runner);
        assert_eq!(inspected.body_text.as_deref(), Some("Signed inner body"));
        let verify = inspected.verify.expect("verify");
        assert_eq!(verify.status, SmimeVerifyStatus::Valid);
        assert_eq!(
            verify.signer.unwrap().email.as_deref(),
            Some("alice@example.com")
        );
        // 至少尝试了原始内容候选。
        assert!(!content_seen.borrow().is_empty());

        // 验签失败：仍展示正文，但状态为 Invalid。
        let failing_runner = MockRunner::new(|call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=CA\n".to_vec(),
                ));
            }
            Ok(CommandOutput::failure(
                1,
                b"CMS routines:content verify error".to_vec(),
            ))
        });
        let inspected =
            inspect_decrypted_payload(&raw_bytes, &openssl_verify_config(None), &failing_runner);
        assert_eq!(inspected.body_text.as_deref(), Some("Signed inner body"));
        let verify = inspected.verify.expect("verify");
        assert_eq!(verify.status, SmimeVerifyStatus::Invalid);
        assert!(verify.error.is_some());
    }

    #[test]
    fn extracted_from_plain_eml_inner_mime_without_headers_falls_back_to_text() {
        let inspected = inspect_decrypted_payload(
            b"Content-Type: text/plain; charset=utf-8\r\n\r\nBody here\r\n",
            &SmimeConfig::default(),
            &MockRunner::new(|_| Err(Error::Protocol("should not run".to_string()))),
        );
        assert_eq!(inspected.body_text.as_deref(), Some("Body here\r\n"));
        assert!(inspected.verify.is_none());
        assert!(inspected.error.is_none());
    }

    #[test]
    fn detached_verify_handles_valid_invalid_unverified_and_malformed() {
        let sig = [0x30, 0x82, 0x01];
        let signer_output =
            b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=Test CA\n".to_vec();
        let signer_clone = signer_output.clone();
        let valid_runner = MockRunner::new(move |call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(signer_clone.clone()));
            }
            assert_eq!(call.args.get(1).map(String::as_str), Some("-verify"));
            assert!(call.args.iter().any(|arg| arg == "-content"));
            assert!(call.args.iter().any(|arg| arg == "-noverify"));
            Ok(CommandOutput::success(Vec::new()))
        });
        let outcome = verify_detached_p7s(
            &sig,
            Some(b"original"),
            &openssl_verify_config(None),
            &valid_runner,
        );
        assert_eq!(outcome.status, SmimeVerifyStatus::Valid);
        assert_eq!(
            outcome.signer.unwrap().email.as_deref(),
            Some("alice@example.com")
        );
        assert!(outcome.warning.unwrap().contains("not verified"));

        let fail_runner = MockRunner::new(|call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=CA\n".to_vec(),
                ));
            }
            Ok(CommandOutput::failure(1, b"content verify error".to_vec()))
        });
        let outcome = verify_detached_p7s(
            &sig,
            Some(b"tampered"),
            &openssl_verify_config(None),
            &fail_runner,
        );
        assert_eq!(outcome.status, SmimeVerifyStatus::Invalid);
        assert!(outcome.error.unwrap().contains("content verify error"));
        assert!(outcome.signer.is_some());

        // 无候选原文：不得标 valid。
        let outcome = verify_detached_p7s(&sig, None, &openssl_verify_config(None), &fail_runner);
        assert_eq!(outcome.status, SmimeVerifyStatus::Unverified);
        assert!(outcome.warning.unwrap().contains("not available"));
        assert!(outcome.signer.is_some());

        // 畸形签名输入：不 panic、不标 valid。
        let outcome = verify_detached_p7s(
            b"not-der-not-base64!!!",
            Some(b"x"),
            &openssl_verify_config(None),
            &fail_runner,
        );
        assert_eq!(outcome.status, SmimeVerifyStatus::Unverified);
        assert!(outcome.error.is_some());

        let outcome =
            verify_detached_p7s(b"", Some(b"x"), &openssl_verify_config(None), &fail_runner);
        assert_eq!(outcome.status, SmimeVerifyStatus::Unverified);
    }

    #[test]
    fn detached_verify_reports_missing_ca_file() {
        let dir = temp_test_dir("missing_ca");
        let config = SmimeConfig {
            ca_file: Some(dir.join("missing-ca.pem")),
            default_mode: None,
            ..SmimeConfig::default()
        };
        let runner = MockRunner::new(|call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=A\nissuer=CN=B\n".to_vec(),
                ));
            }
            Ok(CommandOutput::success(Vec::new()))
        });
        let outcome = verify_detached_p7s(&[0x30, 0x82], Some(b"x"), &config, &runner);
        assert_eq!(outcome.status, SmimeVerifyStatus::Unverified);
        assert!(outcome.error.unwrap().contains("ca_file not found"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn signer_info_parses_dn_variants() {
        let info = signer_info_from_text(
            "subject=emailAddress=alice@example.com, CN=Alice\nissuer=CN=CA, O=Org\n",
        )
        .unwrap();
        assert_eq!(info.email.as_deref(), Some("alice@example.com"));
        assert_eq!(info.issuer.as_deref(), Some("CN=CA, O=Org"));
        let info = signer_info_from_text("subject=CN=NoMail\nissuer=CN=CA\n").unwrap();
        assert!(info.email.is_none());
        assert!(signer_info_from_text("no certs here").is_none());
    }

    #[test]
    fn cmsout_signer_selection_matches_issuer_and_serial_not_first_cert() {
        let cmsout = "\
CMS_ContentInfo:
  d.signedData:
    certificates:
      d.certificate:
        cert_info:
          serialNumber: 0xBBBB
          issuer:           CN=Test CA
          subject:           CN=Intermediate, emailAddress=int@example.com
      d.certificate:
        cert_info:
          serialNumber: 0xAAAA
          issuer:           CN=Test CA
          subject:           CN=Alice, emailAddress=alice@example.com
    signerInfos:
        version: 1
        d.issuerAndSerialNumber:
          issuer:           CN=Test CA
          serialNumber: 0xAAAA
";
        let signer = select_signer_from_cmsout_text(cmsout).expect("matched signer");
        assert_eq!(
            signer.subject.as_deref(),
            Some("CN=Alice, emailAddress=alice@example.com")
        );
        assert_eq!(signer.issuer.as_deref(), Some("CN=Test CA"));
        assert_eq!(signer.email.as_deref(), Some("alice@example.com"));

        // issuer 不同即使 serial 相同也不能误匹配。
        let mismatched = cmsout.replace(
            "          issuer:           CN=Test CA\n          serialNumber: 0xAAAA",
            "          issuer:           CN=Other CA\n          serialNumber: 0xAAAA",
        );
        assert!(select_signer_from_cmsout_text(&mismatched).is_none());
    }

    #[test]
    fn extract_signer_info_uses_signer_identifier_for_multi_cert_chain() {
        let cmsout = "\
CMS_ContentInfo:
  d.signedData:
    certificates:
      d.certificate:
        cert_info:
          serialNumber: 0xBBBB
          issuer:           CN=Test CA
          subject:           CN=Intermediate
      d.certificate:
        cert_info:
          serialNumber: 0xAAAA
          issuer:           CN=Test CA
          subject:           CN=Alice, emailAddress=alice@example.com
    signerInfos:
        d.issuerAndSerialNumber:
          issuer:           CN=Test CA
          serialNumber: 0xAAAA
";
        let pkcs7 = "subject=CN=Intermediate\nissuer=CN=Test CA\n\n\
subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=Test CA\n";
        let runner = MockRunner::new(move |call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(pkcs7.as_bytes().to_vec()));
            }
            assert_eq!(call.args.first().map(String::as_str), Some("cms"));
            assert_eq!(call.args.get(1).map(String::as_str), Some("-cmsout"));
            assert!(call.args.iter().any(|arg| arg == "-print"));
            Ok(CommandOutput::success(cmsout.as_bytes().to_vec()))
        });
        let signer = extract_signer_info(&[0x30, 0x03, 0x02, 0x01, 0x00], &runner).expect("signer");
        assert_eq!(
            signer.subject.as_deref(),
            Some("CN=Alice, emailAddress=alice@example.com")
        );
        assert_eq!(signer.email.as_deref(), Some("alice@example.com"));

        // cmsout 不可用时退回 pkcs7 输出中的第一张证书，不 panic。
        let fallback_runner = MockRunner::new(|call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Intermediate\nissuer=CN=Test CA\n\
subject=CN=Alice\nissuer=CN=Test CA\n"
                        .to_vec(),
                ));
            }
            Ok(CommandOutput::failure(1, b"cmsout unavailable".to_vec()))
        });
        let signer = extract_signer_info(&[0x30, 0x03, 0x02, 0x01, 0x00], &fallback_runner)
            .expect("fallback signer");
        assert_eq!(signer.subject.as_deref(), Some("CN=Intermediate"));
    }

    // ---- 真实 openssl 端到端（不可用时跳过并打印） ----

    fn openssl_available() -> bool {
        let output = Command::new("openssl").arg("version").output();
        match output {
            Ok(output) if output.status.success() => {
                let text = String::from_utf8_lossy(&output.stdout);
                !text.contains("LibreSSL") && text.contains("OpenSSL")
            }
            _ => false,
        }
    }

    fn run_openssl(args: &[&str], cwd: &Path) {
        let output = Command::new("openssl")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("spawn openssl");
        assert!(
            output.status.success(),
            "openssl {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn openssl_end_to_end_decrypt_sign_verify_with_synthetic_certs() {
        if !openssl_available() {
            eprintln!("skipping openssl end-to-end S/MIME test: openssl CLI unavailable");
            return;
        }
        let dir = temp_test_dir("openssl_e2e");
        run_openssl(
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-keyout",
                "key.pem",
                "-out",
                "cert.pem",
                "-days",
                "1",
                "-nodes",
                "-subj",
                "/CN=Synthetic Test/emailAddress=test@example.com",
            ],
            &dir,
        );
        run_openssl(
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-keyout",
                "other-key.pem",
                "-out",
                "other-cert.pem",
                "-days",
                "1",
                "-nodes",
                "-subj",
                "/CN=Other CA/emailAddress=other@example.com",
            ],
            &dir,
        );
        run_openssl(
            &[
                "pkcs12",
                "-export",
                "-out",
                "id.p12",
                "-inkey",
                "key.pem",
                "-in",
                "cert.pem",
                "-passout",
                "pass:p12pass",
            ],
            &dir,
        );
        let plain = b"Content-Type: text/plain; charset=utf-8\r\n\r\nHello synthetic S/MIME\r\n";
        fs::write(dir.join("plain.eml"), plain).unwrap();
        run_openssl(
            &[
                "cms",
                "-encrypt",
                "-binary",
                "-aes128",
                "-outform",
                "DER",
                "-in",
                "plain.eml",
                "-out",
                "msg.p7m",
                "cert.pem",
            ],
            &dir,
        );

        let config = SmimeConfig {
            pfx_path: Some(dir.join("id.p12")),
            pfx_password_env: Some("EAS_TEST_PFX_PW".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let runner = SystemRunner;
        let p7m = fs::read(dir.join("msg.p7m")).unwrap();
        let decrypted = decrypt_p7m_bytes_with_password(&p7m, &config, Some("p12pass"), &runner)
            .expect("decrypt p7m with pfx");
        assert_eq!(decrypted.bytes, plain);

        // 直接加密的 MIME：解出正文。
        let inspected = inspect_decrypted_payload(&decrypted.bytes, &config, &runner);
        assert_eq!(
            inspected.body_text.as_deref(),
            Some("Hello synthetic S/MIME\r\n")
        );
        assert!(inspected.verify.is_none());
        assert!(inspected.error.is_none());

        // sign-then-encrypt：内层 DER signedData。
        run_openssl(
            &[
                "cms",
                "-sign",
                "-binary",
                "-nodetach",
                "-md",
                "sha256",
                "-outform",
                "DER",
                "-in",
                "plain.eml",
                "-signer",
                "cert.pem",
                "-inkey",
                "key.pem",
                "-certfile",
                "other-cert.pem",
                "-out",
                "signed.der",
            ],
            &dir,
        );
        run_openssl(
            &[
                "cms",
                "-encrypt",
                "-binary",
                "-aes128",
                "-outform",
                "DER",
                "-in",
                "signed.der",
                "-out",
                "signed.p7m",
                "cert.pem",
            ],
            &dir,
        );
        let signed_p7m = fs::read(dir.join("signed.p7m")).unwrap();
        let decrypted_signed =
            decrypt_p7m_bytes_with_password(&signed_p7m, &config, Some("p12pass"), &runner)
                .expect("decrypt signed p7m");
        assert_eq!(
            decrypted_signed.bytes,
            fs::read(dir.join("signed.der")).unwrap()
        );

        let inspected = inspect_decrypted_payload(&decrypted_signed.bytes, &config, &runner);
        assert_eq!(
            inspected.body_text.as_deref(),
            Some("Hello synthetic S/MIME\r\n")
        );
        let verify = inspected.verify.expect("inner signature");
        assert_eq!(verify.status, SmimeVerifyStatus::Valid);
        assert!(verify.warning.unwrap().contains("not verified"));
        assert_eq!(
            verify.signer.unwrap().email.as_deref(),
            Some("test@example.com")
        );

        // 配置 ca_file=self-signed cert：链校验通过且无 warning。
        let ca_config = SmimeConfig {
            ca_file: Some(dir.join("cert.pem")),
            default_mode: None,
            ..config.clone()
        };
        let inspected = inspect_decrypted_payload(&decrypted_signed.bytes, &ca_config, &runner);
        assert_eq!(
            inspected.body_text.as_deref(),
            Some("Hello synthetic S/MIME\r\n")
        );
        let verify = inspected.verify.expect("inner signature with CA");
        assert_eq!(verify.status, SmimeVerifyStatus::Valid);
        assert!(verify.warning.is_none(), "warning={:?}", verify.warning);

        // 错误的 CA：验签失败但仍用 -noverify 回退解出正文，状态不得是 valid。
        let wrong_ca_config = SmimeConfig {
            ca_file: Some(dir.join("other-cert.pem")),
            default_mode: None,
            ..config.clone()
        };
        let inspected =
            inspect_decrypted_payload(&decrypted_signed.bytes, &wrong_ca_config, &runner);
        assert_eq!(
            inspected.body_text.as_deref(),
            Some("Hello synthetic S/MIME\r\n")
        );
        let verify = inspected.verify.expect("inner signature wrong CA");
        assert_eq!(verify.status, SmimeVerifyStatus::Invalid);
        assert!(verify.error.is_some());

        // detached smime.p7s：匹配原文成功，篡改后失败，无原文为 unverified。
        run_openssl(
            &[
                "cms",
                "-sign",
                "-binary",
                "-md",
                "sha256",
                "-outform",
                "DER",
                "-in",
                "plain.eml",
                "-signer",
                "cert.pem",
                "-inkey",
                "key.pem",
                "-certfile",
                "other-cert.pem",
                "-out",
                "detached.p7s",
            ],
            &dir,
        );
        let sig = fs::read(dir.join("detached.p7s")).unwrap();
        let valid = verify_detached_p7s(&sig, Some(plain), &config, &runner);
        assert_eq!(valid.status, SmimeVerifyStatus::Valid);
        assert_eq!(
            valid.signer.unwrap().email.as_deref(),
            Some("test@example.com")
        );
        let tampered = verify_detached_p7s(
            &sig,
            Some(b"Content-Type: text/plain\r\n\r\nBad\r\n"),
            &config,
            &runner,
        );
        assert_eq!(tampered.status, SmimeVerifyStatus::Invalid);
        assert!(tampered.signer.is_some());
        let no_content = verify_detached_p7s(&sig, None, &config, &runner);
        assert_eq!(no_content.status, SmimeVerifyStatus::Unverified);
        let with_ca = verify_detached_p7s(&sig, Some(plain), &ca_config, &runner);
        assert_eq!(with_ca.status, SmimeVerifyStatus::Valid);
        assert!(with_ca.warning.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // P8b 发信：PEM / 签名 / 加密
    // ------------------------------------------------------------------

    #[test]
    fn pem_certificate_roundtrip_and_error_cases() {
        let der = vec![0x30, 0x82, 0x01, 0x0a, 0x02, 0x03, 0xff];
        let pem = der_to_pem_certificate(&der);
        assert!(pem.starts_with("-----BEGIN CERTIFICATE-----\n"));
        assert!(pem.ends_with("-----END CERTIFICATE-----\n"));
        assert_eq!(pem_certificate_to_der(pem.as_bytes()).unwrap(), der);

        let wrapped = format!("comment\r\n{p}", p = pem.replace('\n', "\r\n"));
        assert_eq!(pem_certificate_to_der(wrapped.as_bytes()).unwrap(), der);
        assert!(pem_certificate_to_der(b"no certificate here").is_err());
        assert!(pem_certificate_to_der(
            b"-----BEGIN CERTIFICATE-----\n\n-----END CERTIFICATE-----\n"
        )
        .is_err());
    }

    #[test]
    fn sign_content_mock_passes_password_via_env_redacts_and_cleans_temp() {
        let dir = temp_test_dir("sign_mock");
        let pfx = dir.join("id.p12");
        fs::write(&pfx, b"synthetic-p12").unwrap();
        let secret = "test-only-pfx-secret-value";
        let content = b"Content-Type: text/plain\r\n\r\nhello\r\n".to_vec();
        let expected_signed = vec![0x30, 0x82, 0xde, 0xad];
        let captured_dir: RefCell<Option<PathBuf>> = RefCell::new(None);
        let captured_ref = &captured_dir;
        let expected_ref = &expected_signed;
        let content_ref = &content;
        let runner = MockRunner::new(move |call| {
            if call.args.first().map(String::as_str) == Some("pkcs12") {
                let out = arg_value(call, "-out").unwrap();
                let out_path = PathBuf::from(out);
                let dir_path = out_path.parent().unwrap().to_path_buf();
                assert_mode(&dir_path, 0o700);
                *captured_ref.borrow_mut() = Some(dir_path);
                assert_eq!(
                    call.env,
                    vec![("TEST_PFX_PW".to_string(), secret.to_string())]
                );
                assert!(!call.args.iter().any(|arg| arg.contains(secret)));
                assert_eq!(arg_value(call, "-passin"), Some("env:TEST_PFX_PW"));
                if call.args.iter().any(|arg| arg == "-nocerts") {
                    fs::write(out, b"PRIVATE KEY").unwrap();
                } else if call.args.iter().any(|arg| arg == "-clcerts") {
                    fs::write(out, b"SIGNER CERT").unwrap();
                } else if call.args.iter().any(|arg| arg == "-cacerts") {
                    fs::write(out, b"CHAIN CERT").unwrap();
                }
                Ok(CommandOutput::success(Vec::new()))
            } else {
                assert_eq!(call.args.first().map(String::as_str), Some("cms"));
                assert!(call.env.is_empty());
                assert!(!call.args.iter().any(|arg| arg.contains(secret)));
                let args: Vec<&str> = call.args.iter().map(String::as_str).collect();
                for expected in [
                    "-sign",
                    "-binary",
                    "-nodetach",
                    "-md",
                    "sha256",
                    "-signer",
                    "-inkey",
                    "-certfile",
                    "-outform",
                    "DER",
                    "-out",
                ] {
                    assert!(args.contains(&expected), "missing {expected}: {args:?}");
                }
                let input = arg_value(call, "-in").unwrap();
                assert_eq!(fs::read(input).unwrap(), *content_ref);
                // 进入 cms 阶段前所有提取出的临时文件都应是 0600。
                for flag in ["-in", "-signer", "-inkey", "-certfile"] {
                    let path = arg_value(call, flag).unwrap();
                    assert_mode(Path::new(path), 0o600);
                }
                let out = arg_value(call, "-out").unwrap();
                fs::write(out, expected_ref).unwrap();
                Ok(CommandOutput::success(Vec::new()))
            }
        });
        let signed =
            sign_content(&content, &pfx, "TEST_PFX_PW", secret, &runner).expect("sign with mock");
        assert_eq!(signed, expected_signed);
        let calls = runner.calls();
        assert_eq!(calls.len(), 4, "key + signer + chain + cms sign");
        for call in &calls {
            assert!(!call.args.iter().any(|arg| arg.contains(secret)));
            assert!(!call.program.contains(secret));
        }
        let temp_dir = captured_dir.borrow().clone().expect("captured temp dir");
        assert!(!temp_dir.exists(), "temp dir must be cleaned after success");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sign_content_failure_is_sanitized_and_cleans_temp() {
        let dir = temp_test_dir("sign_fail");
        let pfx = dir.join("id.p12");
        fs::write(&pfx, b"synthetic-p12").unwrap();
        let secret = "test-only-pfx-secret-value";
        let captured_dir: RefCell<Option<PathBuf>> = RefCell::new(None);
        let captured_ref = &captured_dir;
        let runner = MockRunner::new(move |call| {
            let out = arg_value(call, "-out").unwrap();
            let out_path = PathBuf::from(out);
            *captured_ref.borrow_mut() = Some(out_path.parent().unwrap().to_path_buf());
            Ok(CommandOutput::failure(
                1,
                format!("command failed with secret {secret} in stderr"),
            ))
        });
        let err = sign_content(b"body", &pfx, "TEST_PFX_PW", secret, &runner)
            .expect_err("sign should fail");
        let message = err.to_string();
        assert!(!message.contains(secret), "message={message}");
        let temp_dir = captured_dir.borrow().clone().expect("captured temp dir");
        assert!(!temp_dir.exists(), "temp dir must be cleaned after failure");
        let _ = fs::remove_dir_all(&dir);

        // 空密码 / 不存在的 pfx 给出可读错误且不含密码。
        let err = sign_content(b"body", &pfx, "TEST_PFX_PW", "", &runner).expect_err("empty pw");
        assert!(matches!(err, Error::Config(_)));
        let err = sign_content(
            b"body",
            &dir.join("missing.p12"),
            "TEST_PFX_PW",
            secret,
            &runner,
        )
        .expect_err("missing pfx");
        assert!(matches!(err, Error::Config(_)));
        assert!(!err.to_string().contains(secret));
    }

    #[test]
    fn encrypt_content_validates_recipients_and_uses_temp_workspace() {
        let dir = temp_test_dir("encrypt_mock");
        let captured_dir: RefCell<Option<PathBuf>> = RefCell::new(None);
        let captured_ref = &captured_dir;
        let expected = vec![0x30, 0x82, 0x01, 0x02];
        let expected_ref = &expected;
        let runner = MockRunner::new(move |call| {
            assert_eq!(call.args.first().map(String::as_str), Some("cms"));
            assert!(call.env.is_empty());
            let args: Vec<&str> = call.args.iter().map(String::as_str).collect();
            for flag in [
                "-encrypt", "-binary", "-outform", "DER", "-aes128", "-in", "-recip", "-out",
            ] {
                assert!(args.contains(&flag), "missing {flag}: {args:?}");
            }
            let recip_count = args.iter().filter(|arg| **arg == "-recip").count();
            assert_eq!(recip_count, 2);
            let input = arg_value(call, "-in").unwrap();
            assert_eq!(fs::read(input).unwrap(), b"plain content".to_vec());
            let out = arg_value(call, "-out").unwrap();
            let out_path = PathBuf::from(out);
            let dir_path = out_path.parent().unwrap().to_path_buf();
            assert_mode(&dir_path, 0o700);
            *captured_ref.borrow_mut() = Some(dir_path);
            let recip = arg_value(call, "-recip").unwrap();
            assert!(fs::read_to_string(recip)
                .unwrap()
                .starts_with("-----BEGIN CERTIFICATE-----"));
            assert_mode(Path::new(recip), 0o600);
            fs::write(out, expected_ref).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let encrypted = encrypt_content(b"plain content", &[vec![1, 2, 3], vec![4, 5, 6]], &runner)
            .expect("encrypt mock");
        assert_eq!(encrypted, expected);
        let temp_dir = captured_dir.borrow().clone().expect("captured temp dir");
        assert!(!temp_dir.exists());
        assert!(encrypt_content(b"x", &[], &runner).is_err());
        assert!(encrypt_content(b"x", &[vec![]], &runner).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    fn run_openssl_with_env(args: &[&str], cwd: &Path, env: &[(&str, &str)]) {
        let mut command = Command::new("openssl");
        command.args(args).current_dir(cwd);
        for (key, value) in env {
            command.env(key, value);
        }
        let output = command.output().expect("spawn openssl");
        assert!(
            output.status.success(),
            "openssl {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn openssl_sign_encrypt_roundtrip_with_synthetic_pfx() {
        if !openssl_available() {
            eprintln!("skipping openssl sign/encrypt roundtrip: openssl CLI unavailable");
            return;
        }
        let dir = temp_test_dir("sign_encrypt_e2e");
        let pfx_secret = "test-only-pfx-pass-value";
        // 发送方身份（自签合成证书）→ pfx
        run_openssl(
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "sender.key",
                "-out",
                "sender.pem",
                "-subj",
                "/CN=Sender/emailAddress=sender@example.com",
                "-addext",
                "subjectAltName=email:sender@example.com",
                "-addext",
                "extendedKeyUsage=emailProtection",
                "-addext",
                "keyUsage=digitalSignature,keyEncipherment",
                "-days",
                "30",
            ],
            &dir,
        );
        run_openssl_with_env(
            &[
                "pkcs12",
                "-export",
                "-out",
                "sender.p12",
                "-inkey",
                "sender.key",
                "-in",
                "sender.pem",
                "-passout",
                "env:TEST_PFX_PW",
            ],
            &dir,
            &[("TEST_PFX_PW", pfx_secret)],
        );
        run_openssl(
            &[
                "x509",
                "-in",
                "sender.pem",
                "-outform",
                "DER",
                "-out",
                "sender.der",
            ],
            &dir,
        );
        // 收件方合成证书 + 私钥
        run_openssl(
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "bob.key",
                "-out",
                "bob.pem",
                "-subj",
                "/CN=Bob/emailAddress=bob@example.com",
                "-addext",
                "subjectAltName=email:bob@example.com",
                "-addext",
                "extendedKeyUsage=emailProtection",
                "-addext",
                "keyUsage=digitalSignature,keyEncipherment",
                "-days",
                "30",
            ],
            &dir,
        );
        run_openssl(
            &[
                "x509", "-in", "bob.pem", "-outform", "DER", "-out", "bob.der",
            ],
            &dir,
        );
        let sender_der = fs::read(dir.join("sender.der")).unwrap();
        let bob_der = fs::read(dir.join("bob.der")).unwrap();
        let content = b"From: <sender@example.com>\r\nTo: <bob@example.com>\r\nSubject: =?utf-8?B?5rWL6K+V?=\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nSynthetic S/MIME body \xe4\xb8\xad\xe6\x96\x87\r\n".to_vec();
        let runner = SystemRunner;

        // sign-only：verify -noverify 还原内容
        let signed = sign_content(
            &content,
            &dir.join("sender.p12"),
            "TEST_PFX_PW",
            pfx_secret,
            &runner,
        )
        .expect("sign");
        fs::write(dir.join("signed.p7s"), &signed).unwrap();
        run_openssl(
            &[
                "cms",
                "-verify",
                "-binary",
                "-inform",
                "DER",
                "-noverify",
                "-in",
                "signed.p7s",
                "-out",
                "verified.eml",
            ],
            &dir,
        );
        assert_eq!(fs::read(dir.join("verified.eml")).unwrap(), content);

        // encrypt-only：bob 私钥解密还原内容
        let encrypted =
            encrypt_content(&content, std::slice::from_ref(&bob_der), &runner).expect("encrypt");
        fs::write(dir.join("enc.p7m"), &encrypted).unwrap();
        run_openssl(
            &[
                "cms",
                "-decrypt",
                "-binary",
                "-inform",
                "DER",
                "-in",
                "enc.p7m",
                "-recip",
                "bob.pem",
                "-inkey",
                "bob.key",
                "-out",
                "decrypted.bin",
            ],
            &dir,
        );
        assert_eq!(fs::read(dir.join("decrypted.bin")).unwrap(), content);

        // sign-then-encrypt：解密得到 signedData 再验签得到原内容
        let signed_encrypted = encrypt_content(&signed, std::slice::from_ref(&bob_der), &runner)
            .expect("encrypt signed");
        fs::write(dir.join("signed_enc.p7m"), &signed_encrypted).unwrap();
        run_openssl(
            &[
                "cms",
                "-decrypt",
                "-binary",
                "-inform",
                "DER",
                "-in",
                "signed_enc.p7m",
                "-recip",
                "bob.pem",
                "-inkey",
                "bob.key",
                "-out",
                "inner.p7s",
            ],
            &dir,
        );
        assert_eq!(fs::read(dir.join("inner.p7s")).unwrap(), signed);
        run_openssl(
            &[
                "cms",
                "-verify",
                "-binary",
                "-inform",
                "DER",
                "-noverify",
                "-in",
                "inner.p7s",
                "-out",
                "verified2.eml",
            ],
            &dir,
        );
        assert_eq!(fs::read(dir.join("verified2.eml")).unwrap(), content);

        // extract signer cert = sender DER
        let extracted = extract_signer_cert_der_from_pfx(
            &dir.join("sender.p12"),
            "TEST_PFX_PW",
            pfx_secret,
            &runner,
        )
        .expect("extract cert");
        assert_eq!(extracted, sender_der);

        // 错误密码：报错不含密码，临时目录清理
        let wrong = "definitely-wrong-pfx-secret";
        let err = sign_content(
            &content,
            &dir.join("sender.p12"),
            "TEST_PFX_PW",
            wrong,
            &runner,
        )
        .expect_err("wrong pfx password");
        assert!(!err.to_string().contains(wrong), "err={err}");
        assert!(matches!(err, Error::Protocol(_)), "err={err:?}");
        let err = extract_signer_cert_der_from_pfx(
            &dir.join("sender.p12"),
            "TEST_PFX_PW",
            wrong,
            &runner,
        )
        .expect_err("wrong password extract");
        assert!(!err.to_string().contains(wrong), "err={err}");

        let _ = fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // P15a：内层 MIME 收集
    // ------------------------------------------------------------------

    fn no_command_runner() -> MockRunner<'static> {
        MockRunner::new(|_| {
            Err(Error::Protocol(
                "openssl must not run for unsigned inner MIME".to_string(),
            ))
        })
    }

    fn verify_ok_runner() -> MockRunner<'static> {
        MockRunner::new(|call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=Test CA\n"
                        .to_vec(),
                ));
            }
            Ok(CommandOutput::success(Vec::new()))
        })
    }

    fn pfx_mock_config(name: &str, env_name: &str) -> (SmimeConfig, PathBuf) {
        let dir = temp_test_dir(name);
        let pfx_path = dir.join("id.p12");
        fs::write(&pfx_path, b"synthetic-pfx").unwrap();
        std::env::set_var(env_name, "synthetic-pfx-pass");
        let config = SmimeConfig {
            pfx_path: Some(pfx_path),
            pfx_password_env: Some(env_name.to_string()),
            ..SmimeConfig::default()
        };
        (config, dir)
    }

    fn pfx_decrypt_runner(decrypted: Vec<u8>, decrypt_failure: bool) -> MockRunner<'static> {
        MockRunner::new(move |call| {
            let command = call.args.first().map(String::as_str);
            if command == Some("pkcs12") {
                let out = arg_value(call, "-out").expect("pkcs12 -out");
                fs::write(out, b"synthetic PEM").unwrap();
                return Ok(CommandOutput::success(Vec::new()));
            }
            if command == Some("cms") && call.args.iter().any(|arg| arg == "-decrypt") {
                if decrypt_failure {
                    return Ok(CommandOutput::failure(
                        1,
                        b"synthetic decrypt failure".to_vec(),
                    ));
                }
                let out = arg_value(call, "-out").expect("cms decrypt -out");
                fs::write(out, &decrypted).unwrap();
                return Ok(CommandOutput::success(Vec::new()));
            }
            Err(Error::Protocol(format!(
                "unexpected openssl call: {:?}",
                call.args
            )))
        })
    }

    #[test]
    fn inner_mime_limits_match_design_constants() {
        assert_eq!(MAX_MIME_DEPTH, 16);
        assert_eq!(MAX_MIME_PARTS, 1000);
        assert_eq!(MAX_MIME_TOTAL_BYTES, 64 * 1024 * 1024);
        let defaults = InnerMimeLimits::default();
        assert_eq!(defaults.max_depth, 16);
        assert_eq!(defaults.max_parts, 1000);
        assert_eq!(defaults.max_total_bytes, 64 * 1024 * 1024);
    }

    #[test]
    fn inner_mime_encrypted_html_cid_image_and_regular_attachment() {
        let raw = b"Content-Type: multipart/mixed; boundary=\"mix\"\r\n\r\n\
--mix\r\n\
Content-Type: multipart/related; boundary=\"rel\"\r\n\r\n\
--rel\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<html><body><p>Hi &amp; bye</p><img src=\"cid:img1@example.com\"></body></html>\r\n\
--rel\r\n\
Content-Type: image/png; name=\"pic.png\"\r\n\
Content-ID: <img1@example.com>\r\n\
Content-Disposition: inline; filename=\"pic.png\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
iVBORw0KGgo=\r\n\
--rel--\r\n\
--mix\r\n\
Content-Type: application/pdf; name=\"doc.pdf\"\r\n\
Content-Disposition: attachment; filename=\"doc.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
JVBERi0=\r\n\
--mix--\r\n";
        let inspected =
            inspect_decrypted_payload(raw, &SmimeConfig::default(), &no_command_runner());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert!(inspected.warning.is_none());
        assert!(inspected.body_authoritative);
        let inner = inspected.inner.expect("inner mime");
        assert_eq!(
            inner.html.as_deref(),
            Some("<html><body><p>Hi &amp; bye</p><img src=\"cid:img1@example.com\"></body></html>")
        );
        assert_eq!(inner.text, None);
        assert!(inner.warnings.is_empty(), "warnings={:?}", inner.warnings);
        assert_eq!(inner.inline_parts.len(), 1);
        let inline = &inner.inline_parts[0];
        assert_eq!(inline.content_id.as_deref(), Some("img1@example.com"));
        assert_eq!(inline.filename.as_deref(), Some("pic.png"));
        assert_eq!(inline.mime, "image/png");
        assert_eq!(
            inline.data,
            vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]
        );
        assert_eq!(inline.size, inline.data.len());
        assert_eq!(inner.attachments.len(), 1);
        let attachment = &inner.attachments[0];
        assert_eq!(attachment.content_id, None);
        assert_eq!(attachment.filename.as_deref(), Some("doc.pdf"));
        assert_eq!(attachment.mime, "application/pdf");
        assert_eq!(attachment.data, b"%PDF-");
        assert_eq!(attachment.size, 5);
        let body = inspected.body_text.expect("legacy body_text");
        assert!(body.contains("Hi & bye"), "body={body}");
        // CID 精确、大小写不敏感、未命中。
        assert_eq!(
            inner
                .find_inline_part_by_cid(" <IMG1@EXAMPLE.COM> ")
                .map(|part| part.filename.as_deref()),
            Some(Some("pic.png"))
        );
        assert_eq!(
            inner
                .find_inline_part_by_cid("cid:IMG1@example.com")
                .map(|part| part.filename.as_deref()),
            Some(Some("pic.png"))
        );
        assert!(inner
            .find_inline_part_by_cid("missing@example.com")
            .is_none());
        assert_eq!(
            normalize_content_id("  <abc@example.com> "),
            Some("abc@example.com".to_string())
        );
        assert_eq!(normalize_content_id("   "), None);
    }

    #[test]
    fn inner_mime_filename_decodes_rfc2047_encoded_words() {
        let raw = b"Content-Type: multipart/mixed; boundary=\"mix\"\r\n\r\n\
--mix\r\n\
Content-Type: application/pdf\r\n\
Content-Disposition: attachment; filename=\"=?UTF-8?B?6ZmE5Lu2MS5wZGY=?=\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
JVBERi0=\r\n\
--mix\r\n\
Content-Type: application/octet-stream; name=\"=?UTF-8?B?5rWL6K+V5paH5Lu2LmJpbg==?=\"\r\n\
Content-Disposition: attachment; filename=\"=?UTF-8?Q?Hello?= =?UTF-8?Q?_World.txt?=\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
AA==\r\n\
--mix\r\n\
Content-Type: application/octet-stream; name=\"=?UTF-8?B?5ZCN56ew5paH5Lu2LnR4dA==?=\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
AQ==\r\n\
--mix\r\n\
Content-Type: application/octet-stream\r\n\
Content-Disposition: attachment; filename=\"=?UTF-8?X?bad?=\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
Ag==\r\n\
--mix--\r\n";
        let inspected =
            inspect_decrypted_payload(raw, &SmimeConfig::default(), &no_command_runner());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        let inner = inspected.inner.expect("inner mime");
        let names: Vec<_> = inner
            .attachments
            .iter()
            .map(|part| part.filename.as_deref())
            .collect();
        assert_eq!(
            names,
            vec![
                Some("附件1.pdf"),
                Some("Hello World.txt"),
                Some("名称文件.txt"),
                Some("=?UTF-8?X?bad?=")
            ]
        );
    }

    #[test]
    fn inner_mime_plain_text_only_marks_no_html_and_warns() {
        let mime = b"Content-Type: text/plain; charset=utf-8\r\n\r\nOnly plain text\r\n";
        let inspected =
            inspect_decrypted_payload(mime, &SmimeConfig::default(), &no_command_runner());
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html, None);
        assert_eq!(inner.text.as_deref(), Some("Only plain text\r\n"));
        assert_eq!(inspected.body_text.as_deref(), Some("Only plain text\r\n"));
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("only plain text")));

        let raw_text = b"literal plain payload\r\nsecond line";
        let inspected =
            inspect_decrypted_payload(raw_text, &SmimeConfig::default(), &no_command_runner());
        let inner = inspected.inner.expect("inner raw text");
        assert_eq!(inner.html, None);
        assert_eq!(
            inner.text.as_deref(),
            Some("literal plain payload\r\nsecond line")
        );
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("only plain text")));
    }

    #[test]
    fn inner_mime_whitespace_html_is_ignored() {
        let raw = b"Content-Type: text/html; charset=utf-8\r\n\r\n   \r\n\t\r\n";
        let inspected =
            inspect_decrypted_payload(raw, &SmimeConfig::default(), &no_command_runner());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert_eq!(inspected.body_text, None);
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html, None);
        assert_eq!(inner.text, None);
        assert!(inner.warnings.is_empty(), "warnings={:?}", inner.warnings);
    }

    #[test]
    fn inner_mime_mixed_whitespace_html_does_not_shadow_later_body() {
        // 空白 HTML 在前、有效 HTML 在后：后者仍是正文，不应被判成多余附件。
        let raw = b"Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
   \r\n\t\r\n\
--m\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Real body</p>\r\n\
--m--\r\n";
        let inspected =
            inspect_decrypted_payload(raw, &SmimeConfig::default(), &no_command_runner());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        let inner = inspected.inner.expect("inner html");
        assert_eq!(inner.html.as_deref(), Some("<p>Real body</p>"));
        assert_eq!(inner.text, None);
        assert!(inner.attachments.is_empty());
        assert!(
            !inner
                .warnings
                .iter()
                .any(|warning| warning.contains("multiple body parts")),
            "warnings={:?}",
            inner.warnings
        );

        // 空白 HTML 在前、有效纯文本在后：有效纯文本应成为正文并出现 only plain text warning。
        let raw = b"Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
   \r\n\t\r\n\
--m\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Plain body\r\n\
--m--\r\n";
        let inspected =
            inspect_decrypted_payload(raw, &SmimeConfig::default(), &no_command_runner());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert_eq!(inspected.body_text.as_deref(), Some("Plain body"));
        let inner = inspected.inner.expect("inner text");
        assert_eq!(inner.html, None);
        assert_eq!(inner.text.as_deref(), Some("Plain body"));
        assert!(inner.attachments.is_empty());
        assert!(
            inner
                .warnings
                .iter()
                .any(|warning| warning.contains("only plain text")),
            "warnings={:?}",
            inner.warnings
        );
        assert!(
            !inner
                .warnings
                .iter()
                .any(|warning| warning.contains("multiple body parts")),
            "warnings={:?}",
            inner.warnings
        );
    }

    #[test]
    fn inner_mime_mixed_whitespace_html_after_body_is_ignored() {
        // 有效 HTML 在前、空白 HTML 在后：后者应静默忽略，不算附件也不报多正文。
        let raw = b"Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Real body</p>\r\n\
--m\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
   \r\n\t\r\n\
--m--\r\n";
        let inspected =
            inspect_decrypted_payload(raw, &SmimeConfig::default(), &no_command_runner());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        let inner = inspected.inner.expect("inner html");
        assert_eq!(inner.html.as_deref(), Some("<p>Real body</p>"));
        assert_eq!(inner.text, None);
        assert!(inner.attachments.is_empty());
        assert!(inner.inline_parts.is_empty());
        assert!(
            !inner
                .warnings
                .iter()
                .any(|warning| warning.contains("multiple body parts")),
            "warnings={:?}",
            inner.warnings
        );

        // 有效纯文本在前、空白 HTML 在后：同样忽略，只保留 only plain text warning。
        let raw = b"Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Plain body\r\n\
--m\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
   \r\n\t\r\n\
--m--\r\n";
        let inspected =
            inspect_decrypted_payload(raw, &SmimeConfig::default(), &no_command_runner());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert_eq!(inspected.body_text.as_deref(), Some("Plain body"));
        let inner = inspected.inner.expect("inner text");
        assert_eq!(inner.html, None);
        assert_eq!(inner.text.as_deref(), Some("Plain body"));
        assert!(inner.attachments.is_empty());
        assert!(inner.inline_parts.is_empty());
        assert!(
            inner
                .warnings
                .iter()
                .any(|warning| warning.contains("only plain text")),
            "warnings={:?}",
            inner.warnings
        );
        assert!(
            !inner
                .warnings
                .iter()
                .any(|warning| warning.contains("multiple body parts")),
            "warnings={:?}",
            inner.warnings
        );
    }

    #[test]
    fn inner_mime_alternative_plain_and_related_html_with_cid() {
        let raw = b"Content-Type: multipart/alternative; boundary=\"alt\"\r\n\r\n\
--alt\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Plain fallback\r\n\
--alt\r\n\
Content-Type: multipart/related; boundary=\"rel\"\r\n\r\n\
--rel\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>HTML body <img src=\"cid:img@example.com\"></p>\r\n\
--rel\r\n\
Content-Type: image/png\r\n\
Content-ID: <img@example.com>\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
AQID\r\n\
--rel--\r\n\
--alt--\r\n";
        let inspected =
            inspect_decrypted_payload(raw, &SmimeConfig::default(), &no_command_runner());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        let inner = inspected.inner.expect("inner");
        assert_eq!(
            inner.html.as_deref(),
            Some("<p>HTML body <img src=\"cid:img@example.com\"></p>")
        );
        assert_eq!(inner.text.as_deref(), Some("Plain fallback"));
        // 旧 body_text 保持 plain 优先。
        assert_eq!(inspected.body_text.as_deref(), Some("Plain fallback"));
        assert_eq!(inner.inline_parts.len(), 1);
        assert_eq!(
            inner.inline_parts[0].content_id.as_deref(),
            Some("img@example.com")
        );
        assert_eq!(inner.inline_parts[0].mime, "image/png");
        assert_eq!(inner.inline_parts[0].data, vec![1, 2, 3]);
        assert!(inner.attachments.is_empty());
        assert!(inner.warnings.is_empty(), "warnings={:?}", inner.warnings);
    }

    #[test]
    fn inner_mime_related_start_parameter_and_no_cid_resources() {
        let raw = b"Content-Type: multipart/related; boundary=\"rel\"; start=\"<ROOT@example.com>\"\r\n\r\n\
--rel\r\n\
Content-Type: image/jpeg\r\n\
Content-ID: <extra@example.com>\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
AQID\r\n\
--rel\r\n\
Content-Type: text/html; charset=utf-8\r\n\
Content-ID: <root@example.com>\r\n\r\n\
<p>Root by start</p>\r\n\
--rel\r\n\
Content-Type: application/octet-stream\r\n\
Content-Disposition: inline; filename=\"no-cid.bin\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
BAUG\r\n\
--rel--\r\n";
        let inspected =
            inspect_decrypted_payload(raw, &SmimeConfig::default(), &no_command_runner());
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html.as_deref(), Some("<p>Root by start</p>"));
        assert_eq!(inner.text, None);
        assert_eq!(inner.inline_parts.len(), 1);
        assert_eq!(
            inner.inline_parts[0].content_id.as_deref(),
            Some("extra@example.com")
        );
        assert_eq!(inner.inline_parts[0].data, vec![1, 2, 3]);
        // 无 Content-ID 的 part（即使 disposition=inline）归 attachments。
        assert_eq!(inner.attachments.len(), 1);
        let attachment = &inner.attachments[0];
        assert_eq!(attachment.content_id, None);
        assert_eq!(attachment.filename.as_deref(), Some("no-cid.bin"));
        assert_eq!(attachment.data, vec![4, 5, 6]);
        assert!(inner.warnings.is_empty(), "warnings={:?}", inner.warnings);
    }

    #[test]
    fn inner_mime_mixed_multiple_bodies_first_wins_second_becomes_attachment() {
        let raw = b"Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>First body</p>\r\n\
--m\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\n\
Second body\r\n\
--m\r\n\
Content-Type: application/octet-stream; name=\"a.bin\"\r\n\
Content-Disposition: attachment; filename=\"a.bin\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
AQID\r\n\
--m--\r\n";
        let inspected =
            inspect_decrypted_payload(raw, &SmimeConfig::default(), &no_command_runner());
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html.as_deref(), Some("<p>First body</p>"));
        assert_eq!(inner.text, None);
        assert_eq!(inner.attachments.len(), 2);
        assert_eq!(inner.attachments[0].mime, "text/plain");
        assert_eq!(inner.attachments[0].data, b"Second body");
        assert_eq!(inner.attachments[1].filename.as_deref(), Some("a.bin"));
        assert_eq!(inner.attachments[1].data, vec![1, 2, 3]);
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("multiple body parts")));
        let body = inspected.body_text.expect("body");
        assert!(body.contains("First body"), "body={body}");
        assert!(!body.contains("Second body"), "body={body}");
    }

    #[test]
    fn inner_mime_part_and_byte_limits_stop_and_keep_collected_results() {
        let raw = b"Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Hi</p>\r\n\
--m\r\n\
Content-Type: application/octet-stream; name=\"a.bin\"\r\n\
Content-Disposition: attachment; filename=\"a.bin\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
AQID\r\n\
--m\r\n\
Content-Type: application/octet-stream; name=\"b.bin\"\r\n\
Content-Disposition: attachment; filename=\"b.bin\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
BAUG\r\n\
--m--\r\n";

        // part 上限：根 multipart 计 1，第一个子 part 计 2，之后停止。
        let part_limited = parse_inner_mime_content_with_limits(
            raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: 2,
                max_total_bytes: MAX_MIME_TOTAL_BYTES,
            },
        )
        .expect("part limited parse");
        assert_eq!(part_limited.html.as_deref(), Some("<p>Hi</p>"));
        assert!(part_limited.attachments.is_empty());
        assert!(part_limited
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME part limit (2)")));

        // 字节上限：保留已收集的 HTML，超限附件被跳过并记录 warning。
        let byte_limited = parse_inner_mime_content_with_limits(
            raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 9,
            },
        )
        .expect("byte limited parse");
        assert_eq!(byte_limited.html.as_deref(), Some("<p>Hi</p>"));
        assert!(byte_limited.attachments.is_empty());
        assert!(byte_limited
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (9 bytes)")));

        // 深度上限：保留已进入的正文层，更深的嵌套跳过并记录 warning。
        let nested = b"Content-Type: multipart/mixed; boundary=\"o\"\r\n\r\n\
--o\r\n\
Content-Type: multipart/mixed; boundary=\"i\"\r\n\r\n\
--i\r\n\
Content-Type: text/html\r\n\r\n\
<p>Deep</p>\r\n\
--i--\r\n\
--o--\r\n";
        let depth_limited = parse_inner_mime_content_with_limits(
            nested,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: 1,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: MAX_MIME_TOTAL_BYTES,
            },
        )
        .expect("depth limited parse");
        assert_eq!(depth_limited.html, None);
        assert!(depth_limited
            .warnings
            .iter()
            .any(|warning| warning.contains("depth limit (1)")));
    }

    #[test]
    fn inner_mime_signed_inner_verifies_and_keeps_body_on_failure() {
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode([0x30, 0x82, 0x03]);
        let raw = format!(
            "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=s\r\n\r\n\
--s\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Signed inner HTML</p>\r\n\
--s\r\n\
Content-Type: application/pkcs7-signature\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{sig_b64}\r\n\
--s--\r\n"
        );
        let inspected = inspect_decrypted_payload(
            raw.as_bytes(),
            &openssl_verify_config(None),
            &verify_ok_runner(),
        );
        let verify = inspected.verify.expect("verify");
        assert_eq!(verify.status, SmimeVerifyStatus::Valid);
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html.as_deref(), Some("<p>Signed inner HTML</p>"));
        assert_eq!(inner.text, None);
        assert_eq!(inspected.body_text.as_deref(), Some("Signed inner HTML\n"));

        let failing_runner = MockRunner::new(|call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=Test CA\n".to_vec(),
                ));
            }
            Ok(CommandOutput::failure(
                1,
                b"CMS routines:content verify error".to_vec(),
            ))
        });
        let inspected = inspect_decrypted_payload(
            raw.as_bytes(),
            &openssl_verify_config(None),
            &failing_runner,
        );
        let verify = inspected.verify.expect("verify failed outcome");
        assert_eq!(verify.status, SmimeVerifyStatus::Invalid);
        assert!(verify.error.is_some());
        let inner = inspected.inner.expect("inner kept on verify failure");
        assert_eq!(inner.html.as_deref(), Some("<p>Signed inner HTML</p>"));
        assert_eq!(inspected.body_text.as_deref(), Some("Signed inner HTML\n"));
    }

    #[test]
    fn inner_mime_nested_multipart_signed_inside_decrypted_tree() {
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode([0x30, 0x82, 0x03]);
        let raw = format!(
            "Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n\
--outer\r\n\
Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=\"sig\"\r\n\r\n\
--sig\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Nested signed HTML</p>\r\n\
--sig\r\n\
Content-Type: application/pkcs7-signature\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{sig_b64}\r\n\
--sig--\r\n\
--outer--\r\n"
        );
        let inspected = inspect_decrypted_payload(
            raw.as_bytes(),
            &openssl_verify_config(None),
            &verify_ok_runner(),
        );
        let verify = inspected.verify.expect("nested verify");
        assert_eq!(verify.status, SmimeVerifyStatus::Valid);
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html.as_deref(), Some("<p>Nested signed HTML</p>"));
        assert_eq!(inspected.body_text.as_deref(), Some("Nested signed HTML\n"));
    }

    #[test]
    fn smime_result_json_omits_inner_mime_and_part_data() {
        let mut result = sample_result();
        result.inner = Some(InnerMime {
            html: Some("<p>inner</p>".to_string()),
            text: Some("inner".to_string()),
            inline_parts: vec![InnerPart {
                content_id: Some("cid@example.com".to_string()),
                filename: Some("pic.png".to_string()),
                mime: "image/png".to_string(),
                size: 4,
                data: b"PNGD".to_vec(),
            }],
            attachments: Vec::new(),
            warnings: vec!["inner warning".to_string()],
            part_order: Vec::new(),
        });
        assert!(result.inner_mime().is_some());
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["kind"], "encrypted");
        assert_eq!(json["status"], "decrypted_and_verified");
        assert_eq!(json["body_text"], "decrypted body");
        assert!(json.get("inner").is_none());
        assert!(json.get("warnings").is_none());
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(!serialized.contains("PNGD"));
        assert!(!serialized.contains("inner warning"));
        assert!(!serialized.contains("pic.png"));
    }

    #[test]
    fn inner_mime_find_inline_part_by_cid_handles_multibyte_utf8() {
        let inner = InnerMime {
            html: None,
            text: None,
            inline_parts: vec![InnerPart {
                content_id: Some("€€@example.com".to_string()),
                filename: Some("euro.png".to_string()),
                mime: "image/png".to_string(),
                size: 1,
                data: vec![1],
            }],
            attachments: Vec::new(),
            warnings: Vec::new(),
            part_order: Vec::new(),
        };
        assert!(inner.find_inline_part_by_cid("€€").is_none());
        assert!(inner.find_inline_part_by_cid("€€€€").is_none());
        assert_eq!(
            inner
                .find_inline_part_by_cid("€€@example.com")
                .map(|part| part.filename.as_deref()),
            Some(Some("euro.png"))
        );
        assert_eq!(
            inner
                .find_inline_part_by_cid("CID:€€@EXAMPLE.COM")
                .map(|part| part.filename.as_deref()),
            Some(Some("euro.png"))
        );
    }

    #[test]
    fn inspect_bare_plain_text_respects_byte_limit_in_body_text() {
        let inspected = inspect_decrypted_payload_with_limits(
            b"plain payload over budget",
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 4,
            },
        );
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert_eq!(inspected.body_text, None);
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.text, None);
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (4 bytes)")));
    }

    #[test]
    fn inner_mime_mixed_nested_second_body_preserves_metadata() {
        let raw = b"Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>First</p>\r\n\
--m\r\n\
Content-Type: multipart/related; boundary=\"r\"\r\n\
Content-ID: <nested-body@example.com>\r\n\
Content-Disposition: attachment; filename=\"nested-body.html\"\r\n\r\n\
--r\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Nested second</p>\r\n\
--r--\r\n\
--m--\r\n";
        let inspected =
            inspect_decrypted_payload(raw, &SmimeConfig::default(), &no_command_runner());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html.as_deref(), Some("<p>First</p>"));
        assert_eq!(inner.attachments.len(), 1);
        let attachment = &inner.attachments[0];
        assert_eq!(
            attachment.content_id.as_deref(),
            Some("nested-body@example.com")
        );
        assert_eq!(attachment.filename.as_deref(), Some("nested-body.html"));
        assert_eq!(attachment.mime, "text/html");
        assert_eq!(attachment.data, b"<p>Nested second</p>");
    }

    #[test]
    fn inner_mime_malformed_later_part_keeps_collected_results() {
        let raw = b"Content-Type: multipart/mixed; boundary=m\r\n\r\n\
--m\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Kept</p>\r\n\
--m\r\n\
Content-Type: text/plain\r\n\
malformed header line\r\n\r\n\
body\r\n\
--m--\r\n";
        let inspected =
            inspect_decrypted_payload(raw, &SmimeConfig::default(), &no_command_runner());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html.as_deref(), Some("<p>Kept</p>"));
        assert!(inner.attachments.is_empty());
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("failed to parse MIME part")));
    }

    #[test]
    fn inner_mime_real_part_limit_stops_early() {
        let mut raw = String::from("Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n");
        raw.push_str("--m\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>First</p>\r\n");
        for index in 0..1005 {
            raw.push_str(&format!(
                "--m\r\nContent-Type: application/octet-stream; name=\"a{index}.bin\"\r\n\
Content-Disposition: attachment; filename=\"a{index}.bin\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
AQID\r\n"
            ));
        }
        raw.push_str("--m--\r\n");
        let inspected = inspect_decrypted_payload(
            raw.as_bytes(),
            &SmimeConfig::default(),
            &no_command_runner(),
        );
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html.as_deref(), Some("<p>First</p>"));
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME part limit (1000)")));
        assert_eq!(inner.attachments.len(), 998);
    }

    #[test]
    fn inner_mime_enveloped_data_decrypts_nested_wrapped_der_and_respects_limits() {
        let env_name = "EAS_TEST_PFX_PW_NESTED_ENVELOPE_ENV";
        let (config, dir) = pfx_mock_config("nested-envelope", env_name);
        let decrypted =
            b"Content-Type: text/html; charset=utf-8\r\n\r\n<p>Inner encrypted</p>".to_vec();
        let runner = pfx_decrypt_runner(decrypted, false);
        let der_b64 =
            base64::engine::general_purpose::STANDARD.encode(enveloped_data_content_info_der());
        let raw = format!(
            "Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\n\
Content-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7m\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{der_b64}\r\n\
--m--\r\n"
        );
        let inspected = inspect_decrypted_payload(raw.as_bytes(), &config, &runner);
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert!(
            inspected.warning.is_none(),
            "warning={:?}",
            inspected.warning
        );
        assert!(inspected.verify.is_none());
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html.as_deref(), Some("<p>Inner encrypted</p>"));
        assert!(inner.inline_parts.is_empty());
        assert!(inner.attachments.is_empty());
        assert!(inner.warnings.is_empty(), "warnings={:?}", inner.warnings);
        assert_eq!(inspected.body_text.as_deref(), Some("Inner encrypted\n"));
        assert!(runner.calls().iter().any(|call| {
            call.args.first().map(String::as_str) == Some("cms")
                && call.args.iter().any(|arg| arg == "-decrypt")
        }));

        let depth_limited = parse_inner_mime_content_with_limits(
            raw.as_bytes(),
            &config,
            &runner,
            InnerMimeLimits {
                max_depth: 1,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: MAX_MIME_TOTAL_BYTES,
            },
        )
        .expect("depth limited");
        assert_eq!(depth_limited.html, None);
        assert!(depth_limited
            .warnings
            .iter()
            .any(|warning| warning.contains("depth limit (1)")));

        let parts_limited = parse_inner_mime_content_with_limits(
            raw.as_bytes(),
            &config,
            &runner,
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: 2,
                max_total_bytes: MAX_MIME_TOTAL_BYTES,
            },
        )
        .expect("parts limited");
        assert_eq!(parts_limited.html, None);
        assert!(parts_limited
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME part limit (2)")));

        let bytes_limited = parse_inner_mime_content_with_limits(
            raw.as_bytes(),
            &config,
            &runner,
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 5,
            },
        )
        .expect("bytes limited");
        assert_eq!(bytes_limited.html, None);
        assert!(bytes_limited
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (5 bytes)")));

        let _ = fs::remove_dir_all(&dir);
        std::env::remove_var(env_name);
    }

    #[test]
    fn root_pkcs7_mime_routes_by_oid_before_smime_type() {
        let env_name = "EAS_TEST_PFX_PW_ROOT_ENVELOPE_ENV";
        let (config, dir) = pfx_mock_config("root-envelope", env_name);
        let decrypted =
            b"Content-Type: text/html; charset=utf-8\r\n\r\n<p>Root decrypted</p>".to_vec();
        let runner = pfx_decrypt_runner(decrypted, false);
        let der_b64 =
            base64::engine::general_purpose::STANDARD.encode(enveloped_data_content_info_der());
        for label in ["enveloped-data", "signed-data"] {
            let raw = format!(
                "Content-Type: application/pkcs7-mime; smime-type={label}; name=\"smime.p7m\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{der_b64}\r\n"
            );
            let inspected = inspect_decrypted_payload(raw.as_bytes(), &config, &runner);
            assert!(
                inspected.error.is_none(),
                "label={label} error={:?}",
                inspected.error
            );
            assert!(
                inspected.warning.is_none(),
                "label={label} warning={:?}",
                inspected.warning
            );
            assert!(inspected.verify.is_none(), "label={label}");
            let inner = inspected.inner.expect("inner");
            assert_eq!(inner.html.as_deref(), Some("<p>Root decrypted</p>"));
        }

        let signed_b64 =
            base64::engine::general_purpose::STANDARD.encode(signed_data_content_info_der());
        let signed_content =
            b"Content-Type: text/html; charset=utf-8\r\n\r\n<p>Signed wins</p>".to_vec();
        let verify_runner = MockRunner::new(move |call| {
            let command = call.args.first().map(String::as_str);
            if command == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=Test CA\n".to_vec(),
                ));
            }
            if command == Some("cms") && call.args.iter().any(|arg| arg == "-verify") {
                let out = arg_value(call, "-out").expect("cms verify -out");
                fs::write(out, &signed_content).unwrap();
                return Ok(CommandOutput::success(Vec::new()));
            }
            if command == Some("cms") && call.args.iter().any(|arg| arg == "-decrypt") {
                return Ok(CommandOutput::failure(1, b"must not decrypt".to_vec()));
            }
            Err(Error::Protocol(format!(
                "unexpected openssl call: {:?}",
                call.args
            )))
        });
        let raw = format!(
            "Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{signed_b64}\r\n"
        );
        let inspected =
            inspect_decrypted_payload(raw.as_bytes(), &openssl_verify_config(None), &verify_runner);
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        let verify = inspected.verify.expect("verify");
        assert_eq!(verify.status, SmimeVerifyStatus::Valid);
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html.as_deref(), Some("<p>Signed wins</p>"));

        let _ = fs::remove_dir_all(&dir);
        std::env::remove_var(env_name);
    }

    #[test]
    fn root_bare_der_enveloped_data_decrypts_and_failure_surfaces_error() {
        let env_name = "EAS_TEST_PFX_PW_BARE_ENVELOPE_ENV";
        let (config, dir) = pfx_mock_config("bare-envelope", env_name);
        let decrypted =
            b"Content-Type: text/html; charset=utf-8\r\n\r\n<p>Bare DER decrypted</p>".to_vec();
        let runner = pfx_decrypt_runner(decrypted, false);
        let inspected =
            inspect_decrypted_payload(&enveloped_data_content_info_der(), &config, &runner);
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert!(
            inspected.warning.is_none(),
            "warning={:?}",
            inspected.warning
        );
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html.as_deref(), Some("<p>Bare DER decrypted</p>"));
        assert_eq!(inspected.body_text.as_deref(), Some("Bare DER decrypted\n"));

        let failing_runner = pfx_decrypt_runner(Vec::new(), true);
        let inspected =
            inspect_decrypted_payload(&enveloped_data_content_info_der(), &config, &failing_runner);
        assert!(inspected.body_text.is_none());
        let error = inspected.error.expect("error");
        assert!(
            error.contains("failed to decrypt enveloped-data S/MIME content"),
            "error={error}"
        );
        let inner = inspected.inner.expect("inner");
        assert!(inner.html.is_none());
        assert!(inner.text.is_none());

        let _ = fs::remove_dir_all(&dir);
        std::env::remove_var(env_name);
    }

    #[test]
    fn inner_mime_enveloped_data_failure_warns_without_fallback_attachment() {
        let env_name = "EAS_TEST_PFX_PW_FAIL_ENVELOPE_ENV";
        let (config, dir) = pfx_mock_config("nested-envelope-fail", env_name);
        let runner = pfx_decrypt_runner(Vec::new(), true);
        let der_b64 =
            base64::engine::general_purpose::STANDARD.encode(enveloped_data_content_info_der());
        let raw = format!(
            "Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Outer kept</p>\r\n\
--m\r\n\
Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{der_b64}\r\n\
--m--\r\n"
        );
        let inspected = inspect_decrypted_payload(raw.as_bytes(), &config, &runner);
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert!(
            inspected.warning.is_none(),
            "warning={:?}",
            inspected.warning
        );
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html.as_deref(), Some("<p>Outer kept</p>"));
        assert!(inner.inline_parts.is_empty());
        assert!(inner.attachments.is_empty());
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("failed to decrypt enveloped-data MIME content")));

        let root_raw = format!(
            "Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{der_b64}\r\n"
        );
        let inspected = inspect_decrypted_payload(root_raw.as_bytes(), &config, &runner);
        assert!(inspected.body_text.is_none());
        let error = inspected.error.expect("root error");
        assert!(
            error.contains("failed to decrypt enveloped-data S/MIME content"),
            "error={error}"
        );
        let inner = inspected.inner.expect("inner");
        assert!(inner.attachments.is_empty());
        assert!(inner.inline_parts.is_empty());

        let _ = fs::remove_dir_all(&dir);
        std::env::remove_var(env_name);
    }

    fn embedded_signed_data_der(content: &[u8]) -> Vec<u8> {
        fn node(tag: u8, value: &[u8]) -> Vec<u8> {
            let mut out = vec![tag];
            if value.len() < 0x80 {
                out.push(value.len() as u8);
            } else {
                let bytes = value.len().to_be_bytes();
                let first = bytes
                    .iter()
                    .position(|byte| *byte != 0)
                    .unwrap_or(bytes.len() - 1);
                let significant = &bytes[first..];
                out.push(0x80 | significant.len() as u8);
                out.extend_from_slice(significant);
            }
            out.extend_from_slice(value);
            out
        }
        let encap_oid = [
            0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01,
        ];
        let econtent = node(0xa0, &node(0x04, content));
        let mut encap_body = encap_oid.to_vec();
        encap_body.extend_from_slice(&econtent);
        let encap = node(0x30, &encap_body);
        let mut signed_data_body = vec![0x02, 0x01, 0x01, 0x31, 0x00];
        signed_data_body.extend_from_slice(&encap);
        signed_data_body.extend_from_slice(&[0x31, 0x00]);
        let explicit = node(0xa0, &node(0x30, &signed_data_body));
        let mut content_info_body = DER_SIGNED_DATA_OID.to_vec();
        content_info_body.extend_from_slice(&explicit);
        node(0x30, &content_info_body)
    }

    #[test]
    fn inner_signed_budget_checks_before_verify_and_counts_signature_part() {
        let sig_b64 =
            base64::engine::general_purpose::STANDARD.encode([0x30, 0x03, 0x02, 0x01, 0x00]);
        let big = "x".repeat(512);
        let raw = format!(
            "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=s\r\n\r\n\
--s\r\n\
Content-Type: text/plain\r\n\r\n\
{big}\r\n\
--s\r\n\
Content-Type: application/pkcs7-signature\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{sig_b64}\r\n\
--s--\r\n"
        );

        // 正文超出字节预算：在复制/验签前停止，外部命令一次也不运行。
        let runner = no_command_runner();
        let inspected = inspect_decrypted_payload_with_limits(
            raw.as_bytes(),
            &openssl_verify_config(None),
            &runner,
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 256,
            },
        );
        assert!(runner.calls().is_empty(), "calls={:?}", runner.calls());
        assert!(inspected.verify.is_none());
        assert!(inspected.body_text.is_none());
        let inner = inspected.inner.expect("inner");
        assert!(inner.text.is_none());
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (256 bytes)")));

        // 签名 part 自身超出字节预算：同样在解码/验签前停止。
        let runner = no_command_runner();
        let inspected = inspect_decrypted_payload_with_limits(
            raw.as_bytes(),
            &openssl_verify_config(None),
            &runner,
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 32,
            },
        );
        assert!(runner.calls().is_empty(), "calls={:?}", runner.calls());
        assert!(inspected.verify.is_none());
        let inner = inspected.inner.expect("inner");
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (32 bytes)")));

        // part 上限必须把签名 part 单独计入：根 signed(1)+签名(2) 后正文被拒。
        let small = b"Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=s\r\n\r\n\
--s\r\n\
Content-Type: text/plain\r\n\r\n\
Hello\r\n\
--s\r\n\
Content-Type: application/pkcs7-signature\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
MAMCAQA=\r\n\
--s--\r\n";
        let runner = no_command_runner();
        let inspected = inspect_decrypted_payload_with_limits(
            small,
            &openssl_verify_config(None),
            &runner,
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: 2,
                max_total_bytes: MAX_MIME_TOTAL_BYTES,
            },
        );
        assert!(runner.calls().is_empty(), "calls={:?}", runner.calls());
        assert!(inspected.verify.is_none());
        let inner = inspected.inner.expect("inner");
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME part limit (2)")));
    }

    #[test]
    fn signed_newline_fallback_builds_at_most_one_variant() {
        assert_eq!(signed_newline_variant(b"abc", 5), Some(b"abc\r\n".to_vec()));
        // 剩余预算不足 content.len()+2 时不构造变体。
        assert_eq!(signed_newline_variant(b"abc", 4), None);
        assert_eq!(signed_newline_variant(b"abc\r\n", usize::MAX), None);

        let raw = b"Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=s\r\n\r\n\
--s\r\n\
Content-Type: text/plain\r\n\r\n\
Hello\r\n\
--s\r\n\
Content-Type: application/pkcs7-signature\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
MAMCAQA=\r\n\
--s--\r\n";
        let runner = MockRunner::new(|call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=Test CA\n".to_vec(),
                ));
            }
            Ok(CommandOutput::failure(
                1,
                b"detached verification failed".to_vec(),
            ))
        });
        let inspected = inspect_decrypted_payload(raw, &openssl_verify_config(None), &runner);
        assert!(inspected.verify.is_some());
        let verify_calls = runner
            .calls()
            .iter()
            .filter(|call| {
                call.args.first().map(String::as_str) == Some("cms")
                    && call.args.iter().any(|arg| arg == "-verify")
            })
            .count();
        assert_eq!(verify_calls, 2, "calls={:?}", runner.calls());
    }

    #[test]
    fn signed_newline_variant_is_skipped_when_remaining_budget_too_small() {
        // 签名 part 无 MIME 头（base64 直接作为 body），raw 长度 8；正文 leaf 5 字节。
        // max_total_bytes=12 时，扣费后 remaining=2，无法容纳 content 原始 part+2 的变体。
        let raw = b"Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=s\r\n\r\n\
--s\r\n\
Content-Type: text/plain\r\n\r\n\
Hello\r\n\
--s\r\n\
MAMCAQA=\r\n\
--s--\r\n";
        let runner = MockRunner::new(|call| {
            if call.args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=Test CA\n".to_vec(),
                ));
            }
            Ok(CommandOutput::failure(
                1,
                b"detached verification failed".to_vec(),
            ))
        });
        let inspected = inspect_decrypted_payload_with_limits(
            raw,
            &openssl_verify_config(None),
            &runner,
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 12,
            },
        );
        assert!(inspected.verify.is_some());
        let verify_calls = runner
            .calls()
            .iter()
            .filter(|call| {
                call.args.first().map(String::as_str) == Some("cms")
                    && call.args.iter().any(|arg| arg == "-verify")
            })
            .count();
        assert_eq!(verify_calls, 1, "calls={:?}", runner.calls());
    }

    #[test]
    fn inner_mime_single_part_over_budget_does_not_decode_body() {
        let raw = b"Content-Type: text/html; charset=utf-8\r\n\r\n<p>Too big</p>";
        let inspected = inspect_decrypted_payload_with_limits(
            raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 4,
            },
        );
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert!(inspected.body_text.is_none());
        let inner = inspected.inner.expect("inner");
        assert!(inner.html.is_none());
        assert!(inner.text.is_none());
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (4 bytes)")));
    }

    #[test]
    fn malformed_multipart_signed_failure_returns_no_body_even_over_budget() {
        let big = "x".repeat(512);
        let raw = format!(
            "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=s\r\n\r\n\
--s\r\n\
Content-Type: text/plain\r\n\r\n\
{big}\r\n\
--s--\r\n"
        );
        let inspected = inspect_decrypted_payload_with_limits(
            raw.as_bytes(),
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 16,
            },
        );
        assert!(inspected.body_text.is_none());
        assert!(inspected.verify.is_none());
        let error = inspected.error.expect("error");
        assert!(
            error.contains("invalid multipart/signed content"),
            "error={error}"
        );
        let inner = inspected.inner.expect("inner");
        assert!(inner.html.is_none());
        assert!(inner.text.is_none());
        assert!(inner.attachments.is_empty());
    }

    #[test]
    fn direct_signed_enveloped_budget_accounting_is_consistent() {
        let limits = InnerMimeLimits {
            max_depth: MAX_MIME_DEPTH,
            max_parts: MAX_MIME_PARTS,
            max_total_bytes: 60,
        };
        let direct = b"Content-Type: text/html; charset=utf-8\r\n\r\n<p>Same</p>";
        let inspected = inspect_decrypted_payload_with_limits(
            direct,
            &SmimeConfig::default(),
            &no_command_runner(),
            limits,
        );
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert_eq!(
            inspected.inner.expect("direct inner").html.as_deref(),
            Some("<p>Same</p>")
        );

        let signed = b"Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=s\r\n\r\n\
--s\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Same</p>\r\n\
--s\r\n\
Content-Type: application/pkcs7-signature\r\n\r\n\
MAMCAQA=\r\n\
--s--\r\n";
        let inspected = inspect_decrypted_payload_with_limits(
            signed,
            &openssl_verify_config(None),
            &verify_ok_runner(),
            limits,
        );
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        let signed_inner = inspected.inner.expect("signed inner");
        assert_eq!(signed_inner.html.as_deref(), Some("<p>Same</p>"));
        assert!(
            signed_inner.warnings.is_empty(),
            "warnings={:?}",
            signed_inner.warnings
        );
        assert!(inspected.verify.is_some());

        let env_name = "EAS_TEST_PFX_PW_BUDGET_CONSISTENCY_ENV";
        let (config, dir) = pfx_mock_config("budget-consistency", env_name);
        // 解密后的 MIME 容器本身超过 60 字节，但最终保留的正文只有 11 字节；
        // 瞬态容器不应与叶子重复计费。
        let decrypted = b"Content-Type: text/html; charset=utf-8\r\n\
X-Pad: 012345678901234567890123456789\r\n\r\n\
<p>Same</p>"
            .to_vec();
        assert!(decrypted.len() > limits.max_total_bytes);
        let runner = pfx_decrypt_runner(decrypted, false);
        let inspected = inspect_decrypted_payload_with_limits(
            &enveloped_data_content_info_der(),
            &config,
            &runner,
            limits,
        );
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert!(
            inspected.warning.is_none(),
            "warning={:?}",
            inspected.warning
        );
        let enveloped_inner = inspected.inner.expect("enveloped inner");
        assert_eq!(enveloped_inner.html.as_deref(), Some("<p>Same</p>"));
        assert!(
            enveloped_inner.warnings.is_empty(),
            "warnings={:?}",
            enveloped_inner.warnings
        );

        let _ = fs::remove_dir_all(&dir);
        std::env::remove_var(env_name);
    }

    #[test]
    fn top_level_opaque_signed_data_der_prefers_der_oid_over_smime_type() {
        let embedded = embedded_signed_data_der(b"hello");
        assert_eq!(
            classify_top_level_pkcs7_payload(&embedded, MAX_MIME_TOTAL_BYTES),
            Pkcs7PayloadKind::Opaque(embedded.clone())
        );
        let encoded = base64::engine::general_purpose::STANDARD.encode(&embedded);
        for label in ["enveloped-data", "signed-data", "unknown-type"] {
            let raw = format!(
                "Content-Type: application/pkcs7-mime; smime-type={label}; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{encoded}\r\n"
            );
            assert_eq!(
                classify_top_level_pkcs7_payload(raw.as_bytes(), MAX_MIME_TOTAL_BYTES),
                Pkcs7PayloadKind::Opaque(embedded.clone()),
                "label={label}"
            );
        }

        // DER OID 为 envelopedData 时，即使 smime-type 标成 signed-data 也不能当 opaque signedData。
        let enveloped = enveloped_data_content_info_der();
        let enveloped_b64 = base64::engine::general_purpose::STANDARD.encode(&enveloped);
        let raw = format!(
            "Content-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{enveloped_b64}\r\n"
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(raw.as_bytes(), MAX_MIME_TOTAL_BYTES),
            Pkcs7PayloadKind::Enveloped
        );

        // signedData 结构没有 eContent 时仍视为 detached，避免误当 opaque；
        // MIME 包封的 Base64 解码结果随变体带回，供后续直接验签。
        let detached = signed_data_content_info_der();
        let detached_b64 = base64::engine::general_purpose::STANDARD.encode(&detached);
        let raw = format!(
            "Content-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{detached_b64}\r\n"
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(raw.as_bytes(), MAX_MIME_TOTAL_BYTES),
            Pkcs7PayloadKind::Detached(detached)
        );
    }

    #[test]
    fn inner_mime_charset_expansion_respects_budget_boundaries() {
        let all_bytes: Vec<u8> = (0..=255u8).collect();
        for charset in [Some("utf-8"), Some("iso-8859-1"), Some("windows-1252")] {
            assert_eq!(
                decoded_charset_utf8_len(&all_bytes, charset),
                decode_charset(&all_bytes, charset).len(),
                "charset={charset:?}"
            );
        }
        // 非法 UTF-8：4 个 0xff 各自替换为 U+FFFD（3 字节），最终 12 字节。
        let mut invalid_raw = b"Content-Type: text/plain; charset=utf-8\r\n\r\n".to_vec();
        invalid_raw.extend_from_slice(&[0xff, 0xff, 0xff, 0xff]);
        let rejected = inspect_decrypted_payload_with_limits(
            &invalid_raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 11,
            },
        );
        assert!(rejected.error.is_none(), "error={:?}", rejected.error);
        assert!(rejected.body_text.is_none());
        let rejected_inner = rejected.inner.expect("inner");
        assert!(rejected_inner.text.is_none());
        assert!(rejected_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (11 bytes)")));

        let expected = "\u{FFFD}".repeat(4);
        assert_eq!(expected.len(), 12);
        let boundary = inspect_decrypted_payload_with_limits(
            &invalid_raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 12,
            },
        );
        assert!(boundary.error.is_none(), "error={:?}", boundary.error);
        assert!(boundary.body_text.is_none());
        let boundary_inner = boundary.inner.expect("inner");
        assert_eq!(boundary_inner.text.as_deref(), Some(expected.as_str()));
        assert!(boundary_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (12 bytes)")));

        // body_text 克隆与 inner.text 共享同一预算：预算 24 才同时驻留。
        let accepted = inspect_decrypted_payload_with_limits(
            &invalid_raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 24,
            },
        );
        assert!(accepted.error.is_none(), "error={:?}", accepted.error);
        let accepted_inner = accepted.inner.expect("inner");
        assert_eq!(accepted_inner.text.as_deref(), Some(expected.as_str()));
        assert_eq!(accepted.body_text.as_deref(), Some(expected.as_str()));
        assert!(!accepted_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit")));

        // windows-1252：0x80 => €（UTF-8 3 字节），原始仅 1 字节。
        let mut cp1252_raw = b"Content-Type: text/plain; charset=windows-1252\r\n\r\n".to_vec();
        cp1252_raw.push(0x80);
        let rejected = inspect_decrypted_payload_with_limits(
            &cp1252_raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 2,
            },
        );
        assert!(rejected.body_text.is_none());
        let rejected_inner = rejected.inner.expect("inner");
        assert!(rejected_inner.text.is_none());
        assert!(rejected_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (2 bytes)")));

        let boundary = inspect_decrypted_payload_with_limits(
            &cp1252_raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 3,
            },
        );
        assert!(boundary.body_text.is_none());
        let boundary_inner = boundary.inner.expect("inner");
        assert_eq!(boundary_inner.text.as_deref(), Some("€"));
        assert!(boundary_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (3 bytes)")));

        let accepted = inspect_decrypted_payload_with_limits(
            &cp1252_raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 6,
            },
        );
        assert_eq!(accepted.body_text.as_deref(), Some("€"));
        assert_eq!(accepted.inner.expect("inner").text.as_deref(), Some("€"));

        // multipart/mixed 的正文叶子同样按最终 UTF-8 长度计费。
        let mut mixed = b"Content-Type: multipart/mixed; boundary=m\r\n\r\n\
--m\r\n\
Content-Type: text/html; charset=windows-1252\r\n\r\n"
            .to_vec();
        mixed.push(0x80);
        mixed.extend_from_slice(b"\r\n--m--\r\n");
        let rejected = inspect_decrypted_payload_with_limits(
            &mixed,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 2,
            },
        );
        assert!(rejected.body_text.is_none());
        let rejected_inner = rejected.inner.expect("inner");
        assert!(rejected_inner.html.is_none());
        assert!(rejected_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (2 bytes)")));

        let accepted = inspect_decrypted_payload_with_limits(
            &mixed,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 6,
            },
        );
        assert_eq!(accepted.body_text.as_deref(), Some("€"));
        assert_eq!(accepted.inner.expect("inner").html.as_deref(), Some("€"));
    }

    #[test]
    fn raw_text_uses_exact_utf8_length_and_skips_when_text_exists() {
        let lossy_cases: [&[u8]; 5] = [
            b"abc",
            &[0xff, 0xff],
            &[0xe2, 0x82],
            &[0xf0, 0x9f, 0x92],
            &[b'a', 0xff, 0xe2, 0x82, b'b'],
        ];
        for bytes in lossy_cases {
            assert_eq!(
                decoded_charset_utf8_len(bytes, Some("utf-8")),
                decode_charset(bytes, Some("utf-8")).len(),
                "bytes={bytes:?}"
            );
        }
        let valid = b"0123456789abcdefghij";
        assert_eq!(valid.len(), 20);
        let boundary = inspect_decrypted_payload_with_limits(
            valid,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 20,
            },
        );
        assert!(boundary.body_text.is_none());
        let boundary_inner = boundary.inner.expect("inner");
        assert_eq!(boundary_inner.text.as_deref(), Some("0123456789abcdefghij"));
        assert!(boundary_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (20 bytes)")));

        let accepted = inspect_decrypted_payload_with_limits(
            valid,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 40,
            },
        );
        let accepted_inner = accepted.inner.expect("inner");
        assert_eq!(accepted_inner.text.as_deref(), Some("0123456789abcdefghij"));
        assert_eq!(accepted.body_text.as_deref(), Some("0123456789abcdefghij"));
        assert!(!accepted_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit")));

        let rejected = inspect_decrypted_payload_with_limits(
            valid,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 19,
            },
        );
        assert!(rejected.body_text.is_none());
        let rejected_inner = rejected.inner.expect("inner");
        assert!(rejected_inner.text.is_none());
        assert!(rejected_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (19 bytes)")));

        // 非法 UTF-8 按实际 lossy 长度（4 * 3 = 12）计费；派生 body_text 也计费。
        let invalid = [0xffu8; 4];
        let boundary = inspect_decrypted_payload_with_limits(
            &invalid,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 12,
            },
        );
        assert!(boundary.body_text.is_none());
        let boundary_inner = boundary.inner.expect("inner");
        assert_eq!(
            boundary_inner.text.as_deref(),
            Some("\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}")
        );
        assert!(boundary_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (12 bytes)")));
        let accepted = inspect_decrypted_payload_with_limits(
            &invalid,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 24,
            },
        );
        assert_eq!(
            accepted.inner.expect("inner").text.as_deref(),
            Some("\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}")
        );
        assert_eq!(
            accepted.body_text.as_deref(),
            Some("\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}")
        );
        let rejected = inspect_decrypted_payload_with_limits(
            &invalid,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 11,
            },
        );
        assert!(rejected.body_text.is_none());

        // 已有 text 时提前返回：不解析、不扣费、不产生 warning。
        let runner = no_command_runner();
        let config = SmimeConfig::default();
        let mut parser = InnerMimeParser::new(
            &config,
            &runner,
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 4,
            },
        );
        let mut inner = InnerMime {
            text: Some("existing".to_string()),
            ..InnerMime::default()
        };
        parser
            .process_raw_text_bytes(b"new text over budget", &mut inner)
            .unwrap();
        assert_eq!(inner.text.as_deref(), Some("existing"));
        assert_eq!(parser.total_bytes, 0);
        assert!(!parser.stopped);
        assert!(inner.warnings.is_empty());
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn pkcs7_mime_over_budget_skips_verify_and_decrypt_before_decode() {
        let signed_b64 =
            base64::engine::general_purpose::STANDARD.encode(signed_data_content_info_der());
        let enveloped_b64 =
            base64::engine::general_purpose::STANDARD.encode(enveloped_data_content_info_der());
        let cases: [(&str, &str, &str); 2] = [
            (
                "signed-data",
                "EAS_TEST_PFX_PW_PKCS7_BUDGET_SIGNED_ENV",
                &signed_b64,
            ),
            (
                "enveloped-data",
                "EAS_TEST_PFX_PW_PKCS7_BUDGET_ENVELOPED_ENV",
                &enveloped_b64,
            ),
        ];
        for (label, env_name, encoded) in cases {
            let (config, dir) = pfx_mock_config(&format!("pkcs7-budget-{label}"), env_name);
            let nested = format!(
                "Content-Type: multipart/mixed; boundary=m\r\n\r\n\
--m\r\n\
Content-Type: application/pkcs7-mime; smime-type={label}; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{encoded}\r\n\
--m--\r\n"
            );
            let runner = no_command_runner();
            let inspected = inspect_decrypted_payload_with_limits(
                nested.as_bytes(),
                &config,
                &runner,
                InnerMimeLimits {
                    max_depth: MAX_MIME_DEPTH,
                    max_parts: MAX_MIME_PARTS,
                    max_total_bytes: 8,
                },
            );
            assert!(
                runner.calls().is_empty(),
                "label={label} calls={:?}",
                runner.calls()
            );
            assert!(
                inspected.error.is_none(),
                "label={label} error={:?}",
                inspected.error
            );
            assert!(inspected.body_text.is_none(), "label={label}");
            assert!(inspected.verify.is_none(), "label={label}");
            let inner = inspected.inner.expect("inner");
            assert!(inner.html.is_none(), "label={label}");
            assert!(inner.text.is_none(), "label={label}");
            assert!(inner
                .warnings
                .iter()
                .any(|warning| warning.contains("MIME content size limit (8 bytes)")));

            let root = format!(
                "Content-Type: application/pkcs7-mime; smime-type={label}; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{encoded}\r\n"
            );
            let runner = no_command_runner();
            let inspected = inspect_decrypted_payload_with_limits(
                root.as_bytes(),
                &config,
                &runner,
                InnerMimeLimits {
                    max_depth: MAX_MIME_DEPTH,
                    max_parts: MAX_MIME_PARTS,
                    max_total_bytes: 8,
                },
            );
            assert!(
                runner.calls().is_empty(),
                "root label={label} calls={:?}",
                runner.calls()
            );
            assert!(
                inspected.error.is_none(),
                "root label={label} error={:?}",
                inspected.error
            );
            assert!(inspected.body_text.is_none(), "root label={label}");
            assert!(inspected.verify.is_none(), "root label={label}");
            let inner = inspected.inner.expect("inner");
            assert!(inner
                .warnings
                .iter()
                .any(|warning| warning.contains("MIME content size limit (8 bytes)")));

            let _ = fs::remove_dir_all(&dir);
            std::env::remove_var(env_name);
        }
    }

    #[test]
    fn signed_root_failure_is_consistent_across_opaque_der_and_nested_contexts() {
        let malformed = b"Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=s\r\n\r\n\
--s\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Must not leak</p>\r\n\
--s--\r\n";
        // opaque 顶层 eContent：直接解析返回 Err。
        let err =
            parse_inner_mime_content(malformed, &SmimeConfig::default(), &no_command_runner())
                .expect_err("malformed signed root must fail");
        assert!(
            err.contains("invalid multipart/signed content"),
            "err={err}"
        );

        let der = embedded_signed_data_der(malformed);
        let opaque_runner = |content: Vec<u8>| {
            MockRunner::new(move |call| {
                if call.args.first().map(String::as_str) == Some("pkcs7") {
                    return Ok(CommandOutput::success(
                        b"subject=CN=Alice\nissuer=CN=Test CA\n".to_vec(),
                    ));
                }
                fs::write(arg_value(call, "-out").unwrap(), &content).unwrap();
                Ok(CommandOutput::success(Vec::new()))
            })
        };

        // 裸 DER signedData 作为解密载荷。
        let inspected = inspect_decrypted_payload(
            &der,
            &openssl_verify_config(None),
            &opaque_runner(malformed.to_vec()),
        );
        assert!(inspected.body_text.is_none());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        let warning = inspected.warning.expect("warning");
        assert!(
            warning.contains("failed to parse signed MIME content")
                && warning.contains("invalid multipart/signed content"),
            "warning={warning}"
        );
        let inner = inspected.inner.expect("inner");
        assert!(inner.html.is_none());
        assert!(inner.text.is_none());
        assert!(inspected.verify.is_some());

        // MIME opaque signedData（application/pkcs7-mime; smime-type=signed-data）作为解密载荷。
        let encoded = base64::engine::general_purpose::STANDARD.encode(&der);
        let raw = format!(
            "Content-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{encoded}\r\n"
        );
        let inspected = inspect_decrypted_payload(
            raw.as_bytes(),
            &openssl_verify_config(None),
            &opaque_runner(malformed.to_vec()),
        );
        assert!(inspected.body_text.is_none());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        let warning = inspected.warning.expect("warning");
        assert!(
            warning.contains("failed to parse signed MIME content")
                && warning.contains("invalid multipart/signed content"),
            "warning={warning}"
        );
        assert!(inspected.inner.expect("inner").html.is_none());

        // 嵌套 signed（multipart/mixed 子节点）仍保留可读正文，但跳过签名 part 也要计入 part 上限。
        let nested_signed = b"Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=s\r\n\r\n\
--s\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Nested kept</p>\r\n\
--s\r\n\
Content-Type: application/pkcs7-signature\r\n\
Content-Transfer-Encoding: x-unknown\r\n\r\n\
AAAA\r\n\
--s--\r\n";
        let raw = format!(
            "Content-Type: multipart/mixed; boundary=m\r\n\r\n\
--m\r\n{}\r\n--m--\r\n",
            String::from_utf8_lossy(nested_signed)
        );
        let inspected = inspect_decrypted_payload_with_limits(
            raw.as_bytes(),
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: 3,
                max_total_bytes: MAX_MIME_TOTAL_BYTES,
            },
        );
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.html.as_deref(), Some("<p>Nested kept</p>"));
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("invalid multipart/signed content")));
        assert!(
            inner
                .warnings
                .iter()
                .any(|warning| warning.contains("MIME part limit (3)")),
            "warnings={:?}",
            inner.warnings
        );
    }

    #[test]
    fn pkcs7_classification_distinguishes_detached_opaque_enveloped_and_oversized() {
        let embedded = embedded_signed_data_der(b"hello");
        let embedded_len = embedded.len();
        assert_eq!(
            classify_top_level_pkcs7_payload(&embedded, embedded_len),
            Pkcs7PayloadKind::Opaque(embedded.clone())
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(&embedded, embedded_len - 1),
            Pkcs7PayloadKind::Oversized
        );

        let encoded = base64::engine::general_purpose::STANDARD.encode(&embedded);
        assert_eq!(
            classify_top_level_pkcs7_payload(encoded.as_bytes(), embedded_len),
            Pkcs7PayloadKind::Opaque(embedded.clone())
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(encoded.as_bytes(), embedded_len - 1),
            Pkcs7PayloadKind::Oversized
        );

        let detached = signed_data_content_info_der();
        let detached_len = detached.len();
        assert_eq!(
            classify_top_level_pkcs7_payload(&detached, detached_len),
            Pkcs7PayloadKind::Detached(detached.clone())
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(&detached, detached_len - 1),
            Pkcs7PayloadKind::Oversized
        );

        let detached_encoded = base64::engine::general_purpose::STANDARD.encode(&detached);
        assert_eq!(
            classify_top_level_pkcs7_payload(detached_encoded.as_bytes(), detached_len),
            Pkcs7PayloadKind::Detached(detached.clone())
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(detached_encoded.as_bytes(), detached_len - 1),
            Pkcs7PayloadKind::Oversized
        );

        let enveloped = enveloped_data_content_info_der();
        let enveloped_len = enveloped.len();
        assert_eq!(
            classify_top_level_pkcs7_payload(&enveloped, enveloped_len),
            Pkcs7PayloadKind::Enveloped
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(&enveloped, enveloped_len - 1),
            Pkcs7PayloadKind::Oversized
        );

        let enveloped_encoded = base64::engine::general_purpose::STANDARD.encode(&enveloped);
        assert_eq!(
            classify_top_level_pkcs7_payload(enveloped_encoded.as_bytes(), enveloped_len),
            Pkcs7PayloadKind::Enveloped
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(enveloped_encoded.as_bytes(), enveloped_len - 1),
            Pkcs7PayloadKind::Oversized
        );

        let wrapped = format!(
            "Content-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{encoded}\r\n"
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(wrapped.as_bytes(), embedded_len),
            Pkcs7PayloadKind::Opaque(embedded.clone())
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(wrapped.as_bytes(), embedded_len - 1),
            Pkcs7PayloadKind::Oversized
        );

        let wrapped_detached = format!(
            "Content-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{detached_encoded}\r\n"
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(wrapped_detached.as_bytes(), detached_len),
            Pkcs7PayloadKind::Detached(detached.clone())
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(wrapped_detached.as_bytes(), detached_len - 1),
            Pkcs7PayloadKind::Oversized
        );

        let wrapped_enveloped = format!(
            "Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{enveloped_encoded}\r\n"
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(wrapped_enveloped.as_bytes(), enveloped_len),
            Pkcs7PayloadKind::Enveloped
        );
        assert_eq!(
            classify_top_level_pkcs7_payload(wrapped_enveloped.as_bytes(), enveloped_len - 1),
            Pkcs7PayloadKind::Oversized
        );
    }

    #[test]
    fn pkcs7_classification_fails_closed_for_malformed_empty_and_forged_smime_type() {
        let malformed_cases: Vec<(&str, Vec<u8>)> = vec![
            ("truncated-tlv", vec![0x30, 0x82, 0x01, 0x00, 0x06]),
            (
                "older-minimal-signed-data-without-signer-infos",
                vec![
                    0x30, 0x10, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02,
                    0xa0, 0x03, 0x02, 0x01, 0x00,
                ],
            ),
            (
                "signed-data-wrong-inner-tags",
                vec![
                    0x30, 0x17, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02,
                    0xa0, 0x0a, 0x30, 0x08, 0x02, 0x01, 0x01, 0x31, 0x00, 0x30, 0x00, 0x30, 0x00,
                ],
            ),
            (
                "unknown-content-info-oid",
                vec![
                    0x30, 0x0b, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01,
                ],
            ),
        ];
        for (name, bytes) in malformed_cases {
            let kind = classify_top_level_pkcs7_payload(&bytes, MAX_MIME_TOTAL_BYTES);
            assert!(
                matches!(kind, Pkcs7PayloadKind::Invalid(_)),
                "case={name} kind={kind:?}"
            );
        }

        for empty in [
            Vec::new(),
            b" \n\t\r\n ".to_vec(),
            b"Content-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\r\n"
                .to_vec(),
        ] {
            let kind = classify_top_level_pkcs7_payload(&empty, MAX_MIME_TOTAL_BYTES);
            assert!(
                matches!(kind, Pkcs7PayloadKind::Invalid(_)),
                "empty kind={kind:?}"
            );
        }

        // 伪造 `smime-type=signed-data`：实际载荷不是 signed-data（任意垃圾/仅 data OID），
        // 必须按 DER 结构 fail-closed，不能降级为 detached。
        let forged_payloads: Vec<(&str, Vec<u8>)> = vec![
            ("not-der", b"not a CMS payload".to_vec()),
            (
                "data-oid-only",
                vec![
                    0x30, 0x0b, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01,
                ],
            ),
        ];
        for (name, payload) in forged_payloads {
            let encoded = base64::engine::general_purpose::STANDARD.encode(&payload);
            let wrapped = format!(
                "Content-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n"
            );
            let kind = classify_top_level_pkcs7_payload(wrapped.as_bytes(), MAX_MIME_TOTAL_BYTES);
            assert!(
                matches!(kind, Pkcs7PayloadKind::Invalid(_)),
                "case={name} kind={kind:?}"
            );
        }
    }

    #[test]
    fn inner_and_decrypted_pkcs7_malformed_and_unknown_oid_fail_closed() {
        let malformed_signed_data: Vec<u8> = vec![
            0x30, 0x10, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02, 0xa0,
            0x03, 0x02, 0x01, 0x00,
        ];
        let wrong_inner_tags: Vec<u8> = vec![
            0x30, 0x17, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02, 0xa0,
            0x0a, 0x30, 0x08, 0x02, 0x01, 0x01, 0x31, 0x00, 0x30, 0x00, 0x30, 0x00,
        ];
        let unknown_oid: Vec<u8> = vec![
            0x30, 0x0b, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01,
        ];
        let malformed_cases: Vec<(&str, Vec<u8>)> = vec![
            ("truncated-tlv", vec![0x30, 0x82, 0x01, 0x00, 0x06]),
            (
                "older-minimal-signed-data-without-signer-infos",
                malformed_signed_data,
            ),
            ("signed-data-wrong-inner-tags", wrong_inner_tags),
            ("unknown-content-info-oid", unknown_oid),
        ];

        for (name, bytes) in &malformed_cases {
            let runner = no_command_runner();
            let inspected = inspect_decrypted_payload_with_limits(
                bytes,
                &SmimeConfig::default(),
                &runner,
                InnerMimeLimits::default(),
            );
            assert!(
                runner.calls().is_empty(),
                "case={name} calls={:?}",
                runner.calls()
            );
            assert!(inspected.error.is_some(), "case={name} error missing");
            assert!(inspected.body_text.is_none(), "case={name}");
            assert!(inspected.verify.is_none(), "case={name}");
            let inner = inspected.inner.expect("inner");
            assert!(inner.html.is_none(), "case={name}");
            assert!(inner.text.is_none(), "case={name}");
            assert!(inner.attachments.is_empty(), "case={name}");
            assert!(inner.inline_parts.is_empty(), "case={name}");
        }

        // 裸 DER 进入内层解析同样只产生 warning，不降级为正文。
        let runner = no_command_runner();
        let inner = parse_inner_mime_content_with_limits(
            &malformed_cases[1].1,
            &SmimeConfig::default(),
            &runner,
            InnerMimeLimits::default(),
        )
        .expect("malformed nested DER is reported as warning");
        assert!(runner.calls().is_empty(), "calls={:?}", runner.calls());
        assert!(inner.html.is_none());
        assert!(inner.text.is_none());
        assert!(inner.attachments.is_empty());
        assert!(inner.inline_parts.is_empty());
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("invalid S/MIME PKCS#7 content")));

        // 嵌套 application/pkcs7-mime 声明 signed-data 但载荷畸形/未知 OID/解码失败时，
        // 只能产生 warning，绝不能降级为附件或正文。
        let nested_cases: Vec<(&str, String, &str)> = vec![
            (
                "malformed-signed-data",
                base64::engine::general_purpose::STANDARD.encode(&malformed_cases[1].1),
                "invalid nested S/MIME PKCS#7 content",
            ),
            (
                "wrong-inner-tags",
                base64::engine::general_purpose::STANDARD.encode(&malformed_cases[2].1),
                "invalid nested S/MIME PKCS#7 content",
            ),
            (
                "unknown-oid",
                base64::engine::general_purpose::STANDARD.encode(&malformed_cases[3].1),
                "invalid nested S/MIME PKCS#7 content",
            ),
            (
                "invalid-base64",
                "!!!!".to_string(),
                "invalid signed-data MIME content",
            ),
            (
                "non-cms-payload",
                base64::engine::general_purpose::STANDARD.encode(b"not a CMS payload"),
                "invalid signed-data MIME content",
            ),
        ];
        for (name, body, expected_warning) in nested_cases {
            let raw = format!(
                "Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\n\
Content-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{body}\r\n\
--m--\r\n"
            );
            let runner = no_command_runner();
            let inspected =
                inspect_decrypted_payload(raw.as_bytes(), &SmimeConfig::default(), &runner);
            assert!(
                runner.calls().is_empty(),
                "case={name} calls={:?}",
                runner.calls()
            );
            assert!(
                inspected.error.is_none(),
                "case={name} error={:?}",
                inspected.error
            );
            assert!(inspected.body_text.is_none(), "case={name}");
            assert!(inspected.verify.is_none(), "case={name}");
            let inner = inspected.inner.expect("inner");
            assert!(inner.html.is_none(), "case={name}");
            assert!(inner.text.is_none(), "case={name}");
            assert!(inner.attachments.is_empty(), "case={name}");
            assert!(inner.inline_parts.is_empty(), "case={name}");
            assert!(
                inner
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(expected_warning)),
                "case={name} warnings={:?}",
                inner.warnings
            );
        }
    }

    #[test]
    fn empty_decrypted_payload_is_reported_not_silent() {
        let inspected =
            inspect_decrypted_payload(b"", &SmimeConfig::default(), &no_command_runner());
        assert!(inspected.body_text.is_none());
        assert!(
            inspected
                .error
                .as_deref()
                .is_some_and(|error| error.contains("empty")),
            "error={:?}",
            inspected.error
        );

        let env_name = "EAS_TEST_PFX_PW_EMPTY_ENVELOPE_ENV";
        let (config, dir) = pfx_mock_config("empty-envelope", env_name);
        let runner = pfx_decrypt_runner(Vec::new(), false);
        let inspected =
            inspect_decrypted_payload(&enveloped_data_content_info_der(), &config, &runner);
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert!(inspected.body_text.is_none());
        assert!(
            inspected
                .warning
                .as_deref()
                .is_some_and(|warning| warning.contains("empty")),
            "warning={:?}",
            inspected.warning
        );
        let inner = inspected.inner.expect("inner");
        assert!(inner.html.is_none());
        assert!(inner.text.is_none());
        assert!(inner.attachments.is_empty());

        let der_b64 =
            base64::engine::general_purpose::STANDARD.encode(enveloped_data_content_info_der());
        let raw = format!(
            "Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n\
--m\r\n\
Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{der_b64}\r\n\
--m--\r\n"
        );
        let inspected = inspect_decrypted_payload(raw.as_bytes(), &config, &runner);
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert!(inspected.body_text.is_none());
        let inner = inspected.inner.expect("inner");
        assert!(inner.html.is_none());
        assert!(inner.text.is_none());
        assert!(inner.attachments.is_empty());
        assert!(inner.inline_parts.is_empty());
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("decrypted encrypted MIME content is empty")));

        let _ = fs::remove_dir_all(&dir);
        std::env::remove_var(env_name);
    }

    #[test]
    fn raw_pkcs7_classifier_is_bounded_for_long_ascii_zero_prefix() {
        // 0x30 同时是 ASCII '0' 与 DER SEQUENCE tag；大量 0x30 后接非文本字节
        // 必须一次有界返回 Invalid，不能因前缀递归/重复分类而栈溢出或 O(n²)。
        for tail in [0xffu8, 0x01] {
            let mut bytes = vec![0x30u8; 128 * 1024];
            bytes.push(tail);
            let classification = classify_raw_pkcs7(&bytes, MAX_MIME_TOTAL_BYTES);
            assert!(
                matches!(classification, RawPkcs7Classification::Invalid(_)),
                "tail={tail:#x} classification={classification:?}"
            );
        }

        // 回归：合法 DER、'0' 前缀 + 合法 DER（文本兼容）、普通纯文本语义不变。
        let der = signed_data_content_info_der();
        assert!(matches!(
            classify_raw_pkcs7(&der, MAX_MIME_TOTAL_BYTES),
            RawPkcs7Classification::Valid(RawPkcs7Kind::Detached)
        ));
        let mut prefixed = vec![b'0'];
        prefixed.extend_from_slice(&der);
        assert!(matches!(
            classify_raw_pkcs7(&prefixed, MAX_MIME_TOTAL_BYTES),
            RawPkcs7Classification::NotCms
        ));
        // 前缀兼容同样使用传入的原始 max_bytes；合法 DER 自身尺寸分类保持 Oversized。
        assert!(matches!(
            classify_raw_pkcs7(&der, 1),
            RawPkcs7Classification::Valid(RawPkcs7Kind::Oversized)
        ));
        assert!(matches!(
            classify_raw_pkcs7(&prefixed, 1),
            RawPkcs7Classification::NotCms
        ));
        assert!(matches!(
            classify_raw_pkcs7(b"0 plain text\r\nwith lines", MAX_MIME_TOTAL_BYTES),
            RawPkcs7Classification::NotCms
        ));
    }

    #[test]
    fn raw_der_and_nested_pkcs7_over_budget_make_zero_verify_or_decrypt_calls() {
        let embedded = embedded_signed_data_der(b"Payload that must not be verified");
        let over = embedded.len() - 1;
        let limits = InnerMimeLimits {
            max_depth: MAX_MIME_DEPTH,
            max_parts: MAX_MIME_PARTS,
            max_total_bytes: over,
        };
        let runner = no_command_runner();
        let inspected = inspect_decrypted_payload_with_limits(
            &embedded,
            &SmimeConfig::default(),
            &runner,
            limits,
        );
        assert!(runner.calls().is_empty(), "calls={:?}", runner.calls());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert!(inspected.body_text.is_none());
        assert!(inspected.verify.is_none());
        let inner = inspected.inner.expect("inner");
        assert!(inner.html.is_none());
        assert!(inner.text.is_none());
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains(&format!("MIME content size limit ({over} bytes)"))));

        let enveloped = enveloped_data_content_info_der();
        let over = enveloped.len() - 1;
        let runner = no_command_runner();
        let inspected = inspect_decrypted_payload_with_limits(
            &enveloped,
            &SmimeConfig::default(),
            &runner,
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: over,
            },
        );
        assert!(runner.calls().is_empty(), "calls={:?}", runner.calls());
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert!(inspected.body_text.is_none());
        assert!(inspected.verify.is_none());
        let inner = inspected.inner.expect("inner");
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains(&format!("MIME content size limit ({over} bytes)"))));

        let runner = no_command_runner();
        let inner = parse_inner_mime_content_with_limits(
            &embedded,
            &SmimeConfig::default(),
            &runner,
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: embedded.len() - 1,
            },
        )
        .expect("oversized nested DER is skipped");
        assert!(runner.calls().is_empty(), "calls={:?}", runner.calls());
        assert!(inner.html.is_none());
        assert!(inner.text.is_none());
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit")));
    }

    #[test]
    fn decoded_length_estimates_are_exact_for_base64_and_quoted_printable() {
        let base64_cases: [(&[u8], usize); 6] = [
            (b"TQ==", 1),
            (b"TQ", 1),
            (b"TWE=", 2),
            (b"TWFu", 3),
            (b"SGVs\r\nbG8=", 5),
            (b"", 0),
        ];
        for (body, expected) in base64_cases {
            assert_eq!(
                estimate_decoded_len(body, Some("base64")),
                expected,
                "body={body:?}"
            );
            assert_eq!(
                decode_cte(body, Some("base64")).unwrap().len(),
                expected,
                "body={body:?}"
            );
        }
        let qp_cases: [(&[u8], usize); 6] = [
            (b"=41", 1),
            (b"a=\r\nb", 2),
            (b"a=\nb", 2),
            (b"=41=\r\n=42", 2),
            (b"=ZZ", 3),
            (b"plain", 5),
        ];
        for (body, expected) in qp_cases {
            assert_eq!(
                estimate_decoded_len(body, Some("quoted-printable")),
                expected,
                "body={body:?}"
            );
            assert_eq!(
                decode_cte(body, Some("quoted-printable")).unwrap().len(),
                expected,
                "body={body:?}"
            );
        }
        assert_eq!(
            decode_cte(b"=41=\r\n=42", Some("quoted-printable")).unwrap(),
            b"AB"
        );
        assert_eq!(decode_cte(b"T\tQ =\r\n=", Some("base64")).unwrap(), b"M");
        assert_eq!(decode_cte(b"TQ", Some("base64")).unwrap(), b"M");
    }

    #[test]
    fn small_budgets_accept_padded_base64_and_qp_without_dropping_following_parts() {
        let cases: [(&str, &str, &[u8]); 2] =
            [("base64", "M", b"M"), ("quoted-printable", "A", b"B")];
        for (encoding, expected_body, expected_attachment) in cases {
            let (first_body, second_body) = if encoding == "base64" {
                ("TQ==", "TQ==")
            } else {
                ("=41", "=42")
            };
            let raw = format!(
                "Content-Type: multipart/mixed; boundary=m\r\n\r\n\
--m\r\n\
Content-Type: text/plain\r\n\
Content-Transfer-Encoding: {encoding}\r\n\r\n\
{first_body}\r\n\
--m\r\n\
Content-Type: application/octet-stream\r\n\
Content-Disposition: attachment; filename=\"a.bin\"\r\n\
Content-Transfer-Encoding: {encoding}\r\n\r\n\
{second_body}\r\n\
--m--\r\n"
            );
            let inspected = inspect_decrypted_payload_with_limits(
                raw.as_bytes(),
                &SmimeConfig::default(),
                &no_command_runner(),
                InnerMimeLimits {
                    max_depth: MAX_MIME_DEPTH,
                    max_parts: MAX_MIME_PARTS,
                    max_total_bytes: 3,
                },
            );
            assert!(
                inspected.error.is_none(),
                "encoding={encoding} error={:?}",
                inspected.error
            );
            assert_eq!(inspected.body_text.as_deref(), Some(expected_body));
            let inner = inspected.inner.expect("inner");
            assert_eq!(inner.text.as_deref(), Some(expected_body));
            assert_eq!(inner.attachments.len(), 1, "encoding={encoding}");
            assert_eq!(inner.attachments[0].data, expected_attachment);
            assert!(!inner
                .warnings
                .iter()
                .any(|warning| warning.contains("MIME content size limit")));
        }
    }

    #[test]
    fn small_budget_signature_part_and_pkcs7_use_exact_decoded_estimate() {
        // 签名 part 的 MIME 头是瞬态数据，预算只按解码后 DER 2 字节 + 正文 2 字节 + 派生 body 2 字节计费。
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode([0x30u8, 0x01]);
        assert_eq!(sig_b64, "MAE=");
        let raw = format!(
            "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=s\r\n\r\n\
--s\r\n\
Content-Type: text/plain\r\n\r\n\
hi\r\n\
--s\r\n\
Content-Type: application/pkcs7-signature\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{sig_b64}\r\n\
--s--\r\n"
        );
        let inspected = inspect_decrypted_payload_with_limits(
            raw.as_bytes(),
            &openssl_verify_config(None),
            &verify_ok_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 6,
            },
        );
        assert!(inspected.error.is_none(), "error={:?}", inspected.error);
        assert_eq!(inspected.body_text.as_deref(), Some("hi"));
        assert!(inspected.verify.is_some());
        let inner = inspected.inner.expect("inner");
        assert_eq!(inner.text.as_deref(), Some("hi"));
        assert!(!inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit")));

        // PKCS#7 MIME：DER 长度 % 3 == 2 时带一个 '=' padding，旧估算会多算 1 字节。
        let mut filler = Vec::new();
        let der = loop {
            let candidate = embedded_signed_data_der(&filler);
            if candidate.len() % 3 == 2 {
                break candidate;
            }
            filler.push(b'a');
        };
        let encoded = base64::engine::general_purpose::STANDARD.encode(&der);
        let wrapped = format!(
            "Content-Type: application/pkcs7-mime; smime-type=signed-data\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
{encoded}\r\n"
        );
        let entity = parse_entity(wrapped.as_bytes()).unwrap();
        assert_eq!(
            decode_pkcs7_entity_with_limit(&entity, der.len()).unwrap(),
            Some(der.clone())
        );
        assert_eq!(
            decode_pkcs7_entity_with_limit(&entity, der.len() - 1).unwrap(),
            None
        );
    }

    #[test]
    fn html_to_text_is_single_pass_and_body_text_shares_budget_boundaries() {
        assert_eq!(html_to_text("A &amp; B"), "A & B");
        assert_eq!(html_to_text("&amp;lt; &lt;br&gt; &#39;"), "&lt; <br> '");
        assert_eq!(
            html_to_text_with_limit("A &amp; B", 5).as_deref(),
            Some("A & B")
        );
        assert_eq!(html_to_text_with_limit("A &amp; B", 4), None);
        assert_eq!(
            html_to_text_with_limit("x<p>y</p>", 3).as_deref(),
            Some("xy\n")
        );
        assert_eq!(html_to_text_with_limit("x<p>y</p>", 2), None);

        // text-only：inner.text 与派生 body_text 各占 4 字节。
        let text_raw = b"Content-Type: text/plain\r\n\r\nabcd";
        let boundary = inspect_decrypted_payload_with_limits(
            text_raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 4,
            },
        );
        assert!(boundary.body_text.is_none());
        let boundary_inner = boundary.inner.expect("inner");
        assert_eq!(boundary_inner.text.as_deref(), Some("abcd"));
        assert!(boundary_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (4 bytes)")));

        let accepted = inspect_decrypted_payload_with_limits(
            text_raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 8,
            },
        );
        assert_eq!(accepted.body_text.as_deref(), Some("abcd"));
        assert_eq!(accepted.inner.expect("inner").text.as_deref(), Some("abcd"));

        // html-only：html 9 字节 + 派生文本 "Hi\n" 3 字节 = 12。
        let html_raw = b"Content-Type: text/html\r\n\r\n<p>Hi</p>";
        let boundary = inspect_decrypted_payload_with_limits(
            html_raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 11,
            },
        );
        assert!(boundary.body_text.is_none());
        let boundary_inner = boundary.inner.expect("inner");
        assert_eq!(boundary_inner.html.as_deref(), Some("<p>Hi</p>"));
        assert!(boundary_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (11 bytes)")));
        let accepted = inspect_decrypted_payload_with_limits(
            html_raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 12,
            },
        );
        assert_eq!(accepted.body_text.as_deref(), Some("Hi\n"));
        assert_eq!(
            accepted.inner.expect("inner").html.as_deref(),
            Some("<p>Hi</p>")
        );

        // html + text 同时驻留：8 + 2 + 派生 text 2 = 12；body_text 优先纯文本克隆。
        let alt_raw = b"Content-Type: multipart/alternative; boundary=a\r\n\r\n\
--a\r\n\
Content-Type: text/html\r\n\r\n\
<p>H</p>\r\n\
--a\r\n\
Content-Type: text/plain\r\n\r\n\
TT\r\n\
--a--\r\n";
        let boundary = inspect_decrypted_payload_with_limits(
            alt_raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 11,
            },
        );
        assert!(boundary.body_text.is_none());
        let boundary_inner = boundary.inner.expect("inner");
        assert_eq!(boundary_inner.html.as_deref(), Some("<p>H</p>"));
        assert_eq!(boundary_inner.text.as_deref(), Some("TT"));
        assert!(boundary_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit (11 bytes)")));
        let accepted = inspect_decrypted_payload_with_limits(
            alt_raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: 12,
            },
        );
        assert_eq!(accepted.body_text.as_deref(), Some("TT"));
        let accepted_inner = accepted.inner.expect("inner");
        assert_eq!(accepted_inner.html.as_deref(), Some("<p>H</p>"));
        assert_eq!(accepted_inner.text.as_deref(), Some("TT"));
        assert!(!accepted_inner
            .warnings
            .iter()
            .any(|warning| warning.contains("MIME content size limit")));
    }

    #[test]
    fn invalid_utf8_base64_is_rejected_without_lossy_expansion() {
        let mut invalid = vec![0xffu8; 4096];
        let estimate = estimate_decoded_len(&invalid, Some("base64"));
        assert_eq!(estimate, 3072);
        assert!(matches!(
            normalize_der_bytes(&invalid, estimate),
            Err(DerNormalizeError::Invalid(_))
        ));
        assert_eq!(
            normalize_der_bytes(&invalid, estimate - 1).unwrap_err(),
            DerNormalizeError::Oversized
        );
        assert!(decode_cte(&invalid, Some("base64")).is_err());

        // 估算刚好在预算内、解码立即因非法 UTF-8 字节失败，而不是先做 lossy 展开。
        let mut raw =
            b"Content-Type: text/plain\r\nContent-Transfer-Encoding: base64\r\n\r\n".to_vec();
        raw.extend_from_slice(&[0xffu8; 4096]);
        let inspected = inspect_decrypted_payload_with_limits(
            &raw,
            &SmimeConfig::default(),
            &no_command_runner(),
            InnerMimeLimits {
                max_depth: MAX_MIME_DEPTH,
                max_parts: MAX_MIME_PARTS,
                max_total_bytes: estimate,
            },
        );
        assert!(inspected.body_text.is_none());
        assert!(
            inspected
                .error
                .as_deref()
                .is_some_and(|error| error.contains("invalid base64")),
            "error={:?}",
            inspected.error
        );

        // 非法字节出现在合法前缀之后仍拒绝，不做字符级清洗。
        let mut tail_invalid = vec![b'A'; 4];
        tail_invalid.extend_from_slice(&[0xff; 8]);
        assert!(decode_cte(&tail_invalid, Some("base64")).is_err());
        invalid.clear();
    }
}
