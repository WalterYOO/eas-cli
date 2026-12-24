//! 发信编排（DESIGN.md §4.3 SendMail / §6 CLI / §7 MIME）。
//!
//! - [`build_outgoing`]：读取附件文件（`fs::read`；失败时错误信息包含路径）→ 构造
//!   [`OutgoingMail`] → [`crate::mime::build_mail`]；不触碰网络与凭据；
//! - [`dry_run`]：`--dry-run` 路径，只构造 MIME，不调用 transport；
//! - [`send_message`]：构造 MIME 后经 [`RawMailTransport`] 发送（`SendMail` 不自动重试）。

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, Utc};

use crate::config::SmimeConfig;
use crate::eas::send::send_raw_mail;
use crate::eas::transport::{CommandTransport, RawMailTransport};
use crate::error::{Error, Result};
use crate::mime::{self, MimeAttachment, OutgoingMail};
use crate::service::certs::{self, CertLookupOutcome, CertSourcePreference};
use crate::smime::{self, CommandRunner, SignMode};
use crate::store::Store;

/// 发信输入参数（`from` 来自账号配置；附件为本地文件路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendParams {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub html: bool,
    pub attachments: Vec<PathBuf>,
    /// 回复线程头 `In-Reply-To`（canonical `<...>`）；`None` 不写。
    pub in_reply_to: Option<String>,
    /// 回复线程头 `References` 的 token 列表（canonical `<...>`）；空则不写。
    pub references: Vec<String>,
}

/// 已构造好的待发邮件：解析后的 [`OutgoingMail`] 与 raw MIME 字节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedMail {
    pub mail: OutgoingMail,
    pub raw_mime: Vec<u8>,
}

/// 只复制地址/主题/正文（不含附件）用于 Bcc 脱敏与收件人计算。
#[cfg(test)]
fn outgoing_mail_from_params(params: &SendParams) -> OutgoingMail {
    OutgoingMail {
        from: params.from.clone(),
        to: params.to.clone(),
        cc: params.cc.clone(),
        bcc: params.bcc.clone(),
        subject: params.subject.clone(),
        body: params.body.clone(),
        html: params.html,
        attachments: Vec::new(),
        in_reply_to: params.in_reply_to.clone(),
        references: params.references.clone(),
    }
}

/// 读取附件并构造 `OutgoingMail`（不联网、不需要凭据）。
fn build_outgoing_mail(params: &SendParams) -> Result<OutgoingMail> {
    let mut attachments = Vec::with_capacity(params.attachments.len());
    for path in &params.attachments {
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                Error::InvalidInput(format!(
                    "attachment path has no valid UTF-8 file name: {}",
                    path.display()
                ))
            })?
            .to_string();
        let data = fs::read(path).map_err(|err| {
            Error::InvalidInput(format!(
                "failed to read attachment {}: {err}",
                path.display()
            ))
        })?;
        attachments.push(MimeAttachment {
            file_name,
            content_type: None,
            data,
            is_inline: false,
            content_id: None,
        });
    }

    Ok(OutgoingMail {
        from: params.from.clone(),
        to: params.to.clone(),
        cc: params.cc.clone(),
        bcc: params.bcc.clone(),
        subject: params.subject.clone(),
        body: params.body.clone(),
        html: params.html,
        attachments,
        in_reply_to: params.in_reply_to.clone(),
        references: params.references.clone(),
    })
}

/// 读取附件并构造 raw MIME（不联网、不需要凭据）。
pub fn build_outgoing(params: &SendParams) -> Result<PreparedMail> {
    let mail = build_outgoing_mail(params)?;
    let raw_mime = mime::build_mail(&mail)?;
    Ok(PreparedMail { mail, raw_mime })
}

/// `--dry-run`：只构造 MIME，不调用任何 transport。
pub fn dry_run(params: &SendParams) -> Result<PreparedMail> {
    build_outgoing(params)
}

/// 发送原始 EML（`send --eml`）：原样经 [`RawMailTransport`] 单次发出，不重试。
///
/// 网络错误/超时映射为 [`Error::Network`]（退出码 4），并提示未自动重试、服务器可能已受理。
pub fn send_raw_eml(
    transport: &dyn RawMailTransport,
    mime: &[u8],
    save_in_sent_items: bool,
) -> Result<()> {
    crate::eas::send::send_raw_mail(transport, mime, save_in_sent_items).map_err(|err| match err {
        Error::Network(message) => Error::Network(format!(
            "{message}; SendMail was not retried automatically and the server may already have accepted the message"
        )),
        other => other,
    })
}

/// 构造并发送邮件；附件读取或 MIME 校验失败时不会调用 transport。
pub fn send_message(
    transport: &dyn RawMailTransport,
    params: &SendParams,
    save_in_sent_items: bool,
) -> Result<PreparedMail> {
    let prepared = build_outgoing(params)?;
    send_raw_mail(transport, &prepared.raw_mime, save_in_sent_items)
        .map_err(|err| redact_sensitive_mail_error(err, &prepared.mail))?;
    Ok(prepared)
}

// ---------------------------------------------------------------------------
// S/MIME 发信（P8b）：模式解析 / dry-run / 签名+加密+外层 MIME 发送
// ---------------------------------------------------------------------------

/// 解析发信安全模式：CLI 显式 `--sign`/`--encrypt` 覆盖 `[smime] default_mode`。
pub fn resolve_send_mode(sign: bool, encrypt: bool, smime: &SmimeConfig) -> SignMode {
    match (sign, encrypt) {
        (true, true) => SignMode::SignEncrypt,
        (true, false) => SignMode::Sign,
        (false, true) => SignMode::Encrypt,
        (false, false) => smime.effective_default_mode(),
    }
}

/// S/MIME 发信 `--dry-run`：只构造外层 MIME 预览（空 payload），
/// 不查证书、不读 pfx、不解锁私钥、不联网、不发送。
pub fn dry_run_secure(params: &SendParams, mode: SignMode) -> Result<PreparedMail> {
    match mode.outer_kind() {
        None => dry_run(params),
        Some((smime_type, file_name)) => {
            let mail = build_outgoing_mail(params)?;
            let raw_mime = mime::build_smime_outer(&mail, &[], smime_type, file_name)?;
            Ok(PreparedMail { mail, raw_mime })
        }
    }
}

fn bare_mailbox_or_raw(raw: &str) -> String {
    mime::parse_mailbox(raw)
        .map(|mailbox| mailbox.address)
        .unwrap_or_else(|_| raw.trim().to_string())
}

fn lookup_encrypt_recipients_mail(mail: &OutgoingMail) -> Vec<String> {
    let mut recipients = Vec::new();
    recipients.extend(mail.to.iter().map(|value| bare_mailbox_or_raw(value)));
    recipients.extend(mail.cc.iter().map(|value| bare_mailbox_or_raw(value)));
    recipients.extend(mail.bcc.iter().map(|value| bare_mailbox_or_raw(value)));
    recipients.push(bare_mailbox_or_raw(&mail.from));
    recipients
}

fn is_email_local_continuation_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '%' | '+' | '-')
}

fn has_email_local_prefix(text: &str, start: usize) -> bool {
    let mut chars = text[..start].chars().rev();
    match chars.next() {
        None => false,
        Some(ch) if is_email_local_continuation_char(ch) => true,
        Some('.') => {
            // 前一个点是 local-part 内的点号（如 x.hidden@example.com）时，
            // 当前匹配仍属于同一地址；句末点号、引号、星号、斜杠、括号、逗号等
            // 标点则视为分隔符。
            let mut previous = chars.next();
            while previous == Some('.') {
                previous = chars.next();
            }
            previous.is_some_and(is_email_local_continuation_char)
        }
        Some(_) => false,
    }
}

fn has_email_domain_suffix(text: &str, end: usize) -> bool {
    let mut chars = text[end..].chars();
    match chars.next() {
        None => false,
        Some(ch) if ch.is_alphanumeric() || matches!(ch, '_' | '-') => true,
        Some('.') => chars
            .next()
            .is_some_and(|next| next.is_alphanumeric() || next == '-'),
        Some(_) => false,
    }
}

fn redact_address_occurrences(text: &str, address: &str) -> String {
    let address = address.trim();
    if address.is_empty() {
        return text.to_string();
    }
    let lower_text = text.to_ascii_lowercase();
    let needle = address.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut search_from = 0;
    while let Some(relative) = lower_text[search_from..].find(&needle) {
        let start = search_from + relative;
        let end = start + needle.len();
        let before_ok = !has_email_local_prefix(text, start);
        let after_ok = !has_email_domain_suffix(text, end);
        if before_ok && after_ok {
            out.push_str(&text[cursor..start]);
            out.push_str("[redacted]");
            cursor = end;
            search_from = end;
        } else {
            search_from = text[start..]
                .chars()
                .next()
                .map(|ch| start + ch.len_utf8())
                .unwrap_or(end);
        }
    }
    out.push_str(&text[cursor..]);
    out
}

fn hidden_bcc_addresses_mail(mail: &OutgoingMail) -> HashSet<String> {
    let normalized = |values: &[String]| -> HashSet<String> {
        values
            .iter()
            .filter_map(|value| mime::parse_mailbox(value).ok())
            .map(|mailbox| mailbox.address.to_ascii_lowercase())
            .collect()
    };
    let bcc: HashSet<String> = normalized(&mail.bcc);
    let mut visible = normalized(&mail.to);
    visible.extend(normalized(&mail.cc));
    visible.extend(normalized(std::slice::from_ref(&mail.from)));
    bcc.into_iter()
        .filter(|address| !visible.contains(address))
        .collect()
}

fn redact_hidden_bcc_reason(reason: &str, hidden_bcc: &HashSet<String>) -> String {
    let mut redacted = reason.to_string();
    for address in hidden_bcc {
        redacted = redact_address_occurrences(&redacted, address);
    }
    redacted
}

