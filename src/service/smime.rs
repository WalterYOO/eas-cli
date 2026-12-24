//! S/MIME 收信 service：取 `smime.p7m` / `smime.p7s` 字节并走解密/验签管线（P8a）。
//!
//! 安全约定：
//! - 附件字节优先读取 `attachment.local_path`（存在且可读）；否则通过 ItemOperations Fetch
//!   （幂等）取回，仅在本进程/临时文件（0700/0600，自动清理）中处理，**不写持久 attachments 目录**；
//! - 解密正文只返回给调用方展示，**不写回** `messages.body_text` / `body_state`，也不改变
//!   `attachment.local_path`；DB 其它字段保持不变。

use std::fs;
use std::path::Path;

use crate::config::SmimeConfig;
use crate::eas::item_ops;
use crate::eas::transport::CommandTransport;
use crate::error::{Error, Result};
use crate::service::read::require_message_exact;
use crate::smime::{
    self, append_warning, CommandRunner, InnerMime, SignerInfo, SmimeKind, SmimeResult,
    SmimeStatus, SmimeVerifyStatus, VerifyOutcome,
};
use crate::store::{MessageIdentity, Store, StoredAttachment, StoredMessage};

/// S/MIME 处理结果（明文只在内存中，不落库）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmimeOutcome {
    pub result: SmimeResult,
    /// 是否实际发起过 ItemOperations Fetch 取回 S/MIME 附件（包括失败或响应解码失败的尝试；
    /// 使用本地 `local_path` 时为 false，未找到 S/MIME 附件时也为 false）。
    pub fetched: bool,
}

/// 消息是否带有可离线读取的 S/MIME 附件（任意 `.p7m`/`.p7s` 附件有 `local_path` 且文件可读）。
pub fn has_local_smime_attachment(message: &StoredMessage) -> bool {
    message.attachments.iter().any(|attachment| {
        is_smime_candidate_name(attachment) && attachment_local_bytes(attachment).is_some()
    })
}

/// 按 [`find_smime_candidate`] 的 kind 优先规则判断实际选中的候选附件是否可离线读取。
///
/// 例如同时存在本地 `.p7s` 与未缓存 `.p7m` 时，`SmimeKind::Encrypted` 的候选是 `.p7m`，
/// 此处返回 `false`，调用方必须解析凭据并提供 Transport 以便联网 Fetch。
pub fn has_local_smime_candidate(message: &StoredMessage, kind: SmimeKind) -> bool {
    find_smime_candidate(message, kind)
        .is_some_and(|attachment| attachment_local_bytes(attachment).is_some())
}

fn is_smime_candidate_name(attachment: &StoredAttachment) -> bool {
    [
        attachment.display_name.as_deref(),
        Some(attachment.file_reference.as_str()),
    ]
    .into_iter()
    .flatten()
    .any(|name| {
        let base = name
            .trim()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        base.ends_with(".p7m") || base.ends_with(".p7s")
    })
}

/// 按 `kind` 优先查找 S/MIME 候选附件；找不到时回退到任意 `.p7m`/`.p7s` 附件，
/// 实际类型随后由 CMS 结构判定。
fn find_smime_candidate(message: &StoredMessage, kind: SmimeKind) -> Option<&StoredAttachment> {
    smime::find_smime_attachment(message, kind)
        .or_else(|| smime::find_any_smime_attachment(message))
}

fn attachment_local_bytes(attachment: &StoredAttachment) -> Option<Vec<u8>> {
    let path = attachment.local_path.as_deref()?;
    let path = Path::new(path);
    if !path.is_file() {
        return None;
    }
    fs::read(path).ok()
}

struct AttachmentLoad {
    bytes: Result<Vec<u8>>,
    /// 是否实际发起了 ItemOperations Fetch（响应解码失败也算已发起）。
    fetched: bool,
    from_local: bool,
}

/// P15 读信模式的 S/MIME 附件加载策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmimeLoadMode {
    /// 本地 `local_path` 优先，没有可读本地文件时才联网（旧行为）。
    LocalPreferred,
    /// 忽略本地缓存，强制 ItemOperations Fetch（`--fetch` 绕过缓存）。
    NetworkOnly,
    /// 只读本地缓存，不联网（`--fetch` 失败后的旧结果回退）。
    LocalOnly,
}

/// P15 读信模式加载的 S/MIME 附件字节（明文仅内存存活，不落库）。
#[derive(Debug)]
pub struct SmimeBytes {
    pub bytes: Result<Vec<u8>>,
    pub fetched: bool,
    pub from_local: bool,
}

/// 旧附件处理结果是否可用于 `--fetch` 失败时回退。
///
/// 解密/验签实际产出结果（包括签名验证失败状态）可用；仅报错且没有可用结果的
/// `Unverified` 结果（如 Fetch/凭据/解析失败）不可用。
pub fn smime_result_usable(result: &SmimeResult) -> bool {
    result.error.is_none() || result.status != SmimeStatus::Unverified
}

fn attachment_identity_error(expected: &MessageIdentity, attachment_id: i64) -> Error {
    Error::Config(format!(
        "attachment {attachment_id} in message {} no longer exists or has changed locally; \
         run `eas-cli sync` and retry",
        expected.message_id
    ))
}

fn require_attachment_exact(
    store: &Store,
    expected: &MessageIdentity,
    attachment: &StoredAttachment,
) -> Result<(StoredMessage, StoredAttachment)> {
    let message = require_message_exact(store, expected)?;
    let current = message
        .attachments
        .iter()
        .find(|candidate| {
            candidate.id == attachment.id && candidate.file_reference == attachment.file_reference
        })
        .cloned()
        .ok_or_else(|| attachment_identity_error(expected, attachment.id))?;
    Ok((message, current))
}

fn load_attachment_bytes(
    store: &Store,
    expected: &MessageIdentity,
    transport: &dyn CommandTransport,
    message: &StoredMessage,
    attachment: &StoredAttachment,
) -> Result<AttachmentLoad> {
    load_attachment_bytes_with_mode(
        store,
        expected,
        Some(transport),
        message,
        attachment,
        SmimeLoadMode::LocalPreferred,
    )
}

fn load_attachment_bytes_with_mode(
    store: &Store,
    expected: &MessageIdentity,
    transport: Option<&dyn CommandTransport>,
    message: &StoredMessage,
    attachment: &StoredAttachment,
    mode: SmimeLoadMode,
) -> Result<AttachmentLoad> {
    let (_, current) = require_attachment_exact(store, expected, attachment)?;
    if current.local_path != attachment.local_path {
        return Err(attachment_identity_error(expected, attachment.id));
    }
    if mode != SmimeLoadMode::NetworkOnly {
        if let Some(local_path) = current.local_path.as_deref() {
            if let Some(bytes) = attachment_local_bytes(&current) {
                // 读取本地文件后再确认消息身份与附件的 local_path 未被并发改写/复用。
                let (_, after) = require_attachment_exact(store, expected, attachment)?;
                if after.local_path.as_deref() != Some(local_path) {
                    return Err(attachment_identity_error(expected, attachment.id));
                }
                return Ok(AttachmentLoad {
                    bytes: Ok(bytes),
                    fetched: false,
                    from_local: true,
                });
            }
        }
        if mode == SmimeLoadMode::LocalOnly {
            return Ok(AttachmentLoad {
                bytes: Err(Error::Config(format!(
                    "S/MIME attachment for message {} is not available locally",
                    message.server_id
                ))),
                fetched: false,
                from_local: false,
            });
        }
    }
    let Some(transport) = transport else {
        return Ok(AttachmentLoad {
            bytes: Err(Error::Config(format!(
                "network fetch is not available for S/MIME attachment of message {}",
                message.server_id
            ))),
            fetched: false,
            from_local: false,
        });
    };
    // 发起 Fetch 前确认精确身份与附件仍归属于该消息。
    let (_, before_fetch) = require_attachment_exact(store, expected, attachment)?;
    if before_fetch.local_path != attachment.local_path {
        return Err(attachment_identity_error(expected, attachment.id));
    }
    let request = match item_ops::build_fetch_attachment_request(&before_fetch.file_reference) {
        Ok(request) => request,
        Err(err) => {
            return Ok(AttachmentLoad {
                bytes: Err(err),
                fetched: false,
                from_local: false,
            })
        }
    };
    let response = transport.post("ItemOperations", &request, true);
    // Fetch 返回后（包括网络错误）再次复查完整身份；消息被删除或 id 被复用时
    // 必须返回身份错误，不能继续解密/验签或输出旧消息结果。
    let _ = require_attachment_exact(store, expected, attachment)?;
    let response = match response {
        Ok(response) => response,
        Err(err) => {
            return Ok(AttachmentLoad {
                bytes: Err(Error::Protocol(format!(
                    "failed to fetch S/MIME attachment for message {}: {err}",
                    message.server_id
                ))),
                fetched: true,
                from_local: false,
            })
        }
    };
    let bytes = item_ops::parse_fetch_attachment_response(&response).map_err(|err| {
        Error::Protocol(format!(
            "failed to decode S/MIME attachment for message {}: {err}",
            message.server_id
        ))
    });
    Ok(AttachmentLoad {
        bytes,
        fetched: true,
        from_local: false,
    })
}

/// P15 读信模式按显式策略加载 S/MIME 附件字节。
///
/// 按 `expected` 复查完整身份；本地读取前后与 Fetch 后都做身份校验。
/// 返回的 [`SmimeBytes`] 中 `bytes` 为错误时不代表身份校验失败（身份错误仍以 `Err` 返回）。
pub fn load_smime_attachment_bytes(
    store: &Store,
    expected: &MessageIdentity,
    transport: Option<&dyn CommandTransport>,
    message: &StoredMessage,
    kind: SmimeKind,
    mode: SmimeLoadMode,
) -> Result<SmimeBytes> {
    let Some(attachment) = find_smime_candidate(message, kind) else {
        let name = match kind {
            SmimeKind::Encrypted => "smime.p7m",
            SmimeKind::Signed => "smime.p7s",
        };
        return Err(Error::Config(format!(
            "message {} ({}) has no {name} attachment",
            message.id, message.server_id
        )));
    };
    let load =
        load_attachment_bytes_with_mode(store, expected, transport, message, attachment, mode)?;
    Ok(SmimeBytes {
        bytes: load.bytes,
        fetched: load.fetched,
        from_local: load.from_local,
    })
}

fn push_body_candidate(candidates: &mut Vec<Vec<u8>>, text: &str) {
    if text.is_empty() {
        return;
    }
    let raw = text.as_bytes().to_vec();
    if !candidates.contains(&raw) {
        candidates.push(raw);
    }
    let normalized = if text.contains("\r\n") {
        text.replace("\r\n", "\n")
    } else {
        text.replace('\n', "\r\n")
    };
    let normalized = normalized.into_bytes();
    if !candidates.contains(&normalized) {
        candidates.push(normalized);
    }
}

/// detached 验签的外层候选正文：纯文本与 HTML（按 UTF-8 原样 + LF/CRLF 换行变体）。
fn body_candidates(body_text: Option<&str>, body_html: Option<&str>) -> Vec<Vec<u8>> {
    let mut candidates = Vec::new();
    if let Some(text) = body_text {
        push_body_candidate(&mut candidates, text);
    }
    if let Some(html) = body_html {
        push_body_candidate(&mut candidates, html);
    }
    candidates
}

fn combine_warning(existing: Option<String>, verification: &VerifyOutcome) -> Option<String> {
    match (&existing, &verification.warning) {
        (Some(base), Some(extra)) => Some(append_warning(Some(base.clone()), extra)),
        (None, Some(extra)) => Some(extra.clone()),
        (Some(base), None) => Some(base.clone()),
        (None, None) => None,
    }
}