fn redact_hidden_bcc_error(err: Error, hidden_bcc: &HashSet<String>) -> Error {
    if hidden_bcc.is_empty() {
        return err;
    }
    match err {
        Error::Config(message) => Error::Config(redact_hidden_bcc_reason(&message, hidden_bcc)),
        Error::InvalidInput(message) => {
            Error::InvalidInput(redact_hidden_bcc_reason(&message, hidden_bcc))
        }
        Error::Auth(message) => Error::Auth(redact_hidden_bcc_reason(&message, hidden_bcc)),
        Error::Network(message) => Error::Network(redact_hidden_bcc_reason(&message, hidden_bcc)),
        Error::Protocol(message) => Error::Protocol(redact_hidden_bcc_reason(&message, hidden_bcc)),
        Error::Db(message) => Error::Db(redact_hidden_bcc_reason(&message, hidden_bcc)),
        Error::Wbxml(err) => {
            let original = err.to_string();
            let redacted = redact_hidden_bcc_reason(&original, hidden_bcc);
            if redacted == original {
                Error::Wbxml(err)
            } else {
                Error::Protocol(redacted)
            }
        }
        Error::Io(err) => {
            let original = err.to_string();
            let redacted = redact_hidden_bcc_reason(&original, hidden_bcc);
            if redacted == original {
                Error::Io(err)
            } else {
                Error::Io(std::io::Error::new(err.kind(), redacted))
            }
        }
    }
}

const REDACTED_PLACEHOLDER: &str = "[redacted]";

const TRUNCATED_ECHO_PREFIX_CHARS: usize = 32;

fn normalize_controls(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn html_escape(text: &str, apostrophe: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str(apostrophe),
            _ => out.push(ch),
        }
    }
    out
}

/// 为单个敏感源生成传输/服务端可能产生的变换变体：trim、CRLF/LF、控制字符→空格
/// （与传输层 `sanitize_text` 一致）以及常见 HTML 实体转义形式。
fn sensitive_needle_variants(source: &str) -> Vec<String> {
    let mut forms = Vec::new();
    for candidate in [
        source.to_string(),
        source.trim().to_string(),
        source.replace("\r\n", "\n"),
        source.replace('\n', "\r\n"),
    ] {
        if candidate.is_empty() {
            continue;
        }
        forms.push(candidate.clone());
        let normalized = normalize_controls(&candidate);
        let normalized = normalized.trim().to_string();
        if !normalized.is_empty() {
            forms.push(normalized);
        }
    }
    forms.sort();
    forms.dedup();
    let mut variants = Vec::new();
    for form in forms {
        variants.push(form.clone());
        variants.push(html_escape(&form, "&#39;"));
        variants.push(html_escape(&form, "&#x27;"));
    }
    variants.retain(|variant| !variant.is_empty());
    variants.sort();
    variants.dedup();
    variants
}

fn long_echo_prefix(needle: &str) -> String {
    needle.chars().take(TRUNCATED_ECHO_PREFIX_CHARS).collect()
}

/// 对可能包含服务端回显的文本做整体脱敏。
///
/// 不以正文/行长阈值跳过：所有非空正文、trim 后正文、CRLF/LF 变体、每个非空
/// trim 行以及 Bcc 原文/地址都被视为敏感内容，并为每个敏感串生成控制字符→空格、
/// HTML 实体转义等变换变体。
///
/// - 若存在 1–3 字符的短敏感串（或其变换变体）且 `reason` 实际包含它，整段返回
///   `[redacted]` 占位；未命中则保留原诊断文本。
/// - 对长敏感串（正文或整行及其变换变体），若 `reason` 包含其 >=32 字符前缀
///   （服务端回显被截断的情形），也整段返回 `[redacted]`。
/// - 其余情况按最长优先替换长敏感串；Bcc 地址继续做边界脱敏。
///   （错误枚举分类与调用方拼装的本地上下文/恢复指引由上层保留。）
pub(crate) fn redact_sensitive_text(reason: &str, mail: &OutgoingMail) -> String {
    redact_sensitive_text_with_bodies(reason, mail, &[])
}

/// 与 [`redact_sensitive_text`] 相同，但额外把 `additional_bodies` 作为正文敏感源
/// （用于 `draft import` 的原始/可读正文候选、HTML 分支等）。
pub(crate) fn redact_sensitive_text_with_bodies(
    reason: &str,
    mail: &OutgoingMail,
    additional_bodies: &[String],
) -> String {
    let mut needles: Vec<(String, bool, bool)> = Vec::new();
    let mut add_source = |source: &str, prefix_check: bool| {
        if source.is_empty() {
            return;
        }
        let short_source = source.chars().count() < 4;
        for variant in sensitive_needle_variants(source) {
            let short = short_source || variant.chars().count() < 4;
            needles.push((variant, short, prefix_check));
        }
    };
    let mut add_body = |body: &str| {
        add_source(body, true);
        add_source(body.trim(), true);
        for line in body.lines() {
            if !line.trim().is_empty() {
                add_source(line, true);
            }
        }
    };
    add_body(&mail.body);
    for body in additional_bodies {
        add_body(body);
    }
    for raw in &mail.bcc {
        let trimmed = raw.trim();
        add_source(trimmed, false);
        if let Ok(address) = mime::mailbox_address(trimmed) {
            if !address.is_empty() {
                add_source(&address, false);
            }
        }
    }
    needles.retain(|(text, _, _)| !text.is_empty());
    needles.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    let mut merged: Vec<(String, bool, bool)> = Vec::with_capacity(needles.len());
    for (text, short, prefix_check) in needles {
        if let Some(last) = merged.last_mut() {
            if last.0 == text {
                last.1 |= short;
                last.2 |= prefix_check;
                continue;
            }
        }
        merged.push((text, short, prefix_check));
    }
    if merged
        .iter()
        .any(|(needle, short, _)| *short && reason.contains(needle.as_str()))
    {
        return REDACTED_PLACEHOLDER.to_string();
    }
    if merged.iter().any(|(needle, _, prefix_check)| {
        *prefix_check
            && needle.chars().count() > TRUNCATED_ECHO_PREFIX_CHARS
            && reason.contains(long_echo_prefix(needle).as_str())
    }) {
        return REDACTED_PLACEHOLDER.to_string();
    }
    let mut redacted = reason.to_string();
    for (needle, _, _) in &merged {
        if needle.chars().count() < 4 {
            continue;
        }
        redacted = redacted.replace(needle.as_str(), REDACTED_PLACEHOLDER);
    }
    for raw in &mail.bcc {
        let trimmed = raw.trim();
        if let Ok(address) = mime::mailbox_address(trimmed) {
            redacted = redact_address_occurrences(&redacted, &address);
        }
        if !trimmed.is_empty() {
            redacted = redacted.replace(trimmed, REDACTED_PLACEHOLDER);
        }
    }
    redacted
}

fn redact_error_with(err: Error, redact_text: &dyn Fn(&str) -> String) -> Error {
    match err {
        Error::Config(message) => Error::Config(redact_text(&message)),
        Error::InvalidInput(message) => Error::InvalidInput(redact_text(&message)),
        Error::Auth(message) => Error::Auth(redact_text(&message)),
        Error::Network(message) => Error::Network(redact_text(&message)),
        Error::Protocol(message) => Error::Protocol(redact_text(&message)),
        Error::Db(message) => Error::Db(redact_text(&message)),
        Error::Wbxml(err) => {
            let original = err.to_string();
            let redacted = redact_text(&original);
            if redacted == original {
                Error::Wbxml(err)
            } else {
                Error::Protocol(redacted)
            }
        }
        Error::Io(err) => {
            let original = err.to_string();
            let redacted = redact_text(&original);
            if redacted == original {
                Error::Io(err)
            } else {
                Error::Io(std::io::Error::new(err.kind(), redacted))
            }
        }
    }
}

pub(crate) fn redact_sensitive_mail_error(err: Error, mail: &OutgoingMail) -> Error {
    redact_error_with(err, &|text| redact_sensitive_text(text, mail))
}

pub(crate) fn redact_sensitive_mail_error_with_bodies(
    err: Error,
    mail: &OutgoingMail,
    additional_bodies: &[String],
) -> Error {
    redact_error_with(err, &|text| {
        redact_sensitive_text_with_bodies(text, mail, additional_bodies)
    })
}

fn missing_cert_error_mail(outcome: &CertLookupOutcome, mail: &OutgoingMail) -> Error {
    let hidden_bcc = hidden_bcc_addresses_mail(mail);
    let details: Vec<String> = outcome
        .missing
        .iter()
        .map(|missing| {
            // 所有原因文本（含可见收件人的证书/GAL 原因）都统一脱敏隐藏 Bcc 地址。
            let reason = redact_hidden_bcc_reason(&missing.reason, &hidden_bcc);
            if hidden_bcc.contains(&missing.email) {
                format!("bcc recipient: {reason}")
            } else {
                format!("{}: {reason}", missing.email)
            }
        })
        .collect();
    let message = redact_hidden_bcc_reason(
        &format!(
            "missing or invalid S/MIME certificate(s): {}",
            details.join("; ")
        ),
        &hidden_bcc,
    );
    Error::InvalidInput(message)
}

#[cfg(test)]
fn missing_cert_error(outcome: &CertLookupOutcome, params: &SendParams) -> Error {
    missing_cert_error_mail(outcome, &outgoing_mail_from_params(params))
}

fn sign_with_pfx(
    content: &[u8],
    sender_email: &str,
    smime_config: &SmimeConfig,
    pfx_password_override: Option<&str>,
    runner: &dyn CommandRunner,
) -> Result<Vec<u8>> {
    #[cfg(windows)]
    if smime_config.pfx_path.is_none() {
        return crate::smime_windows::sign_native(content, sender_email, smime_config);
    }
    let _ = sender_email;
    let pfx_path = smime_config.pfx_path.as_ref().ok_or_else(|| {
        Error::Config(
            "S/MIME signing requires a PKCS#12 identity: set [smime] pfx_path, pass --pfx PATH, or pass the pfx password via stdin".to_string(),
        )
    })?;
    let env_name = smime_config.effective_pfx_password_env().to_string();
    let password = match pfx_password_override {
        Some(value) if !value.is_empty() => value.to_string(),
        Some(_) => {
            return Err(Error::Config(
                "PKCS#12 password from stdin must not be empty".to_string(),
            ))
        }
        None => match std::env::var(&env_name) {
            Ok(value) if !value.is_empty() => value,
            Ok(_) => {
                return Err(Error::Config(format!(
                    "[smime] pfx_path is configured but environment variable {env_name} is empty; export {env_name} or pass the pfx password via stdin"
                )))
            }
            Err(std::env::VarError::NotPresent) => {
                return Err(Error::Config(format!(
                    "[smime] pfx_path is configured but environment variable {env_name} is not set; export {env_name} or pass the pfx password via stdin"
                )))
            }
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(Error::Config(format!(
                    "environment variable {env_name} is not valid UTF-8"
                )))
            }
        },
    };
    smime::sign_content(content, pfx_path, &env_name, &password, runner)
}