/// 处理一条已知为 S/MIME 的消息：解密（`smime.p7m`）或验签（`smime.p7s`）。
///
/// - `store` 用于按 `expected` 的完整本地身份复查消息与附件；**不会**写入或修改 DB
///   （测试断言 DB 未被改写）。
/// - 消息/附件身份在 Fetch 或本地读取前后失效时返回 `Err(Error::Config)`；
///   其余解密/验签失败仍降级为带 `error`/`warning` 的 [`SmimeOutcome`]。
pub fn decrypt_message(
    store: &Store,
    expected: &MessageIdentity,
    transport: &dyn CommandTransport,
    message: &StoredMessage,
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> Result<SmimeOutcome> {
    if message.id != expected.message_id
        || message.folder_id != expected.folder_id
        || message.server_id != expected.server_id
    {
        return Err(Error::Config(format!(
            "message {} no longer exists or has changed locally; run `eas-cli sync` and retry",
            expected.message_id
        )));
    }
    let current = require_message_exact(store, expected)?;
    let Some(kind) = smime::detect_smime(&current) else {
        return Err(Error::InvalidInput(format!(
            "message {} ({}) is not an S/MIME message",
            current.id, current.server_id
        )));
    };
    match kind {
        SmimeKind::Encrypted => {
            handle_encrypted(store, expected, transport, &current, config, runner)
        }
        SmimeKind::Signed => handle_signed(store, expected, transport, &current, config, runner),
    }
}

pub fn missing_attachment_outcome(
    kind: SmimeKind,
    message: &StoredMessage,
    fetched: bool,
) -> SmimeOutcome {
    let name = match kind {
        SmimeKind::Encrypted => "smime.p7m",
        SmimeKind::Signed => "smime.p7s",
    };
    SmimeOutcome {
        result: SmimeResult {
            kind,
            status: SmimeStatus::Unverified,
            backend: None,
            signer: None,
            body_text: if kind == SmimeKind::Signed {
                message.body_text.clone()
            } else {
                None
            },
            warning: None,
            error: Some(format!(
                "message {} ({}) has no {name} attachment",
                message.id, message.server_id
            )),
            body_authoritative: false,
            inner: None,
        },
        fetched,
    }
}

fn handle_encrypted(
    store: &Store,
    expected: &MessageIdentity,
    transport: &dyn CommandTransport,
    message: &StoredMessage,
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> Result<SmimeOutcome> {
    let Some(attachment) = smime::find_smime_attachment(message, SmimeKind::Encrypted) else {
        return Ok(missing_attachment_outcome(
            SmimeKind::Encrypted,
            message,
            false,
        ));
    };
    let load = load_attachment_bytes(store, expected, transport, message, attachment)?;
    let fetched = load.fetched;
    let bytes = match load.bytes {
        Ok(bytes) => bytes,
        Err(err) => {
            return Ok(SmimeOutcome {
                result: SmimeResult::error_result(SmimeKind::Encrypted, err.to_string()),
                fetched,
            })
        }
    };
    Ok(decrypt_encrypted_bytes(&bytes, config, runner, fetched))
}

/// 使用已加载的 `smime.p7m` 字节解密并检查内层 MIME（P15 与旧路径共用）。
pub fn decrypt_encrypted_bytes(
    bytes: &[u8],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
    fetched: bool,
) -> SmimeOutcome {
    let decrypted = match smime::decrypt_p7m_bytes(bytes, config, runner) {
        Ok(decrypted) => decrypted,
        Err(err) => {
            return SmimeOutcome {
                result: SmimeResult::error_result(
                    SmimeKind::Encrypted,
                    format!("failed to decrypt S/MIME message: {err}"),
                ),
                fetched,
            }
        }
    };
    let inspected = smime::inspect_decrypted_payload(&decrypted.bytes, config, runner);
    let mut warning = inspected.warning;
    let mut error = inspected.error;
    let mut signer: Option<SignerInfo> = None;
    let status = match &inspected.verify {
        Some(verify) => {
            signer = verify.signer.clone();
            warning = combine_warning(warning, verify);
            match verify.status {
                SmimeVerifyStatus::Valid => SmimeStatus::DecryptedAndVerified,
                SmimeVerifyStatus::Invalid => {
                    if let Some(verify_error) = &verify.error {
                        error = Some(append_warning(error, verify_error));
                    } else if error.is_none() {
                        error = Some("signature verification failed".to_string());
                    }
                    SmimeStatus::VerificationFailed
                }
                SmimeVerifyStatus::Unverified => {
                    if let Some(verify_error) = &verify.error {
                        error = Some(append_warning(error, verify_error));
                    }
                    if inspected.body_text.is_some() {
                        SmimeStatus::Decrypted
                    } else {
                        SmimeStatus::Unverified
                    }
                }
            }
        }
        None => {
            if inspected.body_text.is_some() {
                SmimeStatus::Decrypted
            } else if error.is_some() {
                SmimeStatus::Unverified
            } else {
                SmimeStatus::Decrypted
            }
        }
    };
    SmimeOutcome {
        result: SmimeResult {
            kind: SmimeKind::Encrypted,
            status,
            backend: Some(decrypted.backend),
            signer,
            body_text: inspected.body_text,
            warning,
            error,
            body_authoritative: inspected.body_authoritative,
            inner: inspected.inner,
        },
        fetched,
    }
}

fn handle_signed(
    store: &Store,
    expected: &MessageIdentity,
    transport: &dyn CommandTransport,
    message: &StoredMessage,
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> Result<SmimeOutcome> {
    handle_signed_with_limit(
        store,
        expected,
        transport,
        message,
        config,
        runner,
        smime::MAX_MIME_TOTAL_BYTES,
    )
}

fn handle_signed_with_limit(
    store: &Store,
    expected: &MessageIdentity,
    transport: &dyn CommandTransport,
    message: &StoredMessage,
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
    max_payload_bytes: usize,
) -> Result<SmimeOutcome> {
    let Some(attachment) = smime::find_smime_attachment(message, SmimeKind::Signed) else {
        return Ok(missing_attachment_outcome(
            SmimeKind::Signed,
            message,
            false,
        ));
    };
    let load = load_attachment_bytes(store, expected, transport, message, attachment)?;
    let fetched = load.fetched;
    let bytes = match load.bytes {
        Ok(bytes) => bytes,
        Err(err) => {
            return Ok(SmimeOutcome {
                result: SmimeResult {
                    kind: SmimeKind::Signed,
                    status: SmimeStatus::Unverified,
                    backend: Some(smime::verify_backend(config)),
                    signer: None,
                    body_text: message.body_text.clone(),
                    warning: None,
                    error: Some(err.to_string()),
                    body_authoritative: false,
                    inner: None,
                },
                fetched,
            })
        }
    };
    Ok(verify_signed_bytes(
        message,
        &bytes,
        config,
        runner,
        fetched,
        max_payload_bytes,
    ))
}

/// 使用已加载的 `smime.p7s` 字节按顶层 CMS 结构验签（P15 与旧路径共用）。
pub fn verify_signed_bytes(
    message: &StoredMessage,
    bytes: &[u8],
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
    fetched: bool,
    max_payload_bytes: usize,
) -> SmimeOutcome {
    let candidates = body_candidates(message.body_text.as_deref(), message.body_html.as_deref());
    let mut body_text = message.body_text.clone();
    let mut body_authoritative = false;
    let mut inner: Option<InnerMime> = None;
    let mut parse_warning: Option<String> = None;
    let verify = match smime::classify_top_level_pkcs7_payload(bytes, max_payload_bytes) {
        smime::Pkcs7PayloadKind::Opaque(der) => {
            // opaque signedData 一旦识别成功，正文只来自 eContent；即使内容为空/仅附件，
            // 也不能回退到缓存的外部正文或 HTML（与文件名无关，只看 CMS 结构）。
            body_authoritative = true;
            body_text = None;
            let opaque = smime::verify_opaque_signed_data(&der, config, runner);
            inner = Some(InnerMime::default());
            if let Some(content) = &opaque.content {
                match smime::parse_inner_mime_content_with_body_text(content, config, runner) {
                    Ok((parsed, derived_body)) => {
                        body_text = derived_body;
                        inner = Some(parsed);
                    }
                    Err(message) => {
                        parse_warning =
                            Some(format!("failed to parse signed MIME content: {message}"));
                    }
                }
            }
            opaque.outcome
        }
        smime::Pkcs7PayloadKind::Detached(der) => {
            smime::verify_detached_p7s_candidates(&der, &candidates, config, runner)
        }
        smime::Pkcs7PayloadKind::Invalid(message) => {
            // 畸形/空载荷/未知 CMS 结构不能走 detached 验签或展示外层正文。
            body_authoritative = true;
            body_text = None;
            inner = Some(InnerMime::default());
            smime::VerifyOutcome::error(
                SmimeVerifyStatus::Unverified,
                format!("invalid S/MIME signed attachment structure: {message}"),
            )
        }
        smime::Pkcs7PayloadKind::Oversized => {
            // 超限时绝不回退 detached 验签或外层缓存正文。
            body_authoritative = true;
            body_text = None;
            inner = Some(InnerMime::default());
            smime::VerifyOutcome::error(
                SmimeVerifyStatus::Unverified,
                format!("S/MIME signed payload exceeds size limit ({max_payload_bytes} bytes)"),
            )
        }
        smime::Pkcs7PayloadKind::Enveloped => {
            // 签名附件里实际是 enveloped-data：不能当 detached 验签，也不能展示外部缓存正文。
            body_authoritative = true;
            body_text = None;
            inner = Some(InnerMime::default());
            smime::VerifyOutcome::error(
                SmimeVerifyStatus::Unverified,
                "S/MIME signed attachment contains enveloped-data, not signed-data".to_string(),
            )
        }
    };
    let status = match verify.status {
        SmimeVerifyStatus::Valid => SmimeStatus::Verified,
        SmimeVerifyStatus::Invalid => SmimeStatus::VerificationFailed,
        SmimeVerifyStatus::Unverified => SmimeStatus::Unverified,
    };
    let warning = match (parse_warning, verify.warning) {
        (Some(parse), Some(verify_warning)) => Some(format!("{parse}; {verify_warning}")),
        (Some(parse), None) => Some(parse),
        (None, verify_warning) => verify_warning,
    };
    SmimeOutcome {
        result: SmimeResult {
            kind: SmimeKind::Signed,
            status,
            backend: Some(smime::verify_backend(config)),
            signer: verify.signer,
            body_text,
            warning,
            error: verify.error,
            body_authoritative,
            inner,
        },
        fetched,
    }
}

/// 构造 S/MIME 错误结果（旧路径与 P15 失败展示共用）。不让错误信息包含凭据。
pub fn smime_error_result(
    kind: SmimeKind,
    message: &StoredMessage,
    config: &SmimeConfig,
    error: impl Into<String>,
) -> SmimeResult {
    SmimeResult {
        kind,
        status: SmimeStatus::Unverified,
        backend: if kind == SmimeKind::Signed {
            Some(smime::verify_backend(config))
        } else {
            None
        },
        signer: None,
        body_text: if kind == SmimeKind::Signed {
            message.body_text.clone()
        } else {
            None
        },
        warning: None,
        error: Some(error.into()),
        body_authoritative: false,
        inner: None,
    }
}

/// 给已有结果追加 warning（`--fetch` 回退旧附件结果时使用）。
pub fn with_result_warning(mut outcome: SmimeOutcome, warning: &str) -> SmimeOutcome {
    outcome.result.warning = Some(append_warning(outcome.result.warning.take(), warning));
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eas::models::Folder;
    use crate::wbxml::{encode, tokens, WbxmlNode};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use crate::smime::{CommandOutput, CommandRunner};
    use crate::store::{NewAttachment, NewMessage};

    const PAGE_IO: u8 = tokens::PAGE_ITEM_OPERATIONS;

    enum MockReply {
        Ok(Vec<u8>),
        Err(String),
    }

    struct MockTransport {
        replies: RefCell<VecDeque<MockReply>>,
        requests: RefCell<Vec<(String, Vec<u8>, bool)>>,
    }

    impl MockTransport {
        fn new(replies: Vec<MockReply>) -> Self {
            Self {
                replies: RefCell::new(VecDeque::from(replies)),
                requests: RefCell::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<(String, Vec<u8>, bool)> {
            self.requests.borrow().clone()
        }
    }

    impl CommandTransport for MockTransport {
        fn post(&self, cmd: &str, body: &[u8], idempotent: bool) -> Result<Vec<u8>> {
            self.requests
                .borrow_mut()
                .push((cmd.to_string(), body.to_vec(), idempotent));
            match self.replies.borrow_mut().pop_front() {
                Some(MockReply::Ok(bytes)) => Ok(bytes),
                Some(MockReply::Err(message)) => Err(Error::Network(message)),
                None => Err(Error::Network("no reply configured".to_string())),
            }
        }
    }

    struct MutatingTransport<'a> {
        store: &'a Store,
        reply: Vec<u8>,
        after_post: Box<dyn Fn(&Store)>,
        posts: RefCell<usize>,
    }

    impl CommandTransport for MutatingTransport<'_> {
        fn post(&self, _cmd: &str, _body: &[u8], _idempotent: bool) -> Result<Vec<u8>> {
            *self.posts.borrow_mut() += 1;
            (self.after_post)(self.store);
            Ok(self.reply.clone())
        }
    }

    type MockHandler<'a> = Box<dyn Fn(&str, &[String]) -> Result<CommandOutput> + 'a>;

    struct MockRunner<'a> {
        calls: RefCell<Vec<Vec<String>>>,
        handler: MockHandler<'a>,
    }

    impl<'a> MockRunner<'a> {
        fn new(handler: impl Fn(&str, &[String]) -> Result<CommandOutput> + 'a) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                handler: Box::new(handler),
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.borrow().clone()
        }
    }

    impl<'a> CommandRunner for MockRunner<'a> {
        fn run(
            &self,
            program: &str,
            args: &[String],
            _env: &[(String, String)],
            _stdin: Option<&[u8]>,
            _timeout: Duration,
        ) -> Result<CommandOutput> {
            self.calls.borrow_mut().push(args.to_vec());
            (self.handler)(program, args)
        }
    }

    fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter()
            .position(|arg| arg == flag)
            .and_then(|index| args.get(index + 1))
            .map(String::as_str)
    }

    fn fetch_attachment_response(bytes: &[u8]) -> Vec<u8> {
        use base64::Engine;
        let data = WbxmlNode::text(
            PAGE_IO,
            "Data",
            base64::engine::general_purpose::STANDARD.encode(bytes),
        );
        let properties = WbxmlNode::with_children(PAGE_IO, "Properties", vec![data]);
        let fetch = WbxmlNode::with_children(
            PAGE_IO,
            "Fetch",
            vec![WbxmlNode::text(PAGE_IO, "Status", "1"), properties],
        );
        let root = WbxmlNode::with_children(
            PAGE_IO,
            "ItemOperations",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", "1"),
                WbxmlNode::with_children(PAGE_IO, "Response", vec![fetch]),
            ],
        );
        encode(&root).unwrap()
    }

    struct TempDb {
        dir: PathBuf,
    }

    impl TempDb {
        fn new(name: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "eas-cli-service-smime-test-{}-{}-{name}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn setup(name: &str) -> (TempDb, Store, i64) {
        let db = TempDb::new(name);
        let store = Store::open(&db.dir.join("eas.db")).unwrap();
        let account_id = store
            .upsert_account(
                "alice@example.com",
                "mail.example.com",
                "eascli-12345678",
                "eascli",
            )
            .unwrap();
        let folders = store
            .upsert_folders(
                account_id,
                &[Folder {
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap();
        (db, store, folders[0].id)
    }

    fn identity_for_message(store: &Store, message_id: i64) -> MessageIdentity {
        let message = store.get_message(message_id).unwrap().unwrap();
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        MessageIdentity::new(folder.account_id, &message)
    }

    fn mark_attachment_local(store: &Store, message_id: i64, local_path: &str) {
        let message = store.get_message(message_id).unwrap().unwrap();
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        let identity = crate::store::MessageIdentity::new(folder.account_id, &message);
        let attachment = &message.attachments[0];
        assert!(store
            .update_attachment_local_path(
                &identity,
                attachment.id,
                &attachment.file_reference,
                local_path,
            )
            .unwrap());
    }

    fn insert_message(
        store: &Store,
        folder_id: i64,
        server_id: &str,
        body_text: Option<&str>,
        smime: Option<&str>,
        attachments: Vec<NewAttachment>,
    ) -> i64 {
        store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: server_id.to_string(),
                    subject: Some("S/MIME test".to_string()),
                    from_addr: Some("Alice <alice@example.com>".to_string()),
                    to_addrs: vec!["bob@example.com".to_string()],
                    cc_addrs: vec![],
                    received_at: Some("2026-12-20T10:00:00.000Z".to_string()),
                    read: false,
                    importance: 1,
                    message_class: Some("IPM.Note".to_string()),
                    body_text: body_text.map(str::to_string),
                    body_state: if body_text.is_some() {
                        "full".to_string()
                    } else {
                        "missing".to_string()
                    },
                    has_attachments: !attachments.is_empty(),
                    smime: smime.map(str::to_string),
                    attachments,
                    present: crate::eas::models::PresentFields::all(),
                },
            )
            .unwrap()
    }

    fn setup_second_account(store: &Store) -> i64 {
        let account_id = store
            .upsert_account(
                "bob@example.com",
                "mail.example.com",
                "eascli-87654321",
                "eascli",
            )
            .unwrap();
        let folders = store
            .upsert_folders(
                account_id,
                &[Folder {
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap();
        folders[0].id
    }

    fn attachment(display_name: &str, file_reference: &str, size: Option<u32>) -> NewAttachment {
        NewAttachment {
            display_name: Some(display_name.to_string()),
            file_reference: file_reference.to_string(),
            size,
            is_inline: false,
            content_id: None,
        }
    }

    fn pfx_config(pfx: &Path) -> SmimeConfig {
        SmimeConfig {
            pfx_path: Some(pfx.to_path_buf()),
            pfx_password_env: Some("EAS_TEST_PFX_PW".to_string()),
            ca_file: None,
            default_mode: None,
            cert_thumbprint: None,
        }
    }

    fn openssl_verify_config() -> SmimeConfig {
        SmimeConfig {
            pfx_path: Some(PathBuf::from("unused-verify-only.p12")),
            ..SmimeConfig::default()
        }
    }

    fn opaque_signed_p7s(opaque_content: &[u8]) -> Vec<u8> {
        fn der_node(tag: u8, value: &[u8]) -> Vec<u8> {
            let mut out = vec![tag];
            let len = value.len();
            if len < 0x80 {
                out.push(len as u8);
            } else {
                let bytes = len.to_be_bytes();
                let first = bytes
                    .iter()
                    .position(|byte| *byte != 0)
                    .unwrap_or(bytes.len() - 1);
                let significant = &bytes[first..];
                assert!(significant.len() < 0x80);
                out.push(0x80 | significant.len() as u8);
                out.extend_from_slice(significant);
            }
            out.extend_from_slice(value);
            out
        }
        let oid_data = [
            0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01,
        ];
        let econtent = der_node(0xa0, &der_node(0x04, opaque_content));
        let mut encap_body = oid_data.to_vec();
        encap_body.extend_from_slice(&econtent);
        let encap = der_node(0x30, &encap_body);
        let mut signed_data_body = vec![0x02, 0x01, 0x01, 0x31, 0x00];
        signed_data_body.extend_from_slice(&encap);
        signed_data_body.extend_from_slice(&[0x31, 0x00]);
        let explicit = der_node(0xa0, &der_node(0x30, &signed_data_body));
        let mut content_info_body = vec![
            0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02,
        ];
        content_info_body.extend_from_slice(&explicit);
        der_node(0x30, &content_info_body)
    }

    fn detached_signed_p7s() -> Vec<u8> {
        // 最小但结构完整的 DER ContentInfo(signedData)，encapsulatedContentInfo 没有 eContent。
        vec![
            0x30, 0x23, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02, 0xa0,
            0x16, 0x30, 0x14, 0x02, 0x01, 0x01, 0x31, 0x00, 0x30, 0x0b, 0x06, 0x09, 0x2a, 0x86,
            0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01, 0x31, 0x00,
        ]
    }

    fn enveloped_p7s() -> Vec<u8> {
        // 最小 DER ContentInfo(envelopedData)，签名附件里出现即拒绝，不能走 detached。
        vec![
            0x30, 0x10, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x03, 0xa0,
            0x03, 0x02, 0x01, 0x00,
        ]
    }

    fn mime_wrapped_pkcs7(smime_type: &str, der: &[u8]) -> Vec<u8> {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(der);
        format!(
            "Content-Type: application/pkcs7-mime; smime-type={smime_type}; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n"
        )
        .into_bytes()
    }

    fn success_runner(plain: Vec<u8>) -> MockRunner<'static> {
        MockRunner::new(move |_program, args| {
            let out = arg_value(args, "-out").unwrap().to_string();
            if args.first().map(String::as_str) == Some("pkcs12") {
                fs::write(&out, b"PEM").unwrap();
                Ok(CommandOutput::success(Vec::new()))
            } else {
                fs::write(&out, &plain).unwrap();
                Ok(CommandOutput::success(Vec::new()))
            }
        })
    }

    #[test]
    fn decrypt_message_uses_local_p7m_and_does_not_modify_db() {
        let (db, store, folder_id) = setup("local_decrypt");
        let p7m_path = db.dir.join("smime.p7m");
        fs::write(&p7m_path, b"fake-p7m-der").unwrap();
        let plain =
            b"Content-Type: text/plain; charset=utf-8\r\n\r\nDecrypted local body\r\n".to_vec();
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-local",
            None,
            None,
            vec![attachment("smime.p7m", "ref-p7m", Some(11))],
        );
        let mut message = store.get_message(id).unwrap().unwrap();
        message.attachments[0].local_path = Some(p7m_path.to_string_lossy().into_owned());
        // 把 local_path 记入 DB 以验证不会被改变。
        mark_attachment_local(&store, id, &p7m_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let before = message.clone();

        let pfx = db.dir.join("id.p12");
        fs::write(&pfx, b"p12").unwrap();
        let config = pfx_config(&pfx);
        let runner = success_runner(plain.clone());
        let transport = MockTransport::new(vec![]);

        // 用 process env 走公开入口（设置独立 env 名，测完清理）。
        // 这里直接调用 with_ 变体以免污染进程环境；service 内部用公开入口，改用 env 测试。
        std::env::set_var("EAS_TEST_PFX_PW_SERVICE_LOCAL", "pw");
        let config_with_env = SmimeConfig {
            pfx_password_env: Some("EAS_TEST_PFX_PW_SERVICE_LOCAL".to_string()),
            ..config
        };
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &config_with_env,
            &runner,
        )
        .expect("decrypt");
        std::env::remove_var("EAS_TEST_PFX_PW_SERVICE_LOCAL");

        assert!(!outcome.fetched);
        assert_eq!(outcome.result.kind, SmimeKind::Encrypted);
        assert_eq!(outcome.result.status, SmimeStatus::Decrypted);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Decrypted local body\r\n")
        );
        assert!(outcome.result.error.is_none());
        assert!(transport.requests().is_empty());
        // DB 未被改写：正文仍为空、body_state/attachment.local_path 不变。
        let after = store.get_message(id).unwrap().unwrap();
        assert_eq!(after, before);
        assert!(after.body_text.is_none());
        assert_eq!(after.body_state, "missing");
        assert_eq!(
            after.attachments[0].local_path.as_deref(),
            Some(p7m_path.to_string_lossy().as_ref())
        );
        assert!(has_local_smime_attachment(&message));
    }

    #[test]
    fn decrypt_message_fetches_p7m_when_no_local_copy_without_persisting() {
        let (_db, store, folder_id) = setup("fetch_decrypt");
        let pfx_dir = TempDb::new("fetch_pfx");
        let pfx = pfx_dir.dir.join("id.p12");
        fs::write(&pfx, b"p12").unwrap();
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("EAS_TEST_PFX_PW_FETCH".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        std::env::set_var("EAS_TEST_PFX_PW_FETCH", "pw");
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-fetch",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "ref-p7m", Some(11))],
        );
        let message = store.get_message(id).unwrap().unwrap();
        let before = message.clone();
        assert!(!has_local_smime_attachment(&message));

        let captured_dir: RefCell<Option<PathBuf>> = RefCell::new(None);
        let captured_ref = &captured_dir;
        let runner = MockRunner::new(move |_program, args| {
            if args.first().map(String::as_str) == Some("pkcs12") {
                let out = arg_value(args, "-out").unwrap();
                fs::write(out, b"PEM").unwrap();
                Ok(CommandOutput::success(Vec::new()))
            } else {
                let input = PathBuf::from(arg_value(args, "-in").unwrap());
                assert_eq!(fs::read(&input).unwrap(), b"fetched-p7m-der");
                *captured_ref.borrow_mut() = Some(input.parent().unwrap().to_path_buf());
                let out = arg_value(args, "-out").unwrap();
                fs::write(
                    out,
                    b"Content-Type: text/plain\r\n\r\nFetched decrypted body\r\n",
                )
                .unwrap();
                Ok(CommandOutput::success(Vec::new()))
            }
        });
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_attachment_response(
            b"fetched-p7m-der",
        ))]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &config,
            &runner,
        )
        .expect("decrypt fetched");
        std::env::remove_var("EAS_TEST_PFX_PW_FETCH");

        assert!(outcome.fetched);
        assert_eq!(outcome.result.status, SmimeStatus::Decrypted);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Fetched decrypted body\r\n")
        );
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "ItemOperations");
        assert!(requests[0].2, "attachment fetch must be idempotent");
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored, before);
        assert!(stored.attachments[0].local_path.is_none());
        let tmp = captured_dir.borrow().clone().unwrap();
        assert!(!tmp.exists(), "temp dir must be cleaned");
    }

    #[test]
    fn decrypt_message_fetch_failure_returns_error_result_not_panic() {
        let (_db, store, folder_id) = setup("fetch_fail");
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-fail",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "ref-p7m", None)],
        );
        let message = store.get_message(id).unwrap().unwrap();
        let before = message.clone();
        let transport = MockTransport::new(vec![MockReply::Err("network down".to_string())]);
        let runner = MockRunner::new(|_, _| Err(Error::Protocol("should not run".to_string())));
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect("should degrade to outcome error");
        assert_eq!(outcome.result.status, SmimeStatus::Unverified);
        assert!(outcome
            .result
            .error
            .as_deref()
            .unwrap()
            .contains("network down"));
        assert!(
            outcome.fetched,
            "fetch attempt should be recorded even on failure"
        );
        assert!(runner.calls().is_empty());
        assert_eq!(store.get_message(id).unwrap().unwrap(), before);
        assert_eq!(transport.requests().len(), 1);
    }

    #[test]
    fn fetch_decode_failure_reports_fetched_attempted() {
        let (_db, store, folder_id) = setup("fetch_decode_fail");
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-decode-fail",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "ref-p7m", None)],
        );
        let message = store.get_message(id).unwrap().unwrap();
        let transport = MockTransport::new(vec![MockReply::Ok(b"not-wbxml".to_vec())]);
        let runner = MockRunner::new(|_, _| Err(Error::Protocol("should not run".to_string())));
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect("decode failure should degrade to error outcome");
        assert_eq!(outcome.result.status, SmimeStatus::Unverified);
        let error = outcome.result.error.as_deref().unwrap();
        assert!(
            error.contains("failed to decode S/MIME attachment"),
            "error={error}"
        );
        assert!(
            outcome.fetched,
            "decode failure still followed a fetch attempt"
        );
        assert_eq!(transport.requests().len(), 1);
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn signed_fetch_failure_reports_fetched_attempted_and_preserves_body() {
        let (_db, store, folder_id) = setup("signed_fetch_fail");
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-fetch-fail",
            Some("existing body"),
            Some("signed"),
            vec![attachment("smime.p7s", "ref-p7s", None)],
        );
        let message = store.get_message(id).unwrap().unwrap();
        let transport = MockTransport::new(vec![MockReply::Err("network down".to_string())]);
        let runner = MockRunner::new(|_, _| Err(Error::Protocol("should not run".to_string())));
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect("signed fetch failure should degrade");
        assert_eq!(outcome.result.status, SmimeStatus::Unverified);
        assert_eq!(outcome.result.body_text.as_deref(), Some("existing body"));
        assert!(outcome.fetched);
        assert_eq!(transport.requests().len(), 1);
        assert!(outcome
            .result
            .error
            .as_deref()
            .unwrap()
            .contains("network down"));
    }

    #[test]
    fn decrypt_message_without_attachment_reports_error() {
        let (_db, store, folder_id) = setup("no_attachment");
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-missing",
            None,
            Some("encrypted"),
            vec![],
        );
        let message = store.get_message(id).unwrap().unwrap();
        let transport = MockTransport::new(vec![]);
        let runner = MockRunner::new(|_, _| Err(Error::Protocol("should not run".to_string())));
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect("outcome");
        assert_eq!(outcome.result.kind, SmimeKind::Encrypted);
        assert!(outcome
            .result
            .error
            .as_deref()
            .unwrap()
            .contains("smime.p7m"));
        assert!(transport.requests().is_empty());
    }

    #[test]
    fn decrypt_message_rejects_non_smime_message() {
        let (_db, store, folder_id) = setup("non_smime");
        let id = insert_message(&store, folder_id, "1:plain", Some("hello"), None, vec![]);
        let message = store.get_message(id).unwrap().unwrap();
        let transport = MockTransport::new(vec![]);
        let runner = MockRunner::new(|_, _| Ok(CommandOutput::success(Vec::new())));
        let err = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect_err("non-smime should error");
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    #[test]
    fn missing_local_file_falls_back_to_fetch() {
        let (db, store, folder_id) = setup("stale_local_path");
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-stale",
            None,
            None,
            vec![attachment("smime.p7m", "ref-p7m", Some(9))],
        );
        // 本地路径指向不存在的文件。
        let missing = db.dir.join("nonexistent").join("smime.p7m");
        mark_attachment_local(&store, id, missing.to_str().unwrap());
        let message = store.get_message(id).unwrap().unwrap();
        assert!(!has_local_smime_attachment(&message));
        let pfx_dir = TempDb::new("stale_pfx");
        let pfx = pfx_dir.dir.join("id.p12");
        fs::write(&pfx, b"p12").unwrap();
        std::env::set_var("EAS_TEST_PFX_PW_STALE", "pw");
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("EAS_TEST_PFX_PW_STALE".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let transport =
            MockTransport::new(vec![MockReply::Ok(fetch_attachment_response(b"stale-p7m"))]);
        let runner = success_runner(b"plain stale".to_vec());
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &config,
            &runner,
        )
        .expect("decrypt fallback");
        std::env::remove_var("EAS_TEST_PFX_PW_STALE");
        assert!(outcome.fetched);
        assert_eq!(outcome.result.body_text.as_deref(), Some("plain stale"));
    }

    #[test]
    fn signed_message_verifies_detached_p7s_and_preserves_body_and_db() {
        let (db, store, folder_id) = setup("signed");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, detached_signed_p7s()).unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed",
            Some("Signed body line1\nline2"),
            None,
            vec![attachment("smime.p7s", "ref-p7s", Some(12))],
        );
        mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let before = message.clone();
        let seen_content: RefCell<Vec<Vec<u8>>> = RefCell::new(Vec::new());
        let seen_ref = &seen_content;
        let runner = MockRunner::new(move |_program, args| {
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            let content = fs::read(arg_value(args, "-content").unwrap()).unwrap();
            seen_ref.borrow_mut().push(content);
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &openssl_verify_config(),
            &runner,
        )
        .expect("verify signed");
        assert!(!outcome.fetched);
        assert_eq!(outcome.result.kind, SmimeKind::Signed);
        assert_eq!(outcome.result.status, SmimeStatus::Verified);
        assert_eq!(
            outcome.result.signer.unwrap().email.as_deref(),
            Some("alice@example.com")
        );
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Signed body line1\nline2")
        );
        assert!(outcome.result.warning.is_some());
        assert!(transport.requests().is_empty());
        // 原样正文作为第一个候选。
        assert_eq!(seen_content.borrow()[0], b"Signed body line1\nline2");
        assert_eq!(store.get_message(id).unwrap().unwrap(), before);
    }

    #[test]
    fn signed_message_with_opaque_p7s_verifies_and_extracts_body() {
        let opaque_content = b"Content-Type: text/plain\r\n\r\nOpaque signed body\r\n";
        let p7s = opaque_signed_p7s(opaque_content);

        let (db, store, folder_id) = setup("signed_opaque");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, &p7s).unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-opaque",
            None,
            Some("signed"),
            vec![attachment("smime.p7s", "ref-p7s", Some(p7s.len() as u32))],
        );
        mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            fs::write(arg_value(args, "-out").unwrap(), opaque_content).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &openssl_verify_config(),
            &runner,
        )
        .expect("verify opaque signed");
        assert!(!outcome.fetched);
        assert_eq!(outcome.result.kind, SmimeKind::Signed);
        assert_eq!(outcome.result.status, SmimeStatus::Verified);
        assert!(outcome.result.body_authoritative);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Opaque signed body\r\n")
        );
        let inner = outcome.result.inner_mime().expect("opaque inner mime");
        assert_eq!(inner.html, None);
        assert_eq!(inner.text.as_deref(), Some("Opaque signed body\r\n"));
        assert!(inner
            .warnings
            .iter()
            .any(|warning| warning.contains("only plain text")));
        assert_eq!(
            outcome.result.signer.unwrap().email.as_deref(),
            Some("alice@example.com")
        );
        assert!(outcome.result.warning.unwrap().contains("not verified"));
        assert!(transport.requests().is_empty());
    }

    #[test]
    fn signed_message_with_opaque_p7s_ignores_conflicting_external_body() {
        let opaque_content = b"Content-Type: text/plain\r\n\r\nEmbedded authoritative body\r\n";
        let p7s = opaque_signed_p7s(opaque_content);
        let (db, store, folder_id) = setup("signed_opaque_body");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, &p7s).unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-opaque-body",
            Some("stale external body"),
            Some("signed"),
            vec![attachment("smime.p7s", "ref-p7s", Some(p7s.len() as u32))],
        );
        mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            assert!(!args.iter().any(|arg| arg == "-content"));
            fs::write(arg_value(args, "-out").unwrap(), opaque_content).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &openssl_verify_config(),
            &runner,
        )
        .expect("verify opaque signed with external body");
        assert_eq!(outcome.result.status, SmimeStatus::Verified);
        assert!(outcome.result.body_authoritative);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Embedded authoritative body\r\n")
        );
    }

    #[test]
    fn opaque_signed_empty_or_attachment_only_content_is_authoritative_without_body() {
        let multipart_attachment_only = b"Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"a.bin\"\r\n\r\nYWJj\r\n--b--\r\n";
        let cases: [(&str, &str, &[u8]); 2] = [
            ("signed_opaque_empty", "1:signed-opaque-empty", b""),
            (
                "signed_opaque_attachment_only",
                "1:signed-opaque-att",
                multipart_attachment_only,
            ),
        ];
        for (name, server_id, opaque_content) in cases {
            let p7s = opaque_signed_p7s(opaque_content);
            let (db, store, folder_id) = setup(name);
            let p7s_path = db.dir.join("smime.p7s");
            fs::write(&p7s_path, &p7s).unwrap();
            let id = insert_message(
                &store,
                folder_id,
                server_id,
                Some("stale external body"),
                Some("signed"),
                vec![attachment("smime.p7s", "ref-p7s", Some(p7s.len() as u32))],
            );
            mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
            let message = store.get_message(id).unwrap().unwrap();
            let runner = MockRunner::new(move |_program, args| {
                if args.first().map(String::as_str) == Some("pkcs7") {
                    return Ok(CommandOutput::success(
                        b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n"
                            .to_vec(),
                    ));
                }
                fs::write(arg_value(args, "-out").unwrap(), opaque_content).unwrap();
                Ok(CommandOutput::success(Vec::new()))
            });
            let transport = MockTransport::new(vec![]);
            let outcome = decrypt_message(
                &store,
                &identity_for_message(&store, id),
                &transport,
                &message,
                &openssl_verify_config(),
                &runner,
            )
            .expect("verify opaque signed");
            assert_eq!(outcome.result.status, SmimeStatus::Verified, "case={name}");
            assert!(outcome.result.body_authoritative, "case={name}");
            assert_eq!(outcome.result.body_text, None, "case={name}");
        }
    }

    #[test]
    fn signed_message_without_body_is_unverified_not_valid() {
        let (db, store, folder_id) = setup("signed_no_body");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, detached_signed_p7s()).unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-nobody",
            None,
            Some("signed"),
            vec![attachment("smime.p7s", "ref-p7s", Some(12))],
        );
        mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let runner = MockRunner::new(|_program, args| {
            assert_eq!(args.first().map(String::as_str), Some("pkcs7"));
            Ok(CommandOutput::success(
                b"subject=CN=Alice\nissuer=CN=CA\n".to_vec(),
            ))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &openssl_verify_config(),
            &runner,
        )
        .expect("verify signed");
        assert_eq!(outcome.result.status, SmimeStatus::Unverified);
        assert!(outcome.result.status != SmimeStatus::Verified);
        assert!(outcome
            .result
            .warning
            .as_deref()
            .unwrap()
            .contains("not available"));
        assert!(outcome.result.signer.is_some());
        assert_eq!(outcome.result.body_text, None);
        assert!(!outcome.result.body_authoritative);
        // 顶层 detached 签名不经过内层 MIME 正文路径。
        assert!(outcome.result.inner_mime().is_none());
    }

    #[test]
    fn signed_message_with_failing_signature_reports_failure_with_body() {
        let (db, store, folder_id) = setup("signed_bad");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, detached_signed_p7s()).unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-bad",
            Some("tampered body"),
            Some("signed"),
            vec![attachment("smime.p7s", "ref-p7s", Some(12))],
        );
        mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=CA\n".to_vec(),
                ));
            }
            Ok(CommandOutput::failure(1, b"content verify error".to_vec()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect("verify signed");
        assert_eq!(outcome.result.status, SmimeStatus::VerificationFailed);
        assert_eq!(outcome.result.body_text.as_deref(), Some("tampered body"));
        assert!(outcome.result.error.is_some());
    }

    #[test]
    fn encrypted_with_inner_signed_data_reports_decrypted_and_verified() {
        let (db, store, folder_id) = setup("enc_signed");
        let p7m_path = db.dir.join("smime.p7m");
        fs::write(&p7m_path, b"p7m").unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-signed",
            None,
            None,
            vec![attachment("smime.p7m", "ref-p7m", Some(3))],
        );
        mark_attachment_local(&store, id, &p7m_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let pfx_dir = TempDb::new("enc_signed_pfx");
        let pfx = pfx_dir.dir.join("id.p12");
        fs::write(&pfx, b"p12").unwrap();
        std::env::set_var("EAS_TEST_PFX_PW_ENC_SIGNED", "pw");
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("EAS_TEST_PFX_PW_ENC_SIGNED".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs12") {
                fs::write(arg_value(args, "-out").unwrap(), b"PEM").unwrap();
                return Ok(CommandOutput::success(Vec::new()));
            }
            if args.get(1).map(String::as_str) == Some("-decrypt") {
                fs::write(arg_value(args, "-out").unwrap(), detached_signed_p7s()).unwrap();
                return Ok(CommandOutput::success(Vec::new()));
            }
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            fs::write(
                arg_value(args, "-out").unwrap(),
                b"Content-Type: text/plain\r\n\r\nInner verified body\r\n",
            )
            .unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &config,
            &runner,
        )
        .expect("decrypt signed inner");
        std::env::remove_var("EAS_TEST_PFX_PW_ENC_SIGNED");
        assert_eq!(outcome.result.kind, SmimeKind::Encrypted);
        assert_eq!(outcome.result.status, SmimeStatus::DecryptedAndVerified);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Inner verified body\r\n")
        );
        assert!(outcome.result.warning.unwrap().contains("not verified"));
        assert_eq!(
            outcome.result.signer.unwrap().email.as_deref(),
            Some("alice@example.com")
        );
    }

    #[test]
    fn encrypted_with_inner_signed_data_emits_single_chain_warning() {
        let (db, store, folder_id) = setup("enc_signed_warning_once");
        let p7m_path = db.dir.join("smime.p7m");
        fs::write(&p7m_path, b"p7m").unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-signed-warning",
            None,
            None,
            vec![attachment("smime.p7m", "ref-p7m", Some(3))],
        );
        mark_attachment_local(&store, id, &p7m_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let pfx_dir = TempDb::new("enc_signed_warning_pfx");
        let pfx = pfx_dir.dir.join("id.p12");
        fs::write(&pfx, b"p12").unwrap();
        std::env::set_var("EAS_TEST_PFX_PW_ENC_SIGNED_WARNING", "pw");
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("EAS_TEST_PFX_PW_ENC_SIGNED_WARNING".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs12") {
                fs::write(arg_value(args, "-out").unwrap(), b"PEM").unwrap();
                return Ok(CommandOutput::success(Vec::new()));
            }
            if args.get(1).map(String::as_str) == Some("-decrypt") {
                fs::write(arg_value(args, "-out").unwrap(), detached_signed_p7s()).unwrap();
                return Ok(CommandOutput::success(Vec::new()));
            }
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            fs::write(
                arg_value(args, "-out").unwrap(),
                b"Content-Type: text/plain\r\n\r\nInner verified body\r\n",
            )
            .unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &config,
            &runner,
        )
        .expect("decrypt signed inner");
        std::env::remove_var("EAS_TEST_PFX_PW_ENC_SIGNED_WARNING");
        assert_eq!(outcome.result.kind, SmimeKind::Encrypted);
        assert_eq!(outcome.result.status, SmimeStatus::DecryptedAndVerified);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Inner verified body\r\n")
        );
        let warning = outcome.result.warning.expect("chain warning");
        assert_eq!(
            warning,
            "certificate chain was not verified (no [smime] ca_file configured)"
        );
        assert_eq!(
            warning
                .matches("certificate chain was not verified")
                .count(),
            1
        );
        assert!(!warning.contains("; "));
    }

    #[test]
    fn encrypted_inner_opaque_signed_body_is_authoritative_and_ignores_stale_body() {
        let multipart_attachment_only = b"Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"a.bin\"\r\n\r\nYWJj\r\n--b--\r\n";
        let cases: [(&str, &str, &[u8], Option<&str>); 3] = [
            (
                "enc_inner_opaque_conflict",
                "1:enc-inner-opaque-conflict",
                b"Content-Type: text/plain\r\n\r\nEmbedded verified body\r\n",
                Some("Embedded verified body\r\n"),
            ),
            (
                "enc_inner_opaque_empty",
                "1:enc-inner-opaque-empty",
                b"",
                None,
            ),
            (
                "enc_inner_opaque_attachment",
                "1:enc-inner-opaque-attachment",
                multipart_attachment_only,
                None,
            ),
        ];
        for (name, server_id, opaque_content, expected_body) in cases {
            let (db, store, folder_id) = setup(name);
            let p7m_path = db.dir.join("smime.p7m");
            fs::write(&p7m_path, b"p7m").unwrap();
            let id = insert_message(
                &store,
                folder_id,
                server_id,
                Some("stale external body"),
                Some("encrypted"),
                vec![attachment("smime.p7m", "ref-p7m", Some(3))],
            );
            mark_attachment_local(&store, id, &p7m_path.to_string_lossy());
            let message = store.get_message(id).unwrap().unwrap();
            let identity = identity_for_message(&store, id);
            let pfx = db.dir.join("id.p12");
            fs::write(&pfx, b"p12").unwrap();
            let env_name = format!("EAS_TEST_PFX_PW_{}", name.to_ascii_uppercase());
            std::env::set_var(&env_name, "pw");
            let config = SmimeConfig {
                pfx_path: Some(pfx),
                pfx_password_env: Some(env_name.clone()),
                ca_file: None,
                default_mode: None,

                cert_thumbprint: None,
            };
            let opaque_p7s = opaque_signed_p7s(opaque_content);
            let runner = MockRunner::new(move |_program, args| {
                if args.first().map(String::as_str) == Some("pkcs12") {
                    fs::write(arg_value(args, "-out").unwrap(), b"PEM").unwrap();
                    return Ok(CommandOutput::success(Vec::new()));
                }
                if args.get(1).map(String::as_str) == Some("-decrypt") {
                    fs::write(arg_value(args, "-out").unwrap(), &opaque_p7s).unwrap();
                    return Ok(CommandOutput::success(Vec::new()));
                }
                if args.first().map(String::as_str) == Some("pkcs7") {
                    return Ok(CommandOutput::success(
                        b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n"
                            .to_vec(),
                    ));
                }
                fs::write(arg_value(args, "-out").unwrap(), opaque_content).unwrap();
                Ok(CommandOutput::success(Vec::new()))
            });
            let transport = MockTransport::new(vec![]);
            let outcome =
                decrypt_message(&store, &identity, &transport, &message, &config, &runner)
                    .expect("decrypt inner opaque");
            std::env::remove_var(&env_name);
            assert_eq!(
                outcome.result.status,
                SmimeStatus::DecryptedAndVerified,
                "case={name}"
            );
            assert!(outcome.result.body_authoritative, "case={name}");
            assert_eq!(
                outcome.result.body_text.as_deref(),
                expected_body,
                "case={name}"
            );
            assert!(
                !outcome
                    .result
                    .body_text
                    .as_deref()
                    .unwrap_or("")
                    .contains("stale"),
                "case={name}"
            );
        }
    }

    #[test]
    fn decrypt_message_returns_identity_error_when_message_deleted_during_fetch() {
        let (_db, store, folder_id) = setup("fetch_identity_deleted");
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-during-fetch",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "ref-p7m", Some(4))],
        );
        let message = store.get_message(id).unwrap().unwrap();
        let identity = identity_for_message(&store, id);
        let transport = MutatingTransport {
            store: &store,
            reply: fetch_attachment_response(b"new-p7m"),
            after_post: Box::new(move |store: &Store| {
                store
                    .apply_sync_page(
                        folder_id,
                        None,
                        &[],
                        &[],
                        &["1:enc-during-fetch".to_string()],
                        "2026-12-20T10:01:00.000Z",
                    )
                    .unwrap();
            }),
            posts: RefCell::new(0),
        };
        let runner = MockRunner::new(|_, _| -> Result<CommandOutput> {
            panic!("decrypt runner must not run after identity change")
        });
        let err = decrypt_message(
            &store,
            &identity,
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect_err("deleted message must return identity error");
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("changed locally"), "{text}");
        assert!(text.contains("sync"), "{text}");
        assert_eq!(*transport.posts.borrow(), 1);
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn decrypt_message_returns_identity_error_when_id_reused_during_fetch() {
        // 另一账号复用被删除消息的 SQLite 行 id。
        let (_db, store, folder_id) = setup("fetch_identity_reused_other");
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-reuse",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "ref-old-p7m", Some(4))],
        );
        let message = store.get_message(id).unwrap().unwrap();
        let identity = identity_for_message(&store, id);
        let other_folder = setup_second_account(&store);
        let transport = MutatingTransport {
            store: &store,
            reply: fetch_attachment_response(b"new-p7m"),
            after_post: Box::new(move |store: &Store| {
                store
                    .apply_sync_page(
                        folder_id,
                        None,
                        &[],
                        &[],
                        &["1:enc-reuse".to_string()],
                        "2026-12-20T10:01:00.000Z",
                    )
                    .unwrap();
                let reused = store
                    .upsert_message(
                        other_folder,
                        &NewMessage {
                            server_id: "1:enc-reuse".to_string(),
                            subject: Some("Sensitive replacement".to_string()),
                            body_text: Some("NEW SECRET BODY".to_string()),
                            body_state: "full".to_string(),
                            has_attachments: true,
                            smime: Some("encrypted".to_string()),
                            attachments: vec![attachment("smime.p7m", "ref-new-p7m", Some(4))],
                            ..NewMessage::default()
                        },
                    )
                    .unwrap();
                assert_eq!(reused, id, "SQLite should reuse the deleted message id");
            }),
            posts: RefCell::new(0),
        };
        let runner = MockRunner::new(|_, _| -> Result<CommandOutput> {
            panic!("decrypt runner must not run after identity change")
        });
        let err = decrypt_message(
            &store,
            &identity,
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect_err("reused message id must return identity error");
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        let text = err.to_string();
        assert!(!text.contains("NEW SECRET BODY"), "{text}");
        assert!(!text.contains("Sensitive replacement"), "{text}");
        assert_eq!(*transport.posts.borrow(), 1);
        assert!(runner.calls().is_empty());

        // 同一账号内删除后以不同 server_id 复用行 id。
        let (_db2, store2, folder_id2) = setup("fetch_identity_reused_same");
        let id2 = insert_message(
            &store2,
            folder_id2,
            "1:enc-reuse-same",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "ref-old-same", Some(4))],
        );
        let message2 = store2.get_message(id2).unwrap().unwrap();
        let identity2 = identity_for_message(&store2, id2);
        let transport2 = MutatingTransport {
            store: &store2,
            reply: fetch_attachment_response(b"new-p7m"),
            after_post: Box::new(move |store: &Store| {
                store
                    .apply_sync_page(
                        folder_id2,
                        None,
                        &[],
                        &[],
                        &["1:enc-reuse-same".to_string()],
                        "2026-12-20T10:01:00.000Z",
                    )
                    .unwrap();
                let reused = store
                    .upsert_message(
                        folder_id2,
                        &NewMessage {
                            server_id: "1:enc-reuse-other".to_string(),
                            subject: Some("Sensitive replacement same".to_string()),
                            body_text: Some("SAME ACCOUNT NEW SECRET".to_string()),
                            body_state: "full".to_string(),
                            has_attachments: true,
                            smime: Some("encrypted".to_string()),
                            attachments: vec![attachment("smime.p7m", "ref-new-same", Some(4))],
                            ..NewMessage::default()
                        },
                    )
                    .unwrap();
                assert_eq!(reused, id2, "SQLite should reuse the deleted message id");
            }),
            posts: RefCell::new(0),
        };
        let runner2 = MockRunner::new(|_, _| -> Result<CommandOutput> {
            panic!("decrypt runner must not run after identity change")
        });
        let err2 = decrypt_message(
            &store2,
            &identity2,
            &transport2,
            &message2,
            &SmimeConfig::default(),
            &runner2,
        )
        .expect_err("reused same-account message id must return identity error");
        assert!(matches!(err2, Error::Config(_)), "{err2:?}");
        assert!(!err2.to_string().contains("SAME ACCOUNT NEW SECRET"));
        assert_eq!(*transport2.posts.borrow(), 1);
        assert!(runner2.calls().is_empty());
    }

    #[test]
    fn decrypt_message_returns_identity_error_for_stale_local_attachment_message() {
        let (db, store, folder_id) = setup("local_identity_deleted");
        let p7m_path = db.dir.join("smime.p7m");
        fs::write(&p7m_path, b"fake-p7m-der").unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-local-stale",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "ref-p7m", Some(11))],
        );
        mark_attachment_local(&store, id, &p7m_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let identity = identity_for_message(&store, id);
        store
            .apply_sync_page(
                folder_id,
                None,
                &[],
                &[],
                &["1:enc-local-stale".to_string()],
                "2026-12-20T10:01:00.000Z",
            )
            .unwrap();
        let transport = MockTransport::new(vec![]);
        let runner = MockRunner::new(|_, _| -> Result<CommandOutput> {
            panic!("decrypt runner must not run for stale local attachment")
        });
        let err = decrypt_message(
            &store,
            &identity,
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect_err("stale local message must return identity error");
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(err.to_string().contains("changed locally"), "{err}");
        assert!(transport.requests().is_empty());
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn decrypt_message_preserves_inner_mime_html_cid_and_attachment() {
        let (db, store, folder_id) = setup("decrypt_inner_html");
        let p7m_path = db.dir.join("smime.p7m");
        fs::write(&p7m_path, b"fake-p7m-der").unwrap();
        let plain = b"Content-Type: multipart/mixed; boundary=\"mix\"\r\n\r\n\
--mix\r\n\
Content-Type: multipart/related; boundary=\"rel\"\r\n\r\n\
--rel\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Inner HTML <img src=\"cid:pic@example.com\"></p>\r\n\
--rel\r\n\
Content-Type: image/png; name=\"pic.png\"\r\n\
Content-ID: <pic@example.com>\r\n\
Content-Disposition: inline; filename=\"pic.png\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
iVBORw0KGgo=\r\n\
--rel--\r\n\
--mix\r\n\
Content-Type: application/pdf; name=\"doc.pdf\"\r\n\
Content-Disposition: attachment; filename=\"doc.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
JVBERi0=\r\n\
--mix--\r\n"
            .to_vec();
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-inner-html",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "ref-p7m", Some(11))],
        );
        mark_attachment_local(&store, id, &p7m_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let before = message.clone();

        let pfx = db.dir.join("id.p12");
        fs::write(&pfx, b"p12").unwrap();
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("EAS_TEST_PFX_PW_SERVICE_INNER".to_string()),
            ca_file: None,
            default_mode: None,
            cert_thumbprint: None,
        };
        std::env::set_var("EAS_TEST_PFX_PW_SERVICE_INNER", "pw");
        let runner = success_runner(plain);
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &config,
            &runner,
        )
        .expect("decrypt");
        std::env::remove_var("EAS_TEST_PFX_PW_SERVICE_INNER");

        assert_eq!(outcome.result.status, SmimeStatus::Decrypted);
        assert!(outcome.result.body_authoritative);
        let inner = outcome.result.inner_mime().expect("inner mime");
        assert_eq!(
            inner.html.as_deref(),
            Some("<p>Inner HTML <img src=\"cid:pic@example.com\"></p>")
        );
        assert_eq!(inner.text, None);
        assert_eq!(inner.inline_parts.len(), 1);
        assert_eq!(
            inner.inline_parts[0].content_id.as_deref(),
            Some("pic@example.com")
        );
        assert_eq!(inner.inline_parts[0].mime, "image/png");
        assert_eq!(
            inner.inline_parts[0].data,
            vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]
        );
        assert_eq!(inner.attachments.len(), 1);
        assert_eq!(inner.attachments[0].filename.as_deref(), Some("doc.pdf"));
        assert_eq!(inner.attachments[0].data, b"%PDF-");
        assert!(outcome.result.warning.is_none());
        assert!(outcome.result.error.is_none());
        // 解密明文不写回 DB。
        let after = store.get_message(id).unwrap().unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn signed_opaque_p7s_preserves_inner_html_cid_and_attachment() {
        let opaque_content = b"Content-Type: multipart/mixed; boundary=\"mix\"\r\n\r\n\
--mix\r\n\
Content-Type: multipart/related; boundary=\"rel\"\r\n\r\n\
--rel\r\n\
Content-Type: text/html; charset=utf-8\r\n\r\n\
<p>Opaque HTML <img src=\"cid:o@example.com\"></p>\r\n\
--rel\r\n\
Content-Type: image/gif\r\n\
Content-ID: <o@example.com>\r\n\
Content-Transfer-Encoding: base64\r\n\r\n\
R0lGODlh\r\n\
--rel--\r\n\
--mix\r\n\
Content-Type: text/plain; name=\"notes.txt\"\r\n\
Content-Disposition: attachment; filename=\"notes.txt\"\r\n\r\n\
notes body\r\n\
--mix--\r\n";
        let p7s = opaque_signed_p7s(opaque_content);
        let (db, store, folder_id) = setup("signed_opaque_inner");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, &p7s).unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-opaque-inner",
            Some("stale external body"),
            Some("signed"),
            vec![attachment("smime.p7s", "ref-p7s", Some(p7s.len() as u32))],
        );
        mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            fs::write(arg_value(args, "-out").unwrap(), opaque_content).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &openssl_verify_config(),
            &runner,
        )
        .expect("verify opaque signed");
        assert_eq!(outcome.result.status, SmimeStatus::Verified);
        assert!(outcome.result.body_authoritative);
        let inner = outcome.result.inner_mime().expect("inner mime");
        assert_eq!(
            inner.html.as_deref(),
            Some("<p>Opaque HTML <img src=\"cid:o@example.com\"></p>")
        );
        assert_eq!(inner.text, None);
        assert_eq!(inner.inline_parts.len(), 1);
        assert_eq!(
            inner.inline_parts[0].content_id.as_deref(),
            Some("o@example.com")
        );
        assert_eq!(inner.inline_parts[0].mime, "image/gif");
        assert_eq!(inner.inline_parts[0].data, b"GIF89a");
        assert_eq!(inner.attachments.len(), 1);
        assert_eq!(inner.attachments[0].filename.as_deref(), Some("notes.txt"));
        assert_eq!(inner.attachments[0].mime, "text/plain");
        assert_eq!(inner.attachments[0].data, b"notes body");
        assert!(outcome
            .result
            .warning
            .as_deref()
            .unwrap_or_default()
            .contains("not verified"));
        assert!(transport.requests().is_empty());
    }

    #[test]
    fn signed_mime_wrapped_opaque_p7s_uses_authoritative_inner() {
        let opaque_content = b"Content-Type: text/html; charset=utf-8\r\n\r\n<p>Wrapped</p>\r\n";
        let der = opaque_signed_p7s(opaque_content);
        let wrapped = {
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(&der);
            format!(
                "Content-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n"
            )
        };
        let (db, store, folder_id) = setup("signed_wrapped_opaque");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, wrapped.as_bytes()).unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-wrapped-opaque",
            Some("stale external body"),
            Some("signed"),
            vec![attachment(
                "smime.p7s",
                "ref-p7s",
                Some(wrapped.len() as u32),
            )],
        );
        mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=CA\n".to_vec(),
                ));
            }
            fs::write(arg_value(args, "-out").unwrap(), opaque_content).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &openssl_verify_config(),
            &runner,
        )
        .expect("verify wrapped opaque");
        assert_eq!(outcome.result.status, SmimeStatus::Verified);
        assert!(outcome.result.body_authoritative);
        assert!(outcome
            .result
            .body_text
            .as_deref()
            .unwrap_or_default()
            .contains("Wrapped"));
        let inner = outcome.result.inner_mime().expect("inner mime");
        assert!(inner
            .html
            .as_deref()
            .unwrap_or_default()
            .contains("<p>Wrapped</p>"));
    }

    #[test]
    fn signed_mime_wrapped_opaque_p7s_conflicting_smime_type_uses_der_oid() {
        let opaque_content =
            b"Content-Type: text/html; charset=utf-8\r\n\r\n<p>Authoritative OID</p>\r\n";
        let der = opaque_signed_p7s(opaque_content);
        let wrapped = {
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(&der);
            format!(
                "Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n"
            )
        };
        let (db, store, folder_id) = setup("signed_wrapped_conflicting_smime_type");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, wrapped.as_bytes()).unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-wrapped-conflicting",
            Some("stale external body"),
            Some("signed"),
            vec![attachment(
                "smime.p7s",
                "ref-p7s",
                Some(wrapped.len() as u32),
            )],
        );
        mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=CA\n".to_vec(),
                ));
            }
            assert!(
                !args.iter().any(|arg| arg == "-content"),
                "must use opaque verification, args={args:?}"
            );
            assert!(args.iter().any(|arg| arg == "-verify"), "args={args:?}");
            fs::write(arg_value(args, "-out").unwrap(), opaque_content).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &openssl_verify_config(),
            &runner,
        )
        .expect("verify wrapped conflicting opaque");
        assert_eq!(outcome.result.status, SmimeStatus::Verified);
        assert!(outcome.result.body_authoritative);
        assert_eq!(
            outcome.result.body_text.as_deref().map(str::trim),
            Some("Authoritative OID")
        );
        let inner = outcome.result.inner_mime().expect("inner mime");
        assert_eq!(
            inner.html.as_deref().map(str::trim),
            Some("<p>Authoritative OID</p>")
        );
    }

    #[test]
    fn signed_attachment_over_budget_is_authoritative_and_makes_zero_verify_calls() {
        let opaque_content = b"Content-Type: text/plain\r\n\r\nMust not extract\r\n";
        let der = opaque_signed_p7s(opaque_content);
        let wrapped = {
            use base64::Engine;
            let encoded = base64::engine::general_purpose::STANDARD.encode(&der);
            format!(
                "Content-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n"
            )
            .into_bytes()
        };
        let cases: [(&str, Vec<u8>); 2] = [("raw-der", der), ("mime-wrapped", wrapped)];
        for (name, payload) in cases {
            let (db, store, folder_id) = setup(&format!("signed_over_budget_{name}"));
            let p7s_path = db.dir.join("smime.p7s");
            fs::write(&p7s_path, &payload).unwrap();
            let id = insert_message(
                &store,
                folder_id,
                "1:signed-over-budget",
                Some("stale outer body"),
                Some("signed"),
                vec![attachment(
                    "smime.p7s",
                    "ref-p7s",
                    Some(payload.len() as u32),
                )],
            );
            mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
            let message = store.get_message(id).unwrap().unwrap();
            let runner = MockRunner::new(|_program, _args| {
                Err(Error::Protocol(
                    "verify/decrypt must not run for over-budget payload".to_string(),
                ))
            });
            let transport = MockTransport::new(vec![]);
            let outcome = handle_signed_with_limit(
                &store,
                &identity_for_message(&store, id),
                &transport,
                &message,
                &openssl_verify_config(),
                &runner,
                8,
            )
            .expect("handle over-budget signed attachment");
            assert!(
                runner.calls().is_empty(),
                "case={name} calls={:?}",
                runner.calls()
            );
            assert!(transport.requests().is_empty(), "case={name}");
            assert!(!outcome.fetched, "case={name}");
            assert_eq!(
                outcome.result.status,
                SmimeStatus::Unverified,
                "case={name}"
            );
            assert!(outcome.result.body_authoritative, "case={name}");
            assert!(outcome.result.body_text.is_none(), "case={name}");
            assert!(outcome.result.inner.is_some(), "case={name}");
            let error = outcome.result.error.expect("error");
            assert!(error.contains("size limit"), "case={name} error={error}");
        }
    }

    #[test]
    fn signed_message_with_mime_wrapped_detached_p7s_verifies_decoded_der_and_keeps_body() {
        let der = detached_signed_p7s();
        let payload = mime_wrapped_pkcs7("signed-data", &der);
        let (db, store, folder_id) = setup("signed_mime_wrapped_detached");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, &payload).unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-mime-detached",
            Some("Cached detached body"),
            Some("signed"),
            vec![attachment(
                "smime.p7s",
                "ref-p7s",
                Some(payload.len() as u32),
            )],
        );
        mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
        let message = store.get_message(id).unwrap().unwrap();
        let seen_sig: RefCell<Vec<Vec<u8>>> = RefCell::new(Vec::new());
        let seen_content: RefCell<Vec<Vec<u8>>> = RefCell::new(Vec::new());
        let seen_sig_ref = &seen_sig;
        let seen_content_ref = &seen_content;
        let runner = MockRunner::new(move |_program, args| {
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            assert_eq!(
                args.first().map(String::as_str),
                Some("cms"),
                "args={args:?}"
            );
            assert!(args.iter().any(|arg| arg == "-verify"), "args={args:?}");
            let sig = fs::read(arg_value(args, "-in").unwrap()).unwrap();
            let content = fs::read(arg_value(args, "-content").unwrap()).unwrap();
            seen_sig_ref.borrow_mut().push(sig);
            seen_content_ref.borrow_mut().push(content);
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &identity_for_message(&store, id),
            &transport,
            &message,
            &openssl_verify_config(),
            &runner,
        )
        .expect("verify MIME wrapped detached p7s");
        assert!(!outcome.fetched);
        assert_eq!(outcome.result.status, SmimeStatus::Verified);
        assert!(!outcome.result.body_authoritative);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Cached detached body")
        );
        assert!(runner.calls().iter().any(|args| {
            args.first().map(String::as_str) == Some("cms")
                && args.iter().any(|arg| arg == "-verify")
        }));
        assert_eq!(
            seen_sig.borrow().first().map(Vec::as_slice),
            Some(der.as_slice()),
            "openssl must receive decoded DER, not raw MIME bytes"
        );
        assert_eq!(
            seen_content.borrow().first().map(Vec::as_slice),
            Some(&b"Cached detached body"[..])
        );
        assert!(transport.requests().is_empty());
    }

    #[test]
    fn invalid_signed_attachments_fail_closed_without_verify_or_outer_body() {
        let old_minimal = vec![
            0x30u8, 0x10, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02, 0xa0,
            0x03, 0x02, 0x01, 0x00,
        ];
        let data_oid = vec![
            0x30u8, 0x0b, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01,
        ];
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("malformed-der", b"\x30\x82\x01\x00fake-p7s-der".to_vec()),
            ("older-minimal-signed-data", old_minimal),
            ("empty", Vec::new()),
            (
                "forged-mime-signed-data-garbage",
                mime_wrapped_pkcs7("signed-data", b"not a CMS payload"),
            ),
            (
                "forged-mime-signed-data-data-oid",
                mime_wrapped_pkcs7("signed-data", &data_oid),
            ),
        ];
        for (name, payload) in cases {
            let (db, store, folder_id) = setup(&format!("signed_invalid_{name}"));
            let p7s_path = db.dir.join("smime.p7s");
            fs::write(&p7s_path, &payload).unwrap();
            let id = insert_message(
                &store,
                folder_id,
                "1:signed-invalid",
                Some("Cached outer body"),
                Some("signed"),
                vec![attachment(
                    "smime.p7s",
                    "ref-p7s",
                    Some(payload.len() as u32),
                )],
            );
            mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
            let message = store.get_message(id).unwrap().unwrap();
            let runner = MockRunner::new(|_program, _args| {
                panic!("verify/decrypt must not run for invalid signed payload")
            });
            let transport = MockTransport::new(vec![]);
            let outcome = decrypt_message(
                &store,
                &identity_for_message(&store, id),
                &transport,
                &message,
                &openssl_verify_config(),
                &runner,
            )
            .expect("fail-closed invalid signed attachment");
            assert!(runner.calls().is_empty(), "case={name}");
            assert!(transport.requests().is_empty(), "case={name}");
            assert!(!outcome.fetched, "case={name}");
            assert_eq!(
                outcome.result.status,
                SmimeStatus::Unverified,
                "case={name}"
            );
            assert!(outcome.result.body_authoritative, "case={name}");
            assert!(outcome.result.body_text.is_none(), "case={name}");
            assert!(outcome.result.inner.is_some(), "case={name}");
            assert!(outcome.result.warning.is_none(), "case={name}");
            let error = outcome.result.error.expect("error");
            assert!(
                error.contains("invalid S/MIME signed attachment structure"),
                "case={name} error={error}"
            );
        }
    }

    #[test]
    fn signed_attachment_with_enveloped_payload_is_authoritative_and_makes_zero_calls() {
        let enveloped = enveloped_p7s();
        let cases: [(&str, Vec<u8>); 3] = [
            ("raw-der", enveloped.clone()),
            (
                "mime-wrapped-enveloped-data",
                mime_wrapped_pkcs7("enveloped-data", &enveloped),
            ),
            (
                "mime-wrapped-conflicting-signed-data",
                mime_wrapped_pkcs7("signed-data", &enveloped),
            ),
        ];
        for (name, payload) in cases {
            let (db, store, folder_id) = setup(&format!("signed_enveloped_{name}"));
            let p7s_path = db.dir.join("smime.p7s");
            fs::write(&p7s_path, &payload).unwrap();
            let id = insert_message(
                &store,
                folder_id,
                "1:signed-enveloped",
                Some("Cached outer enveloped body"),
                Some("signed"),
                vec![attachment(
                    "smime.p7s",
                    "ref-p7s",
                    Some(payload.len() as u32),
                )],
            );
            mark_attachment_local(&store, id, &p7s_path.to_string_lossy());
            let message = store.get_message(id).unwrap().unwrap();
            let runner = MockRunner::new(|_program, _args| {
                Err(Error::Protocol(
                    "verify/decrypt must not run for enveloped payload".to_string(),
                ))
            });
            let transport = MockTransport::new(vec![]);
            let outcome = decrypt_message(
                &store,
                &identity_for_message(&store, id),
                &transport,
                &message,
                &openssl_verify_config(),
                &runner,
            )
            .expect("handle signed attachment containing enveloped data");
            assert!(
                runner.calls().is_empty(),
                "case={name} calls={:?}",
                runner.calls()
            );
            assert!(transport.requests().is_empty(), "case={name}");
            assert!(!outcome.fetched, "case={name}");
            assert_eq!(
                outcome.result.status,
                SmimeStatus::Unverified,
                "case={name}"
            );
            assert!(outcome.result.body_authoritative, "case={name}");
            assert!(outcome.result.body_text.is_none(), "case={name}");
            assert!(outcome.result.inner.is_some(), "case={name}");
            let error = outcome.result.error.expect("error");
            assert!(
                error.contains("enveloped-data"),
                "case={name} error={error}"
            );
        }
    }
}