/// 按 S/MIME 模式构造并发送邮件（sign / encrypt / sign-then-encrypt）。
///
/// - 加密收件人 = To + Cc + Bcc + 发件人自己（去重）；加密前对全部收件人查证书；
///   任一地址缺证书/证书无效时返回错误（列出地址与原因），**不发送、不降级明文**；
/// - 先查证书（可能在签名前失败），再签名，再加密，再构造外层 MIME 并调用
///   [`RawMailTransport::send_mail`]；`--sign-only` 不查收件人证书；
/// - 所有依赖（`CommandTransport`/`CommandRunner`/`RawMailTransport`/`Store`/`now`）
///   均可注入，便于离线测试。
#[allow(clippy::too_many_arguments)]
pub fn send_secure_message(
    command_transport: &dyn CommandTransport,
    raw_transport: &dyn RawMailTransport,
    store: &Store,
    runner: &dyn CommandRunner,
    params: &SendParams,
    mode: SignMode,
    smime_config: &SmimeConfig,
    pfx_password_override: Option<&str>,
    now: DateTime<Utc>,
    save_in_sent_items: bool,
) -> Result<PreparedMail> {
    let mail = build_outgoing_mail(params)?;
    send_secure_mail(
        command_transport,
        raw_transport,
        store,
        runner,
        &mail,
        mode,
        smime_config,
        pfx_password_override,
        now,
        save_in_sent_items,
    )
}

/// 已构造好 [`OutgoingMail`] 时复用同一 S/MIME 发信管线（供 `draft send` 使用）。
#[allow(clippy::too_many_arguments)]
pub fn send_secure_mail(
    command_transport: &dyn CommandTransport,
    raw_transport: &dyn RawMailTransport,
    store: &Store,
    runner: &dyn CommandRunner,
    mail: &OutgoingMail,
    mode: SignMode,
    smime_config: &SmimeConfig,
    pfx_password_override: Option<&str>,
    now: DateTime<Utc>,
    save_in_sent_items: bool,
) -> Result<PreparedMail> {
    if mode == SignMode::Plain {
        let raw_mime = mime::build_mail(mail)?;
        send_raw_mail(raw_transport, &raw_mime, save_in_sent_items)
            .map_err(|err| redact_sensitive_mail_error(err, mail))?;
        return Ok(PreparedMail {
            mail: mail.clone(),
            raw_mime,
        });
    }
    let inner = mime::build_smime_inner_mail(mail)?;

    let mut recipient_certs: Vec<Vec<u8>> = Vec::new();
    if mode.needs_encrypt() {
        let hidden_bcc = hidden_bcc_addresses_mail(mail);
        let recipients = lookup_encrypt_recipients_mail(mail);
        let mut outcome = certs::lookup_recipient_certs(
            command_transport,
            store,
            runner,
            &recipients,
            CertSourcePreference::CacheFirst,
            now,
        )
        .map_err(|err| redact_hidden_bcc_error(err, &hidden_bcc))?;
        let own_bare = bare_mailbox_or_raw(&mail.from);
        certs::apply_own_pfx_fallback(
            &mut outcome,
            &own_bare,
            smime_config,
            pfx_password_override,
            runner,
            now,
        )
        .map_err(|err| redact_hidden_bcc_error(err, &hidden_bcc))?;
        if !outcome.missing.is_empty() {
            return Err(redact_hidden_bcc_error(
                missing_cert_error_mail(&outcome, mail),
                &hidden_bcc,
            ));
        }
        recipient_certs = outcome
            .found
            .into_iter()
            .map(|cert| cert.cert_der)
            .collect();
    }

    let signed = if mode.needs_sign() {
        Some(sign_with_pfx(
            &inner,
            &mail.from,
            smime_config,
            pfx_password_override,
            runner,
        )?)
    } else {
        None
    };
    let payload = if mode.needs_encrypt() {
        let content = signed.as_deref().unwrap_or(&inner);
        smime::encrypt_content_for_config(content, &recipient_certs, smime_config, runner)?
    } else {
        signed.ok_or_else(|| {
            Error::InvalidInput(
                "S/MIME mode does not produce signed or encrypted content".to_string(),
            )
        })?
    };
    let (smime_type, file_name) = mode
        .outer_kind()
        .ok_or_else(|| Error::InvalidInput("plain mode has no S/MIME outer MIME".to_string()))?;
    let raw_mime = mime::build_smime_outer(mail, &payload, smime_type, file_name)?;
    send_raw_mail(raw_transport, &raw_mime, save_in_sent_items)
        .map_err(|err| redact_sensitive_mail_error(err, mail))?;
    Ok(PreparedMail {
        mail: mail.clone(),
        raw_mime,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::Path;

    struct MockRawTransport {
        calls: RefCell<Vec<(Vec<u8>, bool)>>,
        fail: bool,
    }

    impl MockRawTransport {
        fn new() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                fail: true,
            }
        }

        fn calls(&self) -> Vec<(Vec<u8>, bool)> {
            self.calls.borrow().clone()
        }
    }

    impl RawMailTransport for MockRawTransport {
        fn send_mail(&self, raw_mime: &[u8], save_in_sent_items: bool) -> Result<()> {
            self.calls
                .borrow_mut()
                .push((raw_mime.to_vec(), save_in_sent_items));
            if self.fail {
                Err(Error::Protocol("HTTP 500 from EAS server".to_string()))
            } else {
                Ok(())
            }
        }
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("eas-cli-send-test-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn assert_crlf_only(raw: &[u8]) {
        for (index, &byte) in raw.iter().enumerate() {
            if byte == b'\n' {
                assert!(
                    index > 0 && raw[index - 1] == b'\r',
                    "bare LF at byte {index}"
                );
            }
            if byte == b'\r' {
                assert_eq!(raw.get(index + 1), Some(&b'\n'), "bare CR at byte {index}");
            }
        }
    }

    fn base_params() -> SendParams {
        SendParams {
            from: "alice@example.com".to_string(),
            to: vec!["bob@example.com".to_string()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Hello".to_string(),
            body: "hello from rust".to_string(),
            html: false,
            attachments: Vec::new(),
            in_reply_to: None,
            references: Vec::new(),
        }
    }

    fn decode_attachments(raw: &[u8]) -> Vec<(String, Vec<u8>)> {
        let text = std::str::from_utf8(raw).expect("ascii mime");
        let headers = mime::parse_headers(raw);
        let content_type = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("Content-Type"))
            .map(|(_, value)| value.clone())
            .expect("Content-Type");
        let marker = "boundary=\"";
        let start = content_type.find(marker).expect("boundary") + marker.len();
        let boundary = &content_type[start..start + content_type[start..].find('"').unwrap()];
        let boundary_marker = format!("--{boundary}");
        let mut out = Vec::new();
        for chunk in text.split(&boundary_marker).skip(1) {
            if chunk.starts_with("--") {
                break;
            }
            let chunk = chunk
                .strip_prefix("\r\n")
                .expect("part CRLF")
                .strip_suffix("\r\n")
                .expect("part CRLF end");
            let (headers_text, body) = chunk.split_once("\r\n\r\n").expect("part split");
            let disposition = headers_text
                .split("\r\n")
                .find(|line| {
                    line.to_ascii_lowercase()
                        .starts_with("content-disposition:")
                })
                .unwrap_or("");
            if !disposition.contains("attachment") {
                continue;
            }
            let filename = disposition
                .split("filename=")
                .nth(1)
                .map(|value| value.trim().trim_matches('"').to_string())
                .unwrap_or_default();
            let cleaned: Vec<u8> = body
                .bytes()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect();
            let data = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, cleaned)
                .expect("base64 body");
            out.push((filename, data));
        }
        out
    }

    #[test]
    fn build_outgoing_with_attachment_and_chinese_subject() {
        let dir = TempDir::new("build_ok");
        let data: Vec<u8> = vec![0, 1, 2, 255, 0, 13, 10, b'x'];
        let attachment = dir.join("报告.bin");
        fs::write(&attachment, &data).expect("write attachment");

        let mut params = base_params();
        params.subject = "中文主题 eas-cli".to_string();
        params.html = true;
        params.cc = vec!["carol@example.com".to_string()];
        params.bcc = vec!["hidden@example.com".to_string()];
        params.attachments = vec![attachment];

        let prepared = build_outgoing(&params).expect("build");
        let raw = &prepared.raw_mime;
        assert_crlf_only(raw);
        assert!(raw.is_ascii());
        let text = String::from_utf8(raw.clone()).expect("ascii");
        assert!(text.contains("From: <alice@example.com>"));
        assert!(text.contains("To: <bob@example.com>"));
        assert!(text.contains("Cc: <carol@example.com>"));
        assert!(text.contains("multipart/mixed"));
        assert!(text.contains("text/html; charset=utf-8"));
        // EAS raw SendMail 无独立信封参数：Bcc 必须写入 MIME 头供服务器路由。
        assert!(text.contains("Bcc: <hidden@example.com>"));
        assert_eq!(prepared.mail.attachments.len(), 1);
        assert_eq!(prepared.mail.attachments[0].data, data);

        let attachments = decode_attachments(raw);
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].1, data);
        assert!(
            attachments[0].0.contains("=?utf-8?"),
            "{}",
            attachments[0].0
        );
    }

    #[test]
    fn missing_attachment_errors_with_path_and_does_not_call_transport() {
        let dir = TempDir::new("missing_attachment");
        let missing = dir.join("does-not-exist.txt");
        let mut params = base_params();
        params.attachments = vec![missing.clone()];
        let transport = MockRawTransport::new();

        let err = send_message(&transport, &params, true).expect_err("missing attachment");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("does-not-exist.txt"), "{message}");
        assert!(transport.calls().is_empty());
    }

    #[test]
    fn invalid_header_does_not_call_transport() {
        let mut params = base_params();
        params.subject = "hi\r\nBcc: evil@example.com".to_string();
        let transport = MockRawTransport::new();
        let err = send_message(&transport, &params, true).expect_err("invalid subject");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        assert!(transport.calls().is_empty());
    }

    #[test]
    fn dry_run_builds_mime_without_calling_transport() {
        let dir = TempDir::new("dry_run");
        let attachment = dir.join("a.txt");
        fs::write(&attachment, b"attachment body").expect("write attachment");

        let transport = MockRawTransport::new();
        let mut params = base_params();
        params.attachments = vec![attachment];
        let prepared = dry_run(&params).expect("dry run");
        assert!(!prepared.raw_mime.is_empty());
        assert!(transport.calls().is_empty());
    }

    #[test]
    fn send_message_passes_parseable_mime_with_crlf_attachment_and_chinese_subject() {
        let dir = TempDir::new("send_ok");
        let data: Vec<u8> = vec![0, 0, 255, 128, 65, 66, 10, 13];
        let attachment = dir.join("附件.txt");
        fs::write(&attachment, &data).expect("write attachment");

        let transport = MockRawTransport::new();
        let mut params = base_params();
        params.subject = "测试主题".to_string();
        params.attachments = vec![Path::new(&attachment).to_path_buf()];

        let prepared = send_message(&transport, &params, true).expect("send");
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].1, "save_in_sent_items must be forwarded");
        assert_eq!(calls[0].0, prepared.raw_mime);
        assert_crlf_only(&calls[0].0);

        let text = String::from_utf8(calls[0].0.clone()).expect("ascii");
        assert!(text.contains("Subject: =?utf-8?"), "{text}");
        assert!(text.contains("multipart/mixed"));
        let attachments = decode_attachments(&calls[0].0);
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].1, data);
        assert!(attachments[0].0.contains("=?utf-8?"));
    }

    #[test]
    fn send_message_honors_save_in_sent_items_false_and_propagates_errors() {
        let transport = MockRawTransport::new();
        let params = base_params();
        send_message(&transport, &params, false).expect("send");
        assert!(!transport.calls()[0].1);

        let transport = MockRawTransport::failing();
        let err = send_message(&transport, &params, true).expect_err("transport failure");
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert_eq!(transport.calls().len(), 1);
    }

    #[test]
    fn send_message_redacts_body_and_bcc_echoed_in_server_error() {
        struct EchoTransport;
        impl RawMailTransport for EchoTransport {
            fn send_mail(
                &self,
                _raw_mime: &[u8],
                _save_in_sent_items: bool,
            ) -> crate::error::Result<()> {
                Err(Error::Protocol(
                    "HTTP 500 echoed body: top secret body text / bcc hidden@example.com"
                        .to_string(),
                ))
            }
        }
        let mut params = base_params();
        params.body = "top secret body text".to_string();
        params.bcc = vec!["hidden@example.com".to_string()];
        let err = send_message(&EchoTransport, &params, true).expect_err("echoed failure");
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let text = err.to_string();
        assert!(!text.contains("top secret body text"), "{text}");
        assert!(!text.contains("hidden@example.com"), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
    }

    #[test]
    fn redaction_replaces_short_bodies_and_short_lines_without_echo_and_keeps_error_kind() {
        struct EchoTransport {
            message: String,
            auth: bool,
        }
        impl RawMailTransport for EchoTransport {
            fn send_mail(
                &self,
                _raw_mime: &[u8],
                _save_in_sent_items: bool,
            ) -> crate::error::Result<()> {
                if self.auth {
                    Err(Error::Auth(self.message.clone()))
                } else {
                    Err(Error::Protocol(self.message.clone()))
                }
            }
        }
        let cases = [
            ("秘密", "HTTP 500 echoed: 秘密", false),
            ("x", "HTTP 500 echoed: x", false),
            ("long secret body text\n秘密", "HTTP 500 echoed: 秘密", true),
            ("line one\r\nx", "HTTP 500 echoed: line one and x", false),
        ];
        for (body, echo, auth) in cases {
            // `redact_sensitive_text` 直接验证：短正文/短行整段替换为占位，不残留原文。
            let mut params = base_params();
            params.body = body.to_string();
            let mail = build_outgoing_mail(&params).expect("build mail");
            let redacted = redact_sensitive_text(echo, &mail);
            assert_eq!(redacted, "[redacted]", "body={body:?}");
            for line in body.lines() {
                let trimmed = line.trim();
                assert!(!redacted.contains(trimmed), "body={body:?}");
            }

            // send_message 保留错误枚举分类与占位，且不泄漏短正文/短行。
            let transport = EchoTransport {
                message: echo.to_string(),
                auth,
            };
            let err = send_message(&transport, &params, true).expect_err("echoed failure");
            if auth {
                assert!(matches!(err, Error::Auth(_)), "got {err:?}");
            } else {
                assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            }
            let text = err.to_string();
            assert!(text.ends_with("[redacted]"), "body={body:?}: {text}");
            assert!(
                !text.contains("HTTP 500 echoed"),
                "short sensitive text must replace the whole server text: {text}"
            );
            assert!(!text.contains("秘密"), "body={body:?}: {text}");
            assert!(
                !text.contains("long secret body text"),
                "body={body:?}: {text}"
            );
            assert!(!text.contains("line one"), "body={body:?}: {text}");
        }

        // 短正文/短行未在 reason 中出现时，不整段脱敏；保留本地诊断文本与错误分类。
        let non_echo_cases = [
            ("秘密", "SyncKey is invalid; run `eas-cli sync -f 草稿箱`"),
            ("x", "Draft Sync Bootstrap: connection refused"),
            (
                "long secret body text\n秘密",
                "Draft Sync Bootstrap: connection refused",
            ),
        ];
        for (body, reason) in non_echo_cases {
            let mut params = base_params();
            params.body = body.to_string();
            let mail = build_outgoing_mail(&params).expect("build mail");
            assert_eq!(
                redact_sensitive_text(reason, &mail),
                reason,
                "body={body:?}"
            );
        }
        {
            let mut params = base_params();
            params.body = "x".to_string();
            let transport = EchoTransport {
                message: "Draft Sync Bootstrap: connection refused".to_string(),
                auth: true,
            };
            let err = send_message(&transport, &params, true).expect_err("non-echo failure");
            assert!(matches!(err, Error::Auth(_)), "got {err:?}");
            let text = err.to_string();
            assert!(
                text.contains("Draft Sync Bootstrap: connection refused"),
                "{text}"
            );
            assert!(!text.contains("[redacted]"), "{text}");
            assert!(!text.contains('x'), "{text}");
        }

        // 短敏感串未出现时，仍按最长优先替换出现的较长敏感串。
        {
            let mut params = base_params();
            params.body = "long secret body text\n秘密".to_string();
            let mail = build_outgoing_mail(&params).expect("build mail");
            assert_eq!(
                redact_sensitive_text("HTTP 500 echoed: long secret body text", &mail),
                "HTTP 500 echoed: [redacted]"
            );
        }

        // 长正文/长行按最长优先替换，保留服务端上下文前缀与错误分类。
        let mut params = base_params();
        params.body = "long secret body text".to_string();
        let mail = build_outgoing_mail(&params).expect("build mail");
        assert_eq!(
            redact_sensitive_text("HTTP 500 echoed: long secret body text", &mail),
            "HTTP 500 echoed: [redacted]"
        );
    }

    #[test]
    fn redaction_handles_normalized_truncated_and_html_escaped_echoes() {
        // 控制字符/制表符被传输层归一化为空格。
        let mut params = base_params();
        params.body = "secret\tmore".to_string();
        let mail = build_outgoing_mail(&params).expect("build mail");
        assert_eq!(
            redact_sensitive_text("HTTP 500 echoed: secret more", &mail),
            "HTTP 500 echoed: [redacted]"
        );
        let raw_tab = redact_sensitive_text("HTTP 500 echoed: secret\tmore", &mail);
        assert!(!raw_tab.contains("secret"), "{raw_tab}");
        assert!(!raw_tab.contains('\t'), "{raw_tab}");

        // 长单行被传输层截断为前缀（>=32 字符前缀）时整段拒回显。
        params.body = "L".repeat(300);
        let mail = build_outgoing_mail(&params).expect("build mail");
        let truncated = format!("HTTP 500 echoed: {}...", "L".repeat(256));
        assert_eq!(redact_sensitive_text(&truncated, &mail), "[redacted]");
        assert_eq!(
            redact_sensitive_text(&format!("HTTP 500 echoed: {}", "L".repeat(32)), &mail),
            "[redacted]"
        );
        assert_eq!(
            redact_sensitive_text("SyncKey is invalid; run `eas-cli sync -f 草稿箱`", &mail),
            "SyncKey is invalid; run `eas-cli sync -f 草稿箱`"
        );

        // HTML 实体转义的长正文按最长优先替换。
        params.body = "secret & more".to_string();
        let mail = build_outgoing_mail(&params).expect("build mail");
        assert_eq!(
            redact_sensitive_text("HTTP 500 echoed: secret &amp; more", &mail),
            "HTTP 500 echoed: [redacted]"
        );
        params.body = "secret < more".to_string();
        let mail = build_outgoing_mail(&params).expect("build mail");
        assert_eq!(
            redact_sensitive_text("HTTP 500 echoed: secret &lt; more", &mail),
            "HTTP 500 echoed: [redacted]"
        );
        params.body = "secret > \"more\"".to_string();
        let mail = build_outgoing_mail(&params).expect("build mail");
        assert_eq!(
            redact_sensitive_text("HTTP 500 echoed: secret &gt; &quot;more&quot;", &mail),
            "HTTP 500 echoed: [redacted]"
        );

        // 短正文的 HTML 转义变体（含单引号常见形式）命中时整段脱敏。
        params.body = "a&b".to_string();
        let mail = build_outgoing_mail(&params).expect("build mail");
        assert_eq!(
            redact_sensitive_text("HTTP 500 echoed: a&amp;b", &mail),
            "[redacted]"
        );
        assert_eq!(
            redact_sensitive_text("SyncKey is invalid", &mail),
            "SyncKey is invalid"
        );
        params.body = "a'b".to_string();
        let mail = build_outgoing_mail(&params).expect("build mail");
        assert_eq!(
            redact_sensitive_text("HTTP 500 echoed: a&#39;b", &mail),
            "[redacted]"
        );
        assert_eq!(
            redact_sensitive_text("HTTP 500 echoed: a&#x27;b", &mail),
            "[redacted]"
        );
    }

    #[test]
    fn real_transport_send_mail_500_never_echoes_transformed_body() {
        use crate::eas::transport::{
            test_support::{MockResponse, MockServer},
            Scheme, Transport, TransportConfig,
        };
        use std::time::Duration;

        let long_body = "L".repeat(300);
        let cases = [
            (
                "secret\tmore".to_string(),
                "HTTP 500 echoed: secret\tmore".to_string(),
            ),
            (long_body.clone(), format!("HTTP 500 echoed: {long_body}")),
            (
                "secret & more".to_string(),
                "HTTP 500 echoed: secret &amp; more".to_string(),
            ),
            ("a&b".to_string(), "HTTP 500 echoed: a&amp;b".to_string()),
        ];
        let responses: Vec<MockResponse> = cases
            .iter()
            .map(|(_, response)| MockResponse::status(500, response.clone()))
            .collect();
        let server = MockServer::start(responses);
        let transport = Transport::new(
            TransportConfig::new(
                server.host(),
                "alice@example.com",
                "fake-pass-123",
                "eascli-test",
                "eascli",
            )
            .with_scheme(Scheme::Http)
            .with_timeout(Duration::from_secs(2))
            .with_retry(3, Duration::ZERO),
        );

        for (index, (body, _)) in cases.iter().enumerate() {
            let mut params = base_params();
            params.body = body.clone();
            params.html = body.contains('&');
            let err = send_message(&transport, &params, true).expect_err("HTTP 500");
            assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            let text = err.to_string();
            assert!(text.contains("500"), "{text}");
            assert!(text.contains("HTTP 500 from EAS server"), "{text}");
            assert!(!text.contains("echoed"), "{text}");
            if body.contains('\t') {
                assert!(!text.contains("secret"), "{text}");
                assert!(!text.contains("secret more"), "{text}");
            }
            if *body == long_body {
                assert!(!text.contains(&long_body[..32]), "{text}");
            }
            if body.contains('&') {
                assert!(!text.contains("&amp;"), "{text}");
                assert!(!text.contains("secret"), "{text}");
                assert!(!text.contains("a&b"), "{text}");
            }
            assert_eq!(
                server.request_count(),
                index + 1,
                "SendMail must not retry (case {index})"
            );
        }
    }

    #[test]
    fn real_transport_send_mail_302_never_echoes_sensitive_location() {
        use crate::eas::transport::{
            test_support::{MockResponse, MockServer},
            Scheme, Transport, TransportConfig,
        };
        use std::time::Duration;

        let location = "http://evil.example/next?b=secret%09more&bcc=hidden%40example.com&raw=hidden@example.com";
        let server = MockServer::start(vec![
            MockResponse::status(302, "echoed secret more").header("Location", location),
            MockResponse::ok(Vec::new()),
        ]);
        let transport = Transport::new(
            TransportConfig::new(
                server.host(),
                "alice@example.com",
                "fake-pass-123",
                "eascli-test",
                "eascli",
            )
            .with_scheme(Scheme::Http)
            .with_timeout(Duration::from_secs(2))
            .with_retry(3, Duration::ZERO),
        );
        let mut params = base_params();
        params.body = "secret\tmore".to_string();
        params.bcc = vec!["hidden@example.com".to_string()];
        let err = send_message(&transport, &params, true).expect_err("302 redirect");
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let text = err.to_string();
        assert!(text.contains("302"), "{text}");
        assert!(text.contains("redirect not followed"), "{text}");
        for forbidden in [
            "Location",
            "evil.example",
            "/next",
            "secret",
            "secret%09more",
            "hidden",
            "hidden%40example.com",
            "hidden@example.com",
            "echoed",
        ] {
            assert!(!text.contains(forbidden), "{forbidden}: {text}");
        }
        assert_eq!(server.request_count(), 1, "SendMail must not retry/follow");
    }

    // ------------------------------------------------------------------
    // P8b S/MIME 发信测试
    // ------------------------------------------------------------------

    use crate::wbxml::tokens::PAGE_RESOLVE_RECIPIENTS;
    use crate::wbxml::{encode, WbxmlNode};
    use base64::Engine;
    use std::process::Command as ProcessCommand;

    /// 探测 OpenSSL 版本与 `req -not_before/-not_after` 能力（需要 OpenSSL 3.5+/4.x）。
    /// 不满足时相关测试跳过并打印，而不是失败。
    fn openssl_available() -> bool {
        let Ok(version) = ProcessCommand::new("openssl").arg("version").output() else {
            return false;
        };
        if !version.status.success() {
            return false;
        }
        let version_text = String::from_utf8_lossy(&version.stdout);
        if version_text.contains("LibreSSL") || !version_text.contains("OpenSSL") {
            return false;
        }
        let Some(version_token) = version_text.split_whitespace().nth(1) else {
            return false;
        };
        let mut parts = version_token.split('.');
        let major: u32 = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
        let minor: u32 = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
        if major < 3 || (major == 3 && minor < 5) {
            return false;
        }
        let Ok(help) = ProcessCommand::new("openssl")
            .args(["req", "-help"])
            .output()
        else {
            return false;
        };
        let mut help_text = String::from_utf8_lossy(&help.stdout).into_owned();
        help_text.push_str(&String::from_utf8_lossy(&help.stderr));
        help_text.contains("-not_before") && help_text.contains("-not_after")
    }

    fn run_openssl_in(dir: &Path, args: &[&str], env: &[(&str, &str)]) {
        let mut command = ProcessCommand::new("openssl");
        command.args(args).current_dir(dir);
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

    struct TestIdentity {
        cert_der: Vec<u8>,
        cert_pem: PathBuf,
        key_pem: PathBuf,
        pfx: Option<PathBuf>,
    }

    fn gen_identity(
        dir: &Path,
        name: &str,
        email: &str,
        pfx_password: Option<&str>,
    ) -> TestIdentity {
        let key_pem = dir.join(format!("{name}.key"));
        let cert_pem = dir.join(format!("{name}.pem"));
        let der_path = dir.join(format!("{name}.der"));
        let subject = format!("/CN={name}/emailAddress={email}");
        run_openssl_in(
            dir,
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                &key_pem.to_string_lossy(),
                "-out",
                &cert_pem.to_string_lossy(),
                "-subj",
                &subject,
                "-addext",
                &format!("subjectAltName=email:{email}"),
                "-addext",
                "extendedKeyUsage=emailProtection",
                "-addext",
                "keyUsage=digitalSignature,keyEncipherment",
                "-not_before",
                "20250101000000Z",
                "-not_after",
                "20300101000000Z",
            ],
            &[],
        );
        run_openssl_in(
            dir,
            &[
                "x509",
                "-in",
                &cert_pem.to_string_lossy(),
                "-outform",
                "DER",
                "-out",
                &der_path.to_string_lossy(),
            ],
            &[],
        );
        let cert_der = fs::read(&der_path).expect("read identity DER");
        let pfx = pfx_password.map(|secret| {
            let pfx_path = dir.join(format!("{name}.p12"));
            run_openssl_in(
                dir,
                &[
                    "pkcs12",
                    "-export",
                    "-out",
                    &pfx_path.to_string_lossy(),
                    "-inkey",
                    &key_pem.to_string_lossy(),
                    "-in",
                    &cert_pem.to_string_lossy(),
                    "-passout",
                    "env:TEST_PFX_PW",
                ],
                &[("TEST_PFX_PW", secret)],
            );
            pfx_path
        });
        TestIdentity {
            cert_der,
            cert_pem,
            key_pem,
            pfx,
        }
    }

    fn resolve_response_fixture(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut children = vec![WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "1")];
        for (email, der) in entries {
            let b64 = base64::engine::general_purpose::STANDARD.encode(der);
            let recipient = WbxmlNode::with_children(
                PAGE_RESOLVE_RECIPIENTS,
                "Recipient",
                vec![
                    WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Type", "1"),
                    WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "DisplayName", "Test"),
                    WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "EmailAddress", *email),
                    WbxmlNode::with_children(
                        PAGE_RESOLVE_RECIPIENTS,
                        "Certificates",
                        vec![
                            WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "1"),
                            WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "CertificateCount", "1"),
                            WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Certificate", b64),
                        ],
                    ),
                ],
            );
            children.push(WbxmlNode::with_children(
                PAGE_RESOLVE_RECIPIENTS,
                "Response",
                vec![
                    WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "To", *email),
                    WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "1"),
                    recipient,
                ],
            ));
        }
        encode(&WbxmlNode::with_children(
            PAGE_RESOLVE_RECIPIENTS,
            "ResolveRecipients",
            children,
        ))
        .expect("encode resolve response")
    }

    struct MockCommandTransport {
        responses: RefCell<Vec<Result<Vec<u8>>>>,
        requests: RefCell<Vec<(String, Vec<u8>, bool)>>,
    }

    impl MockCommandTransport {
        fn new(responses: Vec<Result<Vec<u8>>>) -> Self {
            Self {
                responses: RefCell::new(responses),
                requests: RefCell::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<(String, Vec<u8>, bool)> {
            self.requests.borrow().clone()
        }
    }

    impl CommandTransport for MockCommandTransport {
        fn post(&self, cmd: &str, body: &[u8], idempotent: bool) -> Result<Vec<u8>> {
            self.requests
                .borrow_mut()
                .push((cmd.to_string(), body.to_vec(), idempotent));
            let mut responses = self.responses.borrow_mut();
            if responses.is_empty() {
                Ok(Vec::new())
            } else {
                responses.remove(0)
            }
        }
    }

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-22T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn missing_cert_error_redacts_hidden_bcc_from_reason_text() {
        let params = SendParams {
            from: "alice@example.com".to_string(),
            to: vec!["bob@example.com".to_string()],
            cc: Vec::new(),
            bcc: vec!["Hidden-Bcc@Example.com".to_string()],
            subject: "s".to_string(),
            body: "b".to_string(),
            html: false,
            attachments: Vec::new(),
            in_reply_to: None,
            references: Vec::new(),
        };
        let outcome = CertLookupOutcome {
            requested: Vec::new(),
            found: Vec::new(),
            missing: vec![
                crate::service::certs::MissingCert {
                    email: "bob@example.com".to_string(),
                    reason: "certificate email addresses [x@example.com] do not match recipient"
                        .to_string(),
                },
                crate::service::certs::MissingCert {
                    email: "hidden-bcc@example.com".to_string(),
                    reason: "GAL lookup for hidden-bcc@example.com / HIDDEN-BCC@EXAMPLE.COM failed"
                        .to_string(),
                },
            ],
        };
        let err = missing_cert_error(&outcome, &params).to_string();
        assert!(err.contains("bob@example.com"), "{err}");
        assert!(err.contains("bcc recipient"), "{err}");
        assert!(err.contains("[redacted]"), "{err}");
        assert!(
            !err.to_ascii_lowercase().contains("hidden-bcc@example.com"),
            "{err}"
        );
    }

    fn smime_pfx_config(pfx: &Path) -> SmimeConfig {
        SmimeConfig {
            pfx_path: Some(pfx.to_path_buf()),
            pfx_password_env: Some("EAS_TEST_SEND_PFX_PW".to_string()),
            ca_file: None,
            default_mode: None,
            cert_thumbprint: None,
        }
    }

    fn decode_outer_payload(raw: &[u8]) -> Vec<u8> {
        let header_end = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("header/body separator")
            + 4;
        let body: Vec<u8> = raw[header_end..]
            .iter()
            .copied()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(body)
            .expect("base64 payload")
    }

    fn header_value(raw: &[u8], name: &str) -> Option<String> {
        mime::parse_headers(raw)
            .into_iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }

    fn cms_decrypt(
        dir: &Path,
        p7m_path: &Path,
        cert_pem: &Path,
        key_pem: &Path,
        out: &str,
    ) -> Vec<u8> {
        run_openssl_in(
            dir,
            &[
                "cms",
                "-decrypt",
                "-binary",
                "-inform",
                "DER",
                "-in",
                &p7m_path.to_string_lossy(),
                "-recip",
                &cert_pem.to_string_lossy(),
                "-inkey",
                &key_pem.to_string_lossy(),
                "-out",
                out,
            ],
            &[],
        );
        fs::read(dir.join(out)).expect("read decrypted output")
    }

    fn cms_verify(dir: &Path, der_path: &Path, out: &str) -> Vec<u8> {
        run_openssl_in(
            dir,
            &[
                "cms",
                "-verify",
                "-binary",
                "-inform",
                "DER",
                "-noverify",
                "-in",
                &der_path.to_string_lossy(),
                "-out",
                out,
            ],
            &[],
        );
        fs::read(dir.join(out)).expect("read verified output")
    }

    #[test]
    fn resolve_send_mode_flags_override_config_default() {
        let config = SmimeConfig {
            default_mode: Some(SignMode::Encrypt),
            ..SmimeConfig::default()
        };
        assert_eq!(resolve_send_mode(false, false, &config), SignMode::Encrypt);
        assert_eq!(resolve_send_mode(true, false, &config), SignMode::Sign);
        assert_eq!(resolve_send_mode(false, true, &config), SignMode::Encrypt);
        assert_eq!(
            resolve_send_mode(true, true, &config),
            SignMode::SignEncrypt
        );
        assert_eq!(
            resolve_send_mode(false, false, &SmimeConfig::default()),
            SignMode::Plain
        );
    }

    #[test]
    fn threading_headers_flow_through_send_params_and_plain_and_outer_smime() {
        let mut params = base_params();
        params.in_reply_to = Some("<orig@example.com>".to_string());
        params.references = vec![
            "<r1@example.com>".to_string(),
            "<orig@example.com>".to_string(),
        ];
        let prepared = build_outgoing(&params).expect("build");
        assert_eq!(
            header_value(&prepared.raw_mime, "In-Reply-To").as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(
            header_value(&prepared.raw_mime, "References").as_deref(),
            Some("<r1@example.com> <orig@example.com>")
        );
        let dry = dry_run(&params).expect("dry run");
        assert_eq!(
            header_value(&dry.raw_mime, "In-Reply-To").as_deref(),
            Some("<orig@example.com>")
        );
        let transport = MockRawTransport::new();
        let sent = send_message(&transport, &params, true).expect("send");
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, sent.raw_mime);
        assert_eq!(
            header_value(&calls[0].0, "References").as_deref(),
            Some("<r1@example.com> <orig@example.com>")
        );
        let secure = dry_run_secure(&params, SignMode::Sign).expect("secure dry run");
        assert_eq!(
            header_value(&secure.raw_mime, "In-Reply-To").as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(
            header_value(&secure.raw_mime, "References").as_deref(),
            Some("<r1@example.com> <orig@example.com>")
        );
        // 无线程头时不写 In-Reply-To / References。
        let plain = base_params();
        let raw = build_outgoing(&plain).expect("plain build").raw_mime;
        assert!(header_value(&raw, "In-Reply-To").is_none());
        assert!(header_value(&raw, "References").is_none());
    }

    #[test]
    fn dry_run_secure_builds_outer_smime_headers_without_touching_pfx_or_network() {
        let mut params = base_params();
        params.bcc = vec!["hidden@example.com".to_string()];
        params.subject = "中文主题".to_string();
        let prepared = dry_run_secure(&params, SignMode::SignEncrypt).expect("dry run secure");
        assert_crlf_only(&prepared.raw_mime);
        let content_type = header_value(&prepared.raw_mime, "Content-Type").unwrap();
        assert_eq!(
            content_type,
            "application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\""
        );
        assert_eq!(
            header_value(&prepared.raw_mime, "Content-Disposition").as_deref(),
            Some("attachment; filename=\"smime.p7m\"")
        );
        assert_eq!(
            header_value(&prepared.raw_mime, "Content-Transfer-Encoding").as_deref(),
            Some("base64")
        );
        // 外层提交给服务器的 MIME 仍包含 Bcc 头供路由（CLI 输出由 main 脱敏）。
        assert_eq!(
            header_value(&prepared.raw_mime, "Bcc").as_deref(),
            Some("<hidden@example.com>")
        );

        let sign_preview = dry_run_secure(&params, SignMode::Sign).expect("sign preview");
        assert_eq!(
            header_value(&sign_preview.raw_mime, "Content-Type").as_deref(),
            Some("application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"")
        );
        assert_eq!(
            header_value(&sign_preview.raw_mime, "Content-Disposition").as_deref(),
            Some("attachment; filename=\"smime.p7s\"")
        );
    }

    #[test]
    fn send_secure_sign_only_produces_verifiable_signed_message_without_cert_lookup() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("sign_only");
        let secret = "test-only-sign-pfx-pass";
        let alice = gen_identity(
            Path::new(&dir.path),
            "alice",
            "alice@example.com",
            Some(secret),
        );
        let pfx = alice.pfx.clone().unwrap();
        let store = Store::open(&dir.join("eas.db")).expect("open store");
        let params = SendParams {
            from: "alice@example.com".to_string(),
            to: vec!["bob@example.com".to_string()],
            cc: Vec::new(),
            bcc: vec!["hidden@example.com".to_string()],
            subject: "中文主题 签名".to_string(),
            body: "hello from rust".to_string(),
            html: false,
            attachments: Vec::new(),
            in_reply_to: Some("<orig-sign@example.com>".to_string()),
            references: vec![
                "<r1-sign@example.com>".to_string(),
                "<orig-sign@example.com>".to_string(),
            ],
        };
        let command_transport = MockCommandTransport::new(vec![]);
        let raw_transport = MockRawTransport::new();
        let runner = smime::SystemRunner;
        let prepared = send_secure_message(
            &command_transport,
            &raw_transport,
            &store,
            &runner,
            &params,
            SignMode::Sign,
            &smime_pfx_config(&pfx),
            Some(secret),
            fixed_now(),
            true,
        )
        .expect("sign only send");
        // 只签名不需要收件人证书，不发 ResolveRecipients。
        assert!(command_transport.requests().is_empty());
        let calls = raw_transport.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].1, "save_in_sent_items forwarded");
        assert_eq!(calls[0].0, prepared.raw_mime);
        assert_crlf_only(&calls[0].0);
        assert_eq!(
            header_value(&calls[0].0, "Content-Type").as_deref(),
            Some("application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"")
        );
        assert_eq!(
            header_value(&calls[0].0, "Content-Disposition").as_deref(),
            Some("attachment; filename=\"smime.p7s\"")
        );
        assert_eq!(
            header_value(&calls[0].0, "Content-Transfer-Encoding").as_deref(),
            Some("base64")
        );
        assert!(header_value(&calls[0].0, "Subject")
            .unwrap()
            .starts_with("=?utf-8?"));
        assert!(header_value(&calls[0].0, "Bcc").is_some());
        assert_eq!(
            header_value(&calls[0].0, "In-Reply-To").as_deref(),
            Some("<orig-sign@example.com>")
        );
        assert_eq!(
            header_value(&calls[0].0, "References").as_deref(),
            Some("<r1-sign@example.com> <orig-sign@example.com>")
        );

        let signed_der = decode_outer_payload(&calls[0].0);
        let signed_path = dir.join("signed.p7s");
        fs::write(&signed_path, &signed_der).unwrap();
        let verified = cms_verify(Path::new(&dir.path), &signed_path, "verified.eml");
        let text = String::from_utf8_lossy(&verified);
        assert!(text.contains("hello from rust"), "verified={text}");
        assert!(text.contains("To: <bob@example.com>"), "verified={text}");
        assert!(
            !text.contains("hidden@example.com"),
            "inner MIME must not leak Bcc"
        );
        assert!(
            text.contains("In-Reply-To: <orig-sign@example.com>"),
            "verified inner MIME must keep threading headers: {text}"
        );
        assert!(
            text.contains("References: <r1-sign@example.com> <orig-sign@example.com>"),
            "verified inner MIME must keep References: {text}"
        );
    }

    #[test]
    fn send_secure_encrypt_only_uses_lookup_and_preserves_content() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("encrypt_only");
        let base = Path::new(&dir.path);
        let alice = gen_identity(base, "alice", "alice@example.com", None);
        let bob = gen_identity(base, "bob", "bob@example.com", None);
        let response = resolve_response_fixture(&[
            ("alice@example.com", &alice.cert_der),
            ("bob@example.com", &bob.cert_der),
        ]);
        let command_transport = MockCommandTransport::new(vec![Ok(response)]);
        let raw_transport = MockRawTransport::new();
        let store = Store::open(&dir.join("eas.db")).expect("open store");
        let params = SendParams {
            from: "alice@example.com".to_string(),
            to: vec!["bob@example.com".to_string()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "encrypt only".to_string(),
            body: "secret body".to_string(),
            html: false,
            attachments: Vec::new(),
            in_reply_to: None,
            references: Vec::new(),
        };
        let runner = smime::SystemRunner;
        let prepared = send_secure_message(
            &command_transport,
            &raw_transport,
            &store,
            &runner,
            &params,
            SignMode::Encrypt,
            &SmimeConfig::default(),
            None,
            fixed_now(),
            false,
        )
        .expect("encrypt only send");
        let requests = command_transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "ResolveRecipients");
        assert!(requests[0].2);
        let calls = raw_transport.calls();
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].1, "save_in_sent_items=false forwarded");
        assert_eq!(calls[0].0, prepared.raw_mime);
        assert_eq!(
            header_value(&calls[0].0, "Content-Type").as_deref(),
            Some("application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"")
        );
        let encrypted_der = decode_outer_payload(&calls[0].0);
        let p7m_path = dir.join("msg.p7m");
        fs::write(&p7m_path, &encrypted_der).unwrap();
        let decrypted = cms_decrypt(
            base,
            &p7m_path,
            &bob.cert_pem,
            &bob.key_pem,
            "decrypted.eml",
        );
        let text = String::from_utf8_lossy(&decrypted);
        assert!(text.contains("secret body"), "decrypted={text}");
        assert!(text.contains("To: <bob@example.com>"), "decrypted={text}");
        // 未签名：解密内容直接是明文 MIME，不是 signedData DER（以 utf-8 MIME 头开头）。
        assert!(text.starts_with("From:"), "decrypted={text}");
        assert_eq!(
            store
                .cert_cache_for_email("alice@example.com")
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store.cert_cache_for_email("bob@example.com").unwrap().len(),
            1
        );
    }

    #[test]
    fn send_secure_sign_encrypt_roundtrip_with_attachment_chinese_subject_html_and_bcc() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("sign_encrypt");
        let base = Path::new(&dir.path);
        let secret = "test-only-sign-encrypt-pass";
        let alice = gen_identity(base, "alice", "alice@example.com", Some(secret));
        let bob = gen_identity(base, "bob", "bob@example.com", None);
        let carol = gen_identity(base, "carol", "carol@example.com", None);
        let pfx = alice.pfx.clone().unwrap();
        let attachment = dir.join("报告.txt");
        fs::write(&attachment, "attachment bytes 附件".as_bytes()).unwrap();
        let params = SendParams {
            from: "alice@example.com".to_string(),
            to: vec!["bob@example.com".to_string()],
            cc: Vec::new(),
            bcc: vec!["carol@example.com".to_string()],
            subject: "中文主题 S/MIME 测试".to_string(),
            body: "这是正文 body".to_string(),
            html: true,
            attachments: vec![attachment],
            in_reply_to: None,
            references: Vec::new(),
        };
        // 故意乱序返回，验证按 To/EmailAddress 匹配。
        let response = resolve_response_fixture(&[
            ("carol@example.com", &carol.cert_der),
            ("alice@example.com", &alice.cert_der),
            ("bob@example.com", &bob.cert_der),
        ]);
        let command_transport = MockCommandTransport::new(vec![Ok(response)]);
        let raw_transport = MockRawTransport::new();
        let store = Store::open(&dir.join("eas.db")).expect("open store");
        let runner = smime::SystemRunner;
        let prepared = send_secure_message(
            &command_transport,
            &raw_transport,
            &store,
            &runner,
            &params,
            SignMode::SignEncrypt,
            &smime_pfx_config(&pfx),
            Some(secret),
            fixed_now(),
            true,
        )
        .expect("sign+encrypt send");

        let requests = command_transport.requests();
        assert_eq!(requests.len(), 1);
        let nodes = crate::wbxml::decode(&requests[0].1).expect("decode resolve request");
        let tos: Vec<_> = nodes[0]
            .children
            .iter()
            .filter(|node| node.name == Some("To"))
            .map(|node| node.text_value().unwrap().to_string())
            .collect();
        assert_eq!(
            tos,
            vec!["bob@example.com", "carol@example.com", "alice@example.com"]
        );

        let calls = raw_transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, prepared.raw_mime);
        assert_crlf_only(&calls[0].0);
        assert_eq!(
            header_value(&calls[0].0, "Content-Type").as_deref(),
            Some("application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"")
        );
        assert_eq!(
            header_value(&calls[0].0, "Content-Disposition").as_deref(),
            Some("attachment; filename=\"smime.p7m\"")
        );
        assert_eq!(
            header_value(&calls[0].0, "Content-Transfer-Encoding").as_deref(),
            Some("base64")
        );
        assert!(header_value(&calls[0].0, "Date").is_some());
        assert!(header_value(&calls[0].0, "Message-ID").is_some());
        assert!(header_value(&calls[0].0, "Subject")
            .unwrap()
            .starts_with("=?utf-8?"));
        // 外层 MIME 必须带 Bcc 供 EAS 服务器路由。
        assert_eq!(
            header_value(&calls[0].0, "Bcc").as_deref(),
            Some("<carol@example.com>")
        );

        let encrypted_der = decode_outer_payload(&calls[0].0);
        let p7m_path = dir.join("msg.p7m");
        fs::write(&p7m_path, &encrypted_der).unwrap();

        // 主收件人、Bcc 收件人、发件人自己都能用自己的私钥解密（证明三者都在 CMS recipient 列表）。
        for (identity, out_name) in [
            (&bob, "bob.dec"),
            (&carol, "carol.dec"),
            (&alice, "alice.dec"),
        ] {
            let signed_der = cms_decrypt(
                base,
                &p7m_path,
                &identity.cert_pem,
                &identity.key_pem,
                out_name,
            );
            let signed_name = format!("{out_name}.p7s");
            let signed_path = dir.join(&signed_name);
            fs::write(&signed_path, &signed_der).unwrap();
            let verified = cms_verify(base, &signed_path, &format!("{out_name}.eml"));
            let text = String::from_utf8_lossy(&verified);
            assert!(text.contains("To: <bob@example.com>"), "verified={text}");
            assert!(text.contains("text/html; charset=utf-8"), "verified={text}");
            // 中文正文与附件名按 RFC 2047 / base64 编码。
            assert!(text.contains("text/html; charset=utf-8"), "verified={text}");
            assert!(text.contains("6L+Z5piv5q2j5paHIGJvZHk="), "verified={text}");
            assert!(text.contains("multipart/mixed"), "verified={text}");
            assert!(text.contains("5oql5ZGKLnR4dA=="), "verified={text}");
            assert!(text.starts_with("From:"), "verified={text}");
            // 内层 MIME 不泄露 Bcc 地址。
            assert!(
                !text.contains("carol@example.com"),
                "inner MIME must not contain Bcc address: {text}"
            );
        }
    }

    #[test]
    fn send_secure_missing_or_invalid_certificate_errors_and_never_sends() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("missing_cert");
        let base = Path::new(&dir.path);
        let secret = "test-only-missing-cert-pass";
        let alice = gen_identity(base, "alice", "alice@example.com", Some(secret));
        let wrong = gen_identity(base, "wrong", "someone-else@example.com", None);
        let store = Store::open(&dir.join("eas.db")).expect("open store");
        let params = SendParams {
            from: "alice@example.com".to_string(),
            to: vec!["bob@example.com".to_string()],
            cc: Vec::new(),
            bcc: vec!["hidden-bcc@example.com".to_string()],
            subject: "s".to_string(),
            body: "b".to_string(),
            html: false,
            attachments: Vec::new(),
            in_reply_to: None,
            references: Vec::new(),
        };
        let runner = smime::SystemRunner;

        // 缺少 bob 与 bcc 的证书：错误列出 bob + 隐藏 bcc（不泄露 Bcc 地址），不发送、不签名。
        let response = resolve_response_fixture(&[("alice@example.com", &alice.cert_der)]);
        let command_transport = MockCommandTransport::new(vec![Ok(response)]);
        let raw_transport = MockRawTransport::new();
        let err = send_secure_message(
            &command_transport,
            &raw_transport,
            &store,
            &runner,
            &params,
            SignMode::SignEncrypt,
            &smime_pfx_config(&dir.join("does-not-exist.p12")),
            Some(secret),
            fixed_now(),
            true,
        )
        .expect_err("missing certs");
        assert!(matches!(err, Error::InvalidInput(_)), "err={err:?}");
        let message = err.to_string();
        assert!(message.contains("bob@example.com"), "message={message}");
        assert!(
            !message.contains("hidden-bcc@example.com"),
            "must mask bcc: {message}"
        );
        assert!(message.contains("bcc recipient"), "message={message}");
        assert!(
            message.contains("no ResolveRecipients response"),
            "message={message}"
        );
        assert!(raw_transport.calls().is_empty());

        // invalid cert：返回给 bob 的证书 email 不匹配 → 报错包含原因，不发送。
        let store2 = Store::open(&dir.join("eas2.db")).expect("open store 2");
        let response = resolve_response_fixture(&[
            ("alice@example.com", &alice.cert_der),
            ("bob@example.com", &wrong.cert_der),
        ]);
        let command_transport = MockCommandTransport::new(vec![Ok(response)]);
        let raw_transport = MockRawTransport::new();
        let mut params2 = params.clone();
        params2.bcc.clear();
        let err = send_secure_message(
            &command_transport,
            &raw_transport,
            &store2,
            &runner,
            &params2,
            SignMode::Encrypt,
            &SmimeConfig::default(),
            None,
            fixed_now(),
            true,
        )
        .expect_err("invalid cert");
        let message = err.to_string();
        assert!(message.contains("bob@example.com"), "message={message}");
        assert!(message.contains("do not match"), "message={message}");
        assert!(raw_transport.calls().is_empty());

        // 隐藏 Bcc 地址收到 email 不匹配的证书：可见收件人仍列出，Bcc 地址被隐藏。
        let store3 = Store::open(&dir.join("eas3.db")).expect("open store 3");
        let response = resolve_response_fixture(&[
            ("alice@example.com", &alice.cert_der),
            ("bob@example.com", &wrong.cert_der),
            ("hidden-bcc@example.com", &wrong.cert_der),
        ]);
        let command_transport = MockCommandTransport::new(vec![Ok(response)]);
        let raw_transport = MockRawTransport::new();
        let err = send_secure_message(
            &command_transport,
            &raw_transport,
            &store3,
            &runner,
            &params,
            SignMode::Encrypt,
            &SmimeConfig::default(),
            None,
            fixed_now(),
            true,
        )
        .expect_err("invalid cert for visible and hidden bcc");
        assert!(matches!(err, Error::InvalidInput(_)), "err={err:?}");
        let message = err.to_string();
        assert!(message.contains("bob@example.com"), "message={message}");
        assert!(
            !message.contains("hidden-bcc@example.com"),
            "must mask bcc: {message}"
        );
        assert!(message.contains("bcc recipient"), "message={message}");
        assert!(message.contains("do not match"), "message={message}");
        assert!(raw_transport.calls().is_empty());
        // pfx 不存在的 sign-only 错误：给出配置提示。
        let empty_transport = MockCommandTransport::new(vec![]);
        let raw_transport = MockRawTransport::new();
        let err = send_secure_message(
            &empty_transport,
            &raw_transport,
            &store,
            &runner,
            &params2,
            SignMode::Sign,
            &SmimeConfig::default(),
            None,
            fixed_now(),
            true,
        )
        .expect_err("no pfx configured");
        assert!(matches!(err, Error::Config(_)), "err={err:?}");
        #[cfg(windows)]
        assert!(err.to_string().contains("cert_thumbprint"), "err={err}");
        #[cfg(not(windows))]
        assert!(err.to_string().contains("pfx_path"), "err={err}");
        assert!(raw_transport.calls().is_empty());
    }

    #[test]
    fn send_secure_pfx_password_missing_or_wrong_is_sanitized_and_does_not_send() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("bad_pfx_pw");
        let base = Path::new(&dir.path);
        let secret = "test-only-real-pfx-pass";
        let alice = gen_identity(base, "alice", "alice@example.com", Some(secret));
        let pfx = alice.pfx.clone().unwrap();
        let store = Store::open(&dir.join("eas.db")).expect("open store");
        let params = SendParams {
            from: "alice@example.com".to_string(),
            to: vec!["bob@example.com".to_string()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "s".to_string(),
            body: "b".to_string(),
            html: false,
            attachments: Vec::new(),
            in_reply_to: None,
            references: Vec::new(),
        };
        let command_transport = MockCommandTransport::new(vec![]);
        let raw_transport = MockRawTransport::new();
        let runner = smime::SystemRunner;
        let env_name = "EAS_TEST_SEND_PFX_MISSING_ENV_XYZ";
        std::env::remove_var(env_name);
        let mut config = smime_pfx_config(&pfx);
        config.pfx_password_env = Some(env_name.to_string());
        let err = send_secure_message(
            &command_transport,
            &raw_transport,
            &store,
            &runner,
            &params,
            SignMode::Sign,
            &config,
            None,
            fixed_now(),
            true,
        )
        .expect_err("missing pfx password");
        assert!(matches!(err, Error::Config(_)), "err={err:?}");
        assert!(err.to_string().contains(env_name), "err={err}");
        assert!(!err.to_string().contains(secret));
        assert!(raw_transport.calls().is_empty());

        let wrong = "definitely-wrong-pfx-secret-value";
        let err = send_secure_message(
            &command_transport,
            &raw_transport,
            &store,
            &runner,
            &params,
            SignMode::Sign,
            &smime_pfx_config(&pfx),
            Some(wrong),
            fixed_now(),
            true,
        )
        .expect_err("wrong pfx password");
        assert!(matches!(err, Error::Protocol(_)), "err={err:?}");
        assert!(!err.to_string().contains(wrong), "err={err}");
        assert!(raw_transport.calls().is_empty());
    }

    #[test]
    fn hidden_bcc_redaction_respects_email_boundaries_and_case() {
        let hidden: HashSet<String> = ["hidden@example.com".to_string()].into_iter().collect();
        let input = "hidden@example.com prefixhidden@example.com x.hidden@example.com \
                     hidden@example.com.evil hidden@example.com-extra hidden@example.com_extra \
                     <HIDDEN@EXAMPLE.COM>, \"hidden@example.com\" \
                     GAL lookup hidden@example.com. GAL lookup 'hidden@example.com' \
                     GAL lookup *hidden@example.com* GAL lookup /hidden@example.com \
                     (hidden@example.com), .hidden@example.com";
        let redacted = redact_hidden_bcc_reason(input, &hidden);
        assert_eq!(
            redacted,
            "[redacted] prefixhidden@example.com x.hidden@example.com \
             hidden@example.com.evil hidden@example.com-extra hidden@example.com_extra \
             <[redacted]>, \"[redacted]\" \
             GAL lookup [redacted]. GAL lookup '[redacted]' \
             GAL lookup *[redacted]* GAL lookup /[redacted] \
             ([redacted]), .[redacted]"
        );
        // 句末点号后的标点/结尾仍视为分隔符，不能把整个句子漏掉。
        assert_eq!(
            redact_hidden_bcc_reason("lookup hidden@example.com.", &hidden),
            "lookup [redacted]."
        );
        assert_eq!(
            redact_hidden_bcc_reason("hidden@example.com.", &hidden),
            "[redacted]."
        );
        // 多个隐藏地址同时处理，不因前一个替换影响后一个边界判断。
        let hidden: HashSet<String> =
            ["one@example.com".to_string(), "two@example.com".to_string()]
                .into_iter()
                .collect();
        assert_eq!(
            redact_hidden_bcc_reason("one@example.com,two@example.com;one@example.com", &hidden),
            "[redacted],[redacted];[redacted]"
        );
    }

    #[test]
    fn missing_cert_error_redacts_hidden_bcc_in_visible_reason_but_keeps_traps() {
        let params = SendParams {
            from: "alice@example.com".to_string(),
            to: vec!["visible@example.com".to_string()],
            cc: Vec::new(),
            bcc: vec!["Hidden@Example.com".to_string()],
            subject: "s".to_string(),
            body: "b".to_string(),
            html: false,
            attachments: Vec::new(),
            in_reply_to: None,
            references: Vec::new(),
        };
        let outcome = CertLookupOutcome {
            requested: Vec::new(),
            found: Vec::new(),
            missing: vec![
                crate::service::certs::MissingCert {
                    email: "visible@example.com".to_string(),
                    reason: "cert candidates [visible@example.com] include hidden@example.com; \
                             traps prefixhidden@example.com hidden@example.com.evil \
                             HIDDEN@EXAMPLE.COM visible@example.com; \
                             GAL lookup hidden@example.com.; GAL lookup 'hidden@example.com'; \
                             GAL lookup *hidden@example.com*; GAL lookup /hidden@example.com"
                        .to_string(),
                },
                crate::service::certs::MissingCert {
                    email: "hidden@example.com".to_string(),
                    reason: "GAL lookup hidden@example.com failed".to_string(),
                },
            ],
        };
        let err = missing_cert_error(&outcome, &params).to_string();
        assert!(err.contains("visible@example.com"), "{err}");
        assert!(err.contains("prefixhidden@example.com"), "{err}");
        assert!(err.contains("hidden@example.com.evil"), "{err}");
        assert!(err.contains("bcc recipient"), "{err}");
        assert_eq!(err.matches("[redacted]").count(), 7, "{err}");
        assert!(err.contains("GAL lookup [redacted]."), "{err}");
        assert!(err.contains("GAL lookup '[redacted]'"), "{err}");
        assert!(err.contains("GAL lookup *[redacted]*"), "{err}");
        assert!(err.contains("GAL lookup /[redacted]"), "{err}");
        assert!(!err.contains("include hidden@example.com"), "{err}");
        assert!(!err.contains("lookup hidden@example.com"), "{err}");
        assert!(!err.contains("HIDDEN@EXAMPLE.COM"), "{err}");
        assert!(!err.contains(": hidden@example.com"), "{err}");
    }

    #[test]
    fn missing_cert_error_keeps_shared_cc_bcc_visible() {
        let params = SendParams {
            from: "alice@example.com".to_string(),
            to: vec!["visible@example.com".to_string()],
            cc: vec!["shared@example.com".to_string()],
            bcc: vec!["SHARED@Example.com".to_string()],
            subject: "s".to_string(),
            body: "b".to_string(),
            html: false,
            attachments: Vec::new(),
            in_reply_to: None,
            references: Vec::new(),
        };
        let outcome = CertLookupOutcome {
            requested: Vec::new(),
            found: Vec::new(),
            missing: vec![crate::service::certs::MissingCert {
                email: "shared@example.com".to_string(),
                reason: "no certificate for shared@example.com in GAL".to_string(),
            }],
        };
        let err = missing_cert_error(&outcome, &params).to_string();
        assert!(
            err.contains("shared@example.com: no certificate for shared@example.com in GAL"),
            "{err}"
        );
        assert!(!err.contains("[redacted]"), "{err}");
        assert!(!err.contains("bcc recipient"), "{err}");
    }

    #[test]
    fn gal_direct_transport_error_redacts_hidden_bcc_and_preserves_traps() {
        let dir = TempDir::new("gal_direct_error");
        let store = Store::open(&dir.join("eas.db")).expect("open store");
        let params = SendParams {
            from: "alice@example.com".to_string(),
            to: vec!["visible@example.com".to_string()],
            cc: Vec::new(),
            bcc: vec!["hidden-bcc@example.com".to_string()],
            subject: "s".to_string(),
            body: "b".to_string(),
            html: false,
            attachments: Vec::new(),
            in_reply_to: None,
            references: Vec::new(),
        };
        let transport = MockCommandTransport::new(vec![Err(Error::Network(
            "GAL request failed for hidden-bcc@example.com; candidates \
             prefixhidden-bcc@example.com hidden-bcc@example.com.evil HIDDEN-BCC@EXAMPLE.COM"
                .to_string(),
        ))]);
        let raw = MockRawTransport::new();
        let runner = smime::SystemRunner;
        let err = send_secure_message(
            &transport,
            &raw,
            &store,
            &runner,
            &params,
            SignMode::Encrypt,
            &SmimeConfig::default(),
            None,
            fixed_now(),
            true,
        )
        .expect_err("direct GAL error");
        assert!(matches!(err, Error::Network(_)), "{err:?}");
        let message = err.to_string();
        assert!(
            message.contains(
                "GAL request failed for [redacted]; candidates \
                 prefixhidden-bcc@example.com hidden-bcc@example.com.evil [redacted]"
            ),
            "message={message}"
        );
        assert!(!message.contains("HIDDEN-BCC@EXAMPLE.COM"), "{message}");
        assert!(raw.calls().is_empty());
    }

    #[test]
    fn direct_certs_output_does_not_redact_recipient_emails() {
        let outcome = CertLookupOutcome {
            requested: vec!["hidden-bcc@example.com".to_string()],
            found: Vec::new(),
            missing: vec![crate::service::certs::MissingCert {
                email: "hidden-bcc@example.com".to_string(),
                reason: "GAL lookup for hidden-bcc@example.com failed".to_string(),
            }],
        };
        let human = crate::render_certs_output(&outcome, false).expect("human certs");
        assert!(
            human.contains(
                "hidden-bcc@example.com\n  error: GAL lookup for hidden-bcc@example.com failed"
            ),
            "{human}"
        );
        assert!(!human.contains("[redacted]"), "{human}");
        let json = crate::render_certs_output(&outcome, true).expect("json certs");
        assert!(json.contains("\"hidden-bcc@example.com\""), "{json}");
        assert!(
            json.contains("GAL lookup for hidden-bcc@example.com failed"),
            "{json}"
        );
        assert!(!json.contains("[redacted]"), "{json}");
    }
}
