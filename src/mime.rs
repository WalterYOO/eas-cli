//! 发信 MIME 构建（DESIGN.md §4.3 SendMail / §7）。
//!
//! 纯函数：输入 [`OutgoingMail`] → RFC 5322 / MIME 字节流，统一 CRLF 行尾。
//! - 头：`From` / `To`（为空省略） / `Cc`（为空省略） / `Bcc`（为空省略） / `Subject`（RFC 2047 编码中文） /
//!   `Date`（RFC 2822，+0000） / `Message-ID`（`<...@from-domain>`，每次唯一） / `MIME-Version`；
//! - 正文：`text/plain; charset=utf-8`，`html == true` 时为 `text/html; charset=utf-8`；
//! - 附件：有附件时使用 `multipart/mixed`，每个附件强制 base64 + `Content-Disposition: attachment`；
//! - **Bcc 写入 MIME 头**：EAS 12.0 `SendMail` 只有 raw `message/rfc822`、没有独立信封参数，
//!   若不写 `Bcc` 头服务器无法路由 Bcc 收件人；因此 `OutgoingMail::bcc` 非空时会以与 To/Cc
//!   一致的地址格式写入 `Bcc` 头，由 EAS 服务器投递时按常规剥离。**用户可见输出**
//!   （`--dry-run` 摘要、`--json`、human 文本）不得展示 Bcc 地址，只报告 `bcc_count`；
//! - 头注入防护：`from`/`to`/`cc`/`bcc`/`subject`/附件文件名/附件 Content-Type 含 CR/LF/NUL
//!   或其他控制字符一律返回 [`Error::InvalidInput`]；地址与 Content-Type 做基本格式校验。

use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use chrono::{DateTime, FixedOffset, Utc};
use mail_builder::headers::address::Address;
use mail_builder::headers::content_type::ContentType;
use mail_builder::headers::date::Date;
use mail_builder::headers::message_id::MessageId;
use mail_builder::headers::raw::Raw;
use mail_builder::headers::HeaderType;
use mail_builder::mime::{BodyPart, MimePart};
use mail_builder::MessageBuilder;

use crate::error::{Error, Result};

/// MIME 附件输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MimeAttachment {
    /// 附件文件名（可含中文；由 mail-builder 做 RFC 2047 编码）。
    pub file_name: String,
    /// 显式 Content-Type；`None` 时按扩展名推断（未知扩展名用 `application/octet-stream`）。
    pub content_type: Option<String>,
    /// 附件原始字节（逐字节写入 base64 内容）。
    pub data: Vec<u8>,
    /// 是否为内联附件（`Content-Disposition: inline` + related 结构）。
    pub is_inline: bool,
    /// 内联附件的 Content-ID（不含或包含尖括号均可）。
    pub content_id: Option<String>,
}

/// 待构建的邮件内容。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OutgoingMail {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    /// 密送地址：EAS raw `SendMail` 无独立信封参数，因此会写入 MIME 的 `Bcc` 头供服务器路由；
    /// CLI 等用户可见输出只显示数量，不展示地址（见模块文档）。
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    /// `true` 时正文用 `text/html`，否则 `text/plain`。
    pub html: bool,
    pub attachments: Vec<MimeAttachment>,
    /// 回复线程头 `In-Reply-To`（canonical `<...>`）；`None` 不写该头。
    pub in_reply_to: Option<String>,
    /// 回复线程头 `References`（canonical `<...>` 列表）；空不写该头。
    pub references: Vec<String>,
}

/// MIME 头块最大字节数（入站解析，防超大/恶意头）。
pub const MAX_HEADER_BLOCK_BYTES: usize = 256 * 1024;
/// 入站 Message-ID token 内容长度上限（尖括号内字符数）。
pub const MAX_INBOUND_MESSAGE_ID_TOKEN_CHARS: usize = 998;
/// 出站 Message-ID token 内容长度上限（尖括号内字符数；预留给头名与折行）。
pub const MAX_OUTBOUND_MESSAGE_ID_TOKEN_CHARS: usize = 920;
/// 入站 `References` 最多保留的 token 数。
pub const MAX_REFERENCES_TOKENS: usize = 256;

static MESSAGE_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 用当前时间和新生成的 Message-ID 构建 raw MIME。
pub fn build_mail(mail: &OutgoingMail) -> Result<Vec<u8>> {
    let now = Utc::now().fixed_offset();
    let message_id = generate_message_id(&mail.from, now.timestamp());
    build_mail_at(mail, now, &message_id)
}

/// 构造草稿 MIME（Sync Add `Body.Type=4` 的完整 RFC 822 内容，CRLF 行尾）。
///
/// 与 [`build_mail`] 的差异：
/// - 允许 To/Cc 均为空、Subject 为空、正文为空（字段以 MIME 头/正文表达）；
/// - 永不写 `Bcc` 头（EAS Sync 不回传 Bcc，草稿无法往返；`mail.bcc` 非空时拒绝）；
/// - 仍校验 From/地址格式/头注入/附件。
pub fn build_draft_mail(mail: &OutgoingMail) -> Result<Vec<u8>> {
    if !mail.bcc.is_empty() {
        return Err(Error::InvalidInput(
            "draft MIME must not contain Bcc recipients (use `draft send --bcc` instead)"
                .to_string(),
        ));
    }
    let now = Utc::now().fixed_offset();
    let message_id = generate_message_id(&mail.from, now.timestamp());
    build_mail_at_with(mail, now, &message_id, false, true)
}

/// 使用调用方给定的 Date / Message-ID 构建 raw MIME（测试/确定性输出用；不经 CLI 暴露）。
fn build_mail_at(
    mail: &OutgoingMail,
    date: DateTime<FixedOffset>,
    message_id: &str,
) -> Result<Vec<u8>> {
    build_mail_at_with(mail, date, message_id, true, false)
}

fn build_mail_at_with(
    mail: &OutgoingMail,
    date: DateTime<FixedOffset>,
    message_id: &str,
    include_bcc: bool,
    allow_empty_recipients: bool,
) -> Result<Vec<u8>> {
    validate_mail_with(mail, allow_empty_recipients)?;
    let message_id_bare = normalize_message_id(message_id)?;

    let body_text = normalize_crlf(&mail.body);
    let body_part = text_body_part(
        if mail.html { "text/html" } else { "text/plain" },
        body_text,
    );
    let mut inline_parts = Vec::new();
    let mut regular_parts = Vec::new();
    for attachment in &mail.attachments {
        if attachment.is_inline {
            inline_parts.push(attachment_part(attachment));
        } else {
            regular_parts.push(attachment_part(attachment));
        }
    }
    let root = if inline_parts.is_empty() && regular_parts.is_empty() {
        body_part
    } else if inline_parts.is_empty() {
        let mut parts = Vec::with_capacity(regular_parts.len() + 1);
        parts.push(body_part);
        parts.extend(regular_parts);
        MimePart::new("multipart/mixed", parts)
    } else {
        let mut related_parts = Vec::with_capacity(inline_parts.len() + 1);
        related_parts.push(body_part);
        related_parts.extend(inline_parts);
        let related = MimePart::new("multipart/related", related_parts);
        if regular_parts.is_empty() {
            related
        } else {
            let mut parts = Vec::with_capacity(regular_parts.len() + 1);
            parts.push(related);
            parts.extend(regular_parts);
            MimePart::new("multipart/mixed", parts)
        }
    };

    let mut builder = MessageBuilder::new().from(mail.from.as_str());
    if !mail.to.is_empty() {
        builder = builder.to(address_list(&mail.to));
    }
    if !mail.cc.is_empty() {
        builder = builder.cc(address_list(&mail.cc));
    }
    if include_bcc && !mail.bcc.is_empty() {
        // EAS raw SendMail 没有信封参数：Bcc 必须写进 MIME 头才能由服务器路由；
        // 用户可见输出由调用方脱敏为仅数量（不打印地址）。
        builder = builder.bcc(address_list(&mail.bcc));
    }
    let references_value = (!mail.references.is_empty()).then(|| mail.references.join(" "));
    let mut builder = builder
        .subject(mail.subject.as_str())
        .date(Date::new(date.timestamp()))
        .message_id(MessageId::new(message_id_bare));
    if let Some(token) = mail.in_reply_to.as_deref() {
        builder = builder.header("In-Reply-To", HeaderType::from(Raw::new(token)));
    }
    if let Some(value) = references_value.as_deref() {
        builder = builder.header("References", HeaderType::from(Raw::new(value)));
    }
    let builder = builder.body(root);

    let raw = builder.write_to_vec()?;
    Ok(raw)
}

/// S/MIME 内层 MIME（签名/加密的内容）：与 [`build_mail`] 相同但**不写 `Bcc` 头**。
///
/// 外层提交给 EAS 的 MIME 仍带 `Bcc` 供服务器路由；内层（解密后所有收件人可见的内容）
/// 不暴露密送地址。若邮件只有 Bcc 收件人，内层仍可构建（仅外层带收件人）。
pub fn build_smime_inner_mail(mail: &OutgoingMail) -> Result<Vec<u8>> {
    let now = Utc::now().fixed_offset();
    let message_id = generate_message_id(&mail.from, now.timestamp());
    build_mail_at_with(mail, now, &message_id, false, false)
}

/// 校验写入 `smime-type` / `name` / `filename` 参数的值：非空且不含 CR/LF/双引号。
fn validate_smime_param(name: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Error::InvalidInput(format!(
            "S/MIME outer MIME {name} must not be empty"
        )));
    }
    if value.contains(['\r', '\n', '"']) {
        return Err(Error::InvalidInput(format!(
            "S/MIME outer MIME {name} must not contain CR, LF, or double quotes"
        )));
    }
    Ok(())
}

/// S/MIME 外层 MIME：顶层头（From/To/Cc/Bcc/Subject/Date/Message-ID/MIME-Version）+
/// `Content-Type: application/pkcs7-mime; smime-type=<kind>; name="<filename>"`
/// + `Content-Transfer-Encoding: base64` + `Content-Disposition: attachment; filename="<filename>"`。
///
/// `payload_der`（signedData 或 envelopedData DER）按 76 列 CRLF base64 写入正文；
/// 整个消息统一 CRLF 行尾。`Bcc` 仍写入外层头（供 EAS 服务器路由），用户可见输出由调用方脱敏。
/// `smime_type`/`file_name` 含 CR/LF/双引号或为空时返回 [`Error::InvalidInput`]。
pub(crate) fn build_smime_outer(
    mail: &OutgoingMail,
    payload_der: &[u8],
    smime_type: &str,
    file_name: &str,
) -> Result<Vec<u8>> {
    validate_smime_param("smime_type", smime_type)?;
    validate_smime_param("file_name", file_name)?;
    validate_mail_with(mail, false)?;
    let now = Utc::now().fixed_offset();
    let message_id = generate_message_id(&mail.from, now.timestamp());
    let message_id_bare = normalize_message_id(&message_id)?;

    let encoded = encode_base64_mime(payload_der);
    let content_type =
        format!("application/pkcs7-mime; smime-type={smime_type}; name=\"{file_name}\"");
    let disposition = format!("attachment; filename=\"{file_name}\"");
    let part = MimePart {
        headers: vec![
            (
                "Content-Type".into(),
                HeaderType::from(Raw::new(content_type)),
            ),
            (
                "Content-Transfer-Encoding".into(),
                HeaderType::from(Raw::new("base64")),
            ),
            (
                "Content-Disposition".into(),
                HeaderType::from(Raw::new(disposition)),
            ),
        ],
        contents: BodyPart::Text(encoded.into()),
    };

    let mut builder = MessageBuilder::new().from(mail.from.as_str());
    if !mail.to.is_empty() {
        builder = builder.to(address_list(&mail.to));
    }
    if !mail.cc.is_empty() {
        builder = builder.cc(address_list(&mail.cc));
    }
    if !mail.bcc.is_empty() {
        builder = builder.bcc(address_list(&mail.bcc));
    }
    let references_value = (!mail.references.is_empty()).then(|| mail.references.join(" "));
    let mut builder = builder
        .subject(mail.subject.as_str())
        .date(Date::new(now.timestamp()))
        .message_id(MessageId::new(message_id_bare));
    if let Some(token) = mail.in_reply_to.as_deref() {
        builder = builder.header("In-Reply-To", HeaderType::from(Raw::new(token)));
    }
    if let Some(value) = references_value.as_deref() {
        builder = builder.header("References", HeaderType::from(Raw::new(value)));
    }
    let builder = builder.body(part);
    let raw = builder.write_to_vec()?;
    Ok(raw)
}

/// 解析 raw MIME 的顶层头（按出现顺序；续行折叠为单个空格；仅用于展示摘要）。
pub fn parse_headers(raw: &[u8]) -> Vec<(String, String)> {
    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .or_else(|| raw.windows(2).position(|window| window == b"\n\n"))
        .unwrap_or(raw.len());
    let text = String::from_utf8_lossy(&raw[..header_end]);
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some((_, value)) = headers.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    headers
}

/// 按扩展名推断附件 Content-Type；未知扩展名返回 `application/octet-stream`。
pub fn content_type_for_file_name(file_name: &str) -> &'static str {
    let extension = file_name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    match extension.as_deref() {
        Some("txt") => "text/plain",
        Some("html") | Some("htm") => "text/html",
        Some("css") => "text/css",
        Some("csv") => "text/csv",
        Some("md") => "text/markdown",
        Some("ics") => "text/calendar",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("xml") => "application/xml",
        Some("zip") => "application/zip",
        Some("gz") => "application/gzip",
        Some("tar") => "application/x-tar",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("doc") => "application/msword",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xls") => "application/vnd.ms-excel",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("ppt") => "application/vnd.ms-powerpoint",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("eml") => "message/rfc822",
        _ => "application/octet-stream",
    }
}

/// 校验发信所需的地址、主题与附件元信息（不构造 MIME、不读取附件内容）。
pub fn validate_outgoing_mail(mail: &OutgoingMail) -> Result<()> {
    validate_mail_with(mail, false)
}

/// 校验草稿允许的字段（允许没有 To/Cc/Bcc，但禁止带 Bcc）。
pub fn validate_draft_mail(mail: &OutgoingMail) -> Result<()> {
    if !mail.bcc.is_empty() {
        return Err(Error::InvalidInput(
            "draft MIME must not contain Bcc recipients (use `--bcc` with `draft send` instead)"
                .to_string(),
        ));
    }
    validate_mail_with(mail, true)
}

fn validate_mail_with(mail: &OutgoingMail, allow_empty_recipients: bool) -> Result<()> {
    validate_address("from", &mail.from)?;
    for address in &mail.to {
        validate_address("to", address)?;
    }
    for address in &mail.cc {
        validate_address("cc", address)?;
    }
    for address in &mail.bcc {
        validate_address("bcc", address)?;
    }
    if !allow_empty_recipients && mail.to.is_empty() && mail.cc.is_empty() && mail.bcc.is_empty() {
        return Err(Error::InvalidInput(
            "at least one recipient (to/cc/bcc) is required".to_string(),
        ));
    }
    if contains_forbidden_header_char(&mail.subject) {
        return Err(Error::InvalidInput(
            "subject contains forbidden control character (CR/LF/NUL)".to_string(),
        ));
    }
    if let Some(token) = &mail.in_reply_to {
        validate_outbound_message_id_token("In-Reply-To", token)?;
    }
    for token in &mail.references {
        validate_outbound_message_id_token("References", token)?;
    }
    for attachment in &mail.attachments {
        validate_attachment(attachment)?;
    }
    Ok(())
}

fn contains_forbidden_header_char(value: &str) -> bool {
    value
        .chars()
        .any(|ch| ch == '\r' || ch == '\n' || ch == '\0' || ch.is_control())
}

/// 解析邮件地址写法：`addr@example.com` 或 `Display Name <addr@example.com>`。
///
/// 校验并提取裸地址，保留显示名（供 MIME 输出/Sync 往返）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    pub display_name: Option<String>,
    pub address: String,
}

/// 从地址字符串提取裸邮箱地址（校验失败返回 [`Error::InvalidInput`]）。
pub fn mailbox_address(raw: &str) -> Result<String> {
    parse_mailbox_for("address", raw).map(|mailbox| mailbox.address)
}

/// 解析并校验邮箱地址（支持显示名写法）。
pub fn parse_mailbox(raw: &str) -> Result<Mailbox> {
    parse_mailbox_for("address", raw)
}

fn parse_mailbox_for(field: &str, raw: &str) -> Result<Mailbox> {
    if contains_forbidden_header_char(raw) {
        return Err(Error::InvalidInput(format!(
            "invalid {field} address: contains forbidden control character (CR/LF/NUL)"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidInput(format!(
            "{field} address must not be empty"
        )));
    }
    let (display_name, address) = if let Some((name, addr)) = mailbox_parts(trimmed) {
        (name, addr)
    } else {
        return Err(Error::InvalidInput(format!(
            "invalid {field} address: malformed angle-address"
        )));
    };
    if let Some(name) = display_name {
        if contains_forbidden_header_char(name) || name.contains(['<', '>']) {
            return Err(Error::InvalidInput(format!(
                "invalid {field} address: display name contains disallowed character"
            )));
        }
    }
    validate_bare_address(field, address)?;
    Ok(Mailbox {
        display_name: display_name
            .filter(|name| !name.is_empty())
            .map(str::to_string),
        address: address.to_string(),
    })
}

/// 返回 `(display_name, bare_address)`；非尖括号写法视作裸地址。
/// 格式异常（如尖括号不闭合）返回 `None`。
fn mailbox_parts(raw: &str) -> Option<(Option<&str>, &str)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some((None, trimmed));
    }
    if let Some(open) = trimmed.find('<') {
        if !trimmed.ends_with('>')
            || trimmed.contains('>') && trimmed.rfind('>') != Some(trimmed.len() - 1)
        {
            return None;
        }
        let inner = &trimmed[open + 1..trimmed.len() - 1];
        if inner.contains(['<', '>']) {
            return None;
        }
        let before = trimmed[..open].trim();
        let name = before
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(before)
            .trim();
        if name.is_empty() {
            return None;
        }
        Some((Some(name), inner.trim()))
    } else {
        Some((None, trimmed))
    }
}

pub(crate) fn validate_bare_address(field: &str, address: &str) -> Result<()> {
    if address.is_empty() {
        return Err(Error::InvalidInput(format!(
            "{field} address must not be empty"
        )));
    }
    if contains_forbidden_header_char(address) {
        return Err(Error::InvalidInput(format!(
            "invalid {field} address: contains forbidden control character (CR/LF/NUL)"
        )));
    }
    if address.chars().any(|ch| ch.is_whitespace()) {
        return Err(Error::InvalidInput(format!(
            "invalid {field} address: contains whitespace"
        )));
    }
    if address.contains(['<', '>', ',']) {
        return Err(Error::InvalidInput(format!(
            "invalid {field} address: contains disallowed character"
        )));
    }
    let mut parts = address.split('@');
    let local = parts.next().unwrap_or("");
    let domain = parts.next();
    match domain {
        Some(domain) if !local.is_empty() && !domain.is_empty() && parts.next().is_none() => Ok(()),
        _ => Err(Error::InvalidInput(format!(
            "invalid {field} address: expected local@domain"
        ))),
    }
}

fn validate_address(field: &str, address: &str) -> Result<()> {
    parse_mailbox_for(field, address).map(|_| ())
}

fn validate_attachment(attachment: &MimeAttachment) -> Result<()> {
    if attachment.file_name.is_empty() {
        return Err(Error::InvalidInput(
            "attachment file name must not be empty".to_string(),
        ));
    }
    if contains_forbidden_header_char(&attachment.file_name) {
        return Err(Error::InvalidInput(
            "attachment file name contains forbidden control character (CR/LF/NUL)".to_string(),
        ));
    }
    if let Some(content_type) = &attachment.content_type {
        if !is_valid_content_type(content_type) {
            return Err(Error::InvalidInput(format!(
                "invalid attachment content type for {}",
                attachment.file_name
            )));
        }
    }
    if let Some(content_id) = &attachment.content_id {
        if contains_forbidden_header_char(content_id)
            || content_id.contains(['<', '>'])
                && !(content_id.starts_with('<') && content_id.ends_with('>'))
        {
            return Err(Error::InvalidInput(
                "attachment content id contains forbidden character".to_string(),
            ));
        }
    }
    Ok(())
}

fn is_valid_content_type(value: &str) -> bool {
    if value.is_empty() || !value.is_ascii() {
        return false;
    }
    let mut parts = value.split('/');
    let (Some(kind), Some(subtype), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !kind.is_empty()
        && !subtype.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'+' | b'_')
        })
}

fn normalize_message_id(message_id: &str) -> Result<String> {
    let bare = message_id
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(message_id);
    if bare.is_empty()
        || bare
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '<' || ch == '>')
    {
        return Err(Error::InvalidInput(
            "invalid Message-ID header value".to_string(),
        ));
    }
    Ok(bare.to_string())
}

fn validate_outbound_message_id_token(header: &str, token: &str) -> Result<()> {
    let Some(content) = token
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
    else {
        return Err(Error::InvalidInput(format!(
            "invalid {header} header: expected a single <...> Message-ID token"
        )));
    };
    let valid = !content.is_empty()
        && content.len() <= MAX_OUTBOUND_MESSAGE_ID_TOKEN_CHARS
        && content
            .bytes()
            .all(|byte| (0x21..=0x7e).contains(&byte) && byte != b'<' && byte != b'>');
    if !valid {
        return Err(Error::InvalidInput(format!(
            "invalid {header} header: expected a single <...> Message-ID token with at most {MAX_OUTBOUND_MESSAGE_ID_TOKEN_CHARS} characters"
        )));
    }
    Ok(())
}

/// 从原始 MIME 头块解析出的线程头（入站，P14）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ThreadingHeaders {
    /// 第一个合法 Message-ID（canonical `<...>`）；缺失/非法在解析时即报协议错误。
    pub message_id: String,
    /// 第一个合法 In-Reply-To（canonical `<...>`）。
    pub in_reply_to: Option<String>,
    /// 按出现顺序去重保序的 References token（canonical `<...>`）。
    pub references: Vec<String>,
    /// Reply-To 头里恰好一个合法地址的裸 addr-spec；0 个/多个/含非法均 `None`。
    pub reply_to_addr: Option<String>,
    /// MIME From 头里第一个合法地址的裸 addr-spec（仅本次解析使用，不写 schema）。
    pub from_addr: Option<String>,
}

/// 解析原始 MIME 的头块并提取线程头（纯函数，DESIGN.md §7.3）。
///
/// 兼容 CRLF/LF、RFC 5322 折叠续行、头名大小写不敏感与重复头。错误信息只包含
/// 结构/上限上下文，不包含服务器头值或正文。
pub fn parse_threading_headers(raw: &str) -> Result<ThreadingHeaders> {
    let header_block = extract_header_block(raw)?;
    if header_block.len() > MAX_HEADER_BLOCK_BYTES {
        return Err(Error::Protocol(
            "MIME header block exceeds maximum allowed size".to_string(),
        ));
    }
    if header_block
        .chars()
        .any(|ch| (ch.is_control() && ch != '\r' && ch != '\n' && ch != '\t') || ch == '\u{7f}')
    {
        return Err(Error::Protocol(
            "MIME header block contains forbidden control character".to_string(),
        ));
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for raw_line in header_block.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.contains('\r') {
            return Err(Error::Protocol(
                "MIME header block contains invalid line ending".to_string(),
            ));
        }
        if line.is_empty() {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            let Some((_, value)) = headers.last_mut() else {
                return Err(Error::Protocol(
                    "MIME header block starts with a folded continuation line".to_string(),
                ));
            };
            value.push(' ');
            value.push_str(line.trim());
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(Error::Protocol(
                "MIME header block contains a malformed header line".to_string(),
            ));
        };
        let name = name.trim();
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| (0x21..=0x7e).contains(&byte) && byte != b':')
        {
            return Err(Error::Protocol(
                "MIME header block contains an invalid header name".to_string(),
            ));
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }

    let values = |name: &str| -> Vec<&str> {
        headers
            .iter()
            .filter(|(header_name, _)| header_name == name)
            .map(|(_, value)| value.as_str())
            .collect()
    };

    let mut message_ids = Vec::new();
    for value in values("message-id") {
        message_ids.extend(scan_angle_tokens(value)?);
    }
    let message_id = message_ids.into_iter().next().ok_or_else(|| {
        Error::Protocol("MIME message is missing a valid Message-ID header".to_string())
    })?;

    let in_reply_to = values("in-reply-to")
        .into_iter()
        .map(scan_angle_tokens)
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .next();

    let mut references = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut reference_count = 0usize;
    for value in values("references") {
        for token in scan_angle_tokens(value)? {
            reference_count += 1;
            if reference_count > MAX_REFERENCES_TOKENS {
                return Err(Error::Protocol(
                    "MIME References header has too many tokens".to_string(),
                ));
            }
            if seen.insert(token.clone()) {
                references.push(token);
            }
        }
    }

    let reply_to_values = values("reply-to");
    let reply_to_addr = if reply_to_values.is_empty() {
        None
    } else {
        let joined = reply_to_values.join(", ");
        let parsed = crate::address::parse_address_list(&joined);
        if parsed.invalid.is_empty() && parsed.addresses.len() == 1 {
            Some(parsed.addresses[0].clone())
        } else {
            None
        }
    };

    let from_values = values("from");
    let from_addr = if from_values.is_empty() {
        None
    } else {
        let joined = from_values.join(", ");
        let first = crate::address::split_address_items(&joined)
            .into_iter()
            .next()
            .unwrap_or_default();
        let first = first.trim();
        if first.is_empty() {
            None
        } else {
            let parsed = crate::address::parse_address_list(first);
            if parsed.invalid.is_empty() && parsed.addresses.len() == 1 {
                parsed.addresses.into_iter().next()
            } else {
                None
            }
        }
    };

    Ok(ThreadingHeaders {
        message_id,
        in_reply_to,
        references,
        reply_to_addr,
        from_addr,
    })
}

fn extract_header_block(raw: &str) -> Result<&str> {
    let crlf = raw.find("\r\n\r\n");
    let lf = raw.find("\n\n");
    let end = match (crlf, lf) {
        (Some(a), Some(b)) if a <= b => a,
        (Some(_), Some(b)) => b,
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => {
            return Err(Error::Protocol(
                "MIME message is missing header/body separator".to_string(),
            ));
        }
    };
    Ok(&raw[..end])
}

/// 扫描头值中的 `<...>` token；非法字符/空内容的 token 忽略，超长 token 报协议错误。
fn scan_angle_tokens(value: &str) -> Result<Vec<String>> {
    let chars: Vec<(usize, char)> = value.char_indices().collect();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index].1 != '<' {
            index += 1;
            continue;
        }
        let start_byte = chars[index].0;
        let mut cursor = index + 1;
        let mut nested = false;
        let mut close_index = None;
        while cursor < chars.len() {
            match chars[cursor].1 {
                '>' => {
                    close_index = Some(cursor);
                    break;
                }
                '<' => {
                    nested = true;
                    break;
                }
                _ => cursor += 1,
            }
        }
        if nested {
            index = cursor;
            continue;
        }
        let Some(close) = close_index else {
            break;
        };
        let end_byte = chars[close].0;
        let content = &value[start_byte + 1..end_byte];
        if content.chars().count() > MAX_INBOUND_MESSAGE_ID_TOKEN_CHARS {
            return Err(Error::Protocol(
                "MIME Message-ID token exceeds maximum allowed length".to_string(),
            ));
        }
        let valid = !content.is_empty()
            && content
                .bytes()
                .all(|byte| (0x21..=0x7e).contains(&byte) && byte != b'<' && byte != b'>');
        if valid {
            tokens.push(format!("<{content}>"));
        }
        index = close + 1;
    }
    Ok(tokens)
}

fn generate_message_id(from: &str, timestamp: i64) -> String {
    let counter = MESSAGE_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let domain = message_id_domain(from);
    format!("<{timestamp}.{nanos}.{pid}.{counter}@{domain}>")
}

fn message_id_domain(from: &str) -> String {
    let Some((_, domain)) = from.rsplit_once('@') else {
        return "localhost".to_string();
    };
    let valid = !domain.is_empty()
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains("..")
        && domain
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.');
    if valid {
        domain.to_string()
    } else {
        "localhost".to_string()
    }
}

fn address_list(addresses: &[String]) -> Address<'_> {
    Address::new_list(
        addresses
            .iter()
            .map(|address| {
                let raw = address.as_str();
                match mailbox_parts(raw) {
                    Some((name, addr)) => Address::new_address(name, addr),
                    None => Address::new_address(None::<&str>, raw),
                }
            })
            .collect(),
    )
}

/// 正文 part：`Content-Type: text/{plain,html}; charset=utf-8`（不加引号），
/// CTE 由 mail-builder 按内容自动选择（7bit / quoted-printable / base64）。
fn text_body_part(content_type: &str, text: String) -> MimePart<'static> {
    let headers = vec![(
        "Content-Type".into(),
        HeaderType::from(Raw::new(format!("{content_type}; charset=utf-8"))),
    )];
    MimePart {
        headers,
        contents: BodyPart::Text(text.into()),
    }
}

fn attachment_part(attachment: &MimeAttachment) -> MimePart<'static> {
    let content_type = attachment
        .content_type
        .clone()
        .unwrap_or_else(|| content_type_for_file_name(&attachment.file_name).to_string());
    let encoded = encode_base64_mime(&attachment.data);
    let disposition = if attachment.is_inline {
        "inline"
    } else {
        "attachment"
    };
    let mut headers = vec![
        (
            "Content-Type".into(),
            HeaderType::from(ContentType::new(content_type)),
        ),
        (
            "Content-Disposition".into(),
            HeaderType::from(
                ContentType::new(disposition).attribute("filename", attachment.file_name.clone()),
            ),
        ),
        (
            "Content-Transfer-Encoding".into(),
            HeaderType::from(Raw::new("base64")),
        ),
    ];
    if let Some(content_id) = attachment
        .content_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let header_value = if content_id.starts_with('<') && content_id.ends_with('>') {
            content_id.to_string()
        } else {
            format!("<{content_id}>")
        };
        headers.push((
            "Content-ID".into(),
            HeaderType::from(Raw::new(header_value)),
        ));
    }
    MimePart {
        headers,
        contents: BodyPart::Text(encoded.into()),
    }
}

/// base64 编码为 76 列 CRLF 折行（结尾带 CRLF；空输入返回空串）。
fn encode_base64_mime(data: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(data);
    if encoded.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 76 * 2 + 2);
    for chunk in encoded.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).expect("base64 output is ASCII"));
        out.push_str("\r\n");
    }
    out
}

/// 把任意换行（CRLF / LF / 单独 CR）统一成 CRLF。
fn normalize_crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("\r\n");
            }
            '\n' => out.push_str("\r\n"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_date() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-21T10:20:30+00:00").expect("fixed date")
    }

    fn base_mail() -> OutgoingMail {
        OutgoingMail {
            from: "alice@example.com".to_string(),
            to: vec!["bob@example.com".to_string()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Hello".to_string(),
            body: "line1\nline2".to_string(),
            html: false,
            attachments: Vec::new(),
            in_reply_to: None,
            references: Vec::new(),
        }
    }

    fn try_build_fixed(mail: &OutgoingMail) -> Result<Vec<u8>> {
        build_mail_at(mail, fixed_date(), "<fixed-id-1@example.com>")
    }

    fn build_fixed(mail: &OutgoingMail) -> Vec<u8> {
        try_build_fixed(mail).expect("build mime")
    }

    fn get_header(raw: &[u8], name: &str) -> Option<String> {
        parse_headers(raw)
            .into_iter()
            .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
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

    fn decode_rfc2047(value: &str) -> String {
        let mut out = String::new();
        for token in value.split_whitespace() {
            let Some(rest) = token.strip_prefix("=?") else {
                out.push_str(token);
                continue;
            };
            let Some((_charset, rest)) = rest.split_once('?') else {
                out.push_str(token);
                continue;
            };
            let Some((encoding, data)) = rest.split_once('?') else {
                out.push_str(token);
                continue;
            };
            let Some(data) = data.strip_suffix("?=") else {
                out.push_str(token);
                continue;
            };
            let bytes = match encoding.to_ascii_uppercase().as_str() {
                "B" => base64::engine::general_purpose::STANDARD
                    .decode(data.as_bytes())
                    .expect("base64 encoded-word"),
                "Q" => decode_quoted_printable(data, true),
                _ => token.as_bytes().to_vec(),
            };
            out.push_str(&String::from_utf8(bytes).expect("utf-8 encoded-word"));
        }
        out
    }

    fn decode_quoted_printable(input: &str, underscores_as_space: bool) -> Vec<u8> {
        let bytes = input.as_bytes();
        let mut out = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            match bytes[index] {
                b'_' if underscores_as_space => {
                    out.push(b' ');
                    index += 1;
                }
                b'=' if index + 2 < bytes.len() => {
                    let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                    match u8::from_str_radix(hex, 16) {
                        Ok(byte) => {
                            out.push(byte);
                            index += 3;
                        }
                        Err(_) => {
                            out.push(b'=');
                            index += 1;
                        }
                    }
                }
                b'=' if index + 1 < bytes.len()
                    && bytes[index + 1] == b'\n'
                    && (index == 0 || bytes[index - 1] != b'\r') =>
                {
                    index += 2;
                }
                byte => {
                    out.push(byte);
                    index += 1;
                }
            }
        }
        out
    }

    fn decode_quoted_printable_body(body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut index = 0;
        while index < body.len() {
            if body[index] == b'=' {
                if index + 2 < body.len() && body[index + 1] == b'\r' && body[index + 2] == b'\n' {
                    index += 3;
                    continue;
                }
                if index + 2 < body.len() {
                    let hex = std::str::from_utf8(&body[index + 1..index + 3]).unwrap_or("");
                    if let Ok(byte) = u8::from_str_radix(hex, 16) {
                        out.push(byte);
                        index += 3;
                        continue;
                    }
                }
            }
            out.push(body[index]);
            index += 1;
        }
        out
    }

    fn body_after_headers(raw: &[u8]) -> &[u8] {
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("header/body separator");
        &raw[split + 4..]
    }

    fn extract_boundary(raw: &[u8]) -> String {
        let content_type = get_header(raw, "Content-Type").expect("Content-Type");
        let marker = "boundary=\"";
        let start = content_type.find(marker).expect("boundary marker") + marker.len();
        let rest = &content_type[start..];
        let end = rest.find('"').expect("boundary end");
        rest[..end].to_string()
    }

    struct ParsedPart {
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    fn parse_multipart(raw: &[u8]) -> Vec<ParsedPart> {
        let boundary = extract_boundary(raw);
        let text = std::str::from_utf8(raw).expect("ascii mime in tests");
        let marker = format!("--{boundary}");
        let mut parts = Vec::new();
        for chunk in text.split(&marker).skip(1) {
            if chunk.starts_with("--") {
                break;
            }
            let chunk = chunk
                .strip_prefix("\r\n")
                .expect("part starts with CRLF")
                .strip_suffix("\r\n")
                .expect("part ends with CRLF");
            let (headers_text, body) = chunk.split_once("\r\n\r\n").expect("part separator");
            let mut headers: Vec<(String, String)> = Vec::new();
            for line in headers_text.split("\r\n") {
                let line = if line.starts_with([' ', '\t']) {
                    let (_, last_value) = headers.last_mut().expect("continuation");
                    last_value.push(' ');
                    last_value.push_str(line.trim());
                    continue;
                } else {
                    line
                };
                if let Some((name, value)) = line.split_once(':') {
                    headers.push((name.trim().to_string(), value.trim().to_string()));
                }
            }
            parts.push(ParsedPart {
                headers,
                body: body.as_bytes().to_vec(),
            });
        }
        parts
    }

    fn part_header<'a>(part: &'a ParsedPart, name: &str) -> Option<&'a str> {
        part.headers
            .iter()
            .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn decode_base64_body(body: &[u8]) -> Vec<u8> {
        let cleaned: Vec<u8> = body
            .iter()
            .copied()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(cleaned)
            .expect("valid base64")
    }

    #[test]
    fn plain_text_mail_has_expected_headers_body_and_crlf() {
        let mail = base_mail();
        let raw = build_fixed(&mail);
        assert_crlf_only(&raw);
        let text = String::from_utf8(raw.clone()).expect("ascii mime");

        assert_eq!(
            get_header(&raw, "From").as_deref(),
            Some("<alice@example.com>")
        );
        assert_eq!(get_header(&raw, "To").as_deref(), Some("<bob@example.com>"));
        assert!(get_header(&raw, "Cc").is_none());
        assert_eq!(get_header(&raw, "Subject").as_deref(), Some("Hello"));
        assert_eq!(
            get_header(&raw, "Date").as_deref(),
            Some("Mon, 21 Dec 2026 10:20:30 +0000")
        );
        assert_eq!(
            get_header(&raw, "Message-ID").as_deref(),
            Some("<fixed-id-1@example.com>")
        );
        assert_eq!(get_header(&raw, "MIME-Version").as_deref(), Some("1.0"));
        assert_eq!(
            get_header(&raw, "Content-Type").as_deref(),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(
            body_after_headers(&raw),
            b"line1\r\nline2".as_ref(),
            "body: {text}"
        );
        assert!(!text.contains("multipart/mixed"));
    }

    #[test]
    fn html_mail_uses_text_html_content_type() {
        let mut mail = base_mail();
        mail.html = true;
        mail.body = "<p>hello</p>\r\n<p>world</p>".to_string();
        let raw = build_fixed(&mail);
        assert_crlf_only(&raw);
        assert_eq!(
            get_header(&raw, "Content-Type").as_deref(),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            body_after_headers(&raw),
            b"<p>hello</p>\r\n<p>world</p>".as_ref()
        );
    }

    #[test]
    fn chinese_subject_is_rfc2047_encoded_and_roundtrips() {
        let mut mail = base_mail();
        mail.subject = "eas-cli 测试 — 中文主题".to_string();
        let raw = build_fixed(&mail);
        assert_crlf_only(&raw);
        assert!(raw.is_ascii(), "encoded MIME must be ASCII-only");
        let subject = get_header(&raw, "Subject").expect("Subject");
        assert!(subject.contains("=?utf-8?"), "subject: {subject}");
        assert_eq!(decode_rfc2047(&subject), "eas-cli 测试 — 中文主题");
    }

    #[test]
    fn chinese_body_roundtrips_through_transfer_encoding() {
        let mut mail = base_mail();
        mail.body = "你好，世界！\r\n第二行".to_string();
        let raw = build_fixed(&mail);
        assert_crlf_only(&raw);
        assert!(raw.is_ascii(), "encoded MIME must be ASCII-only");
        let encoding = get_header(&raw, "Content-Transfer-Encoding").expect("encoding");
        let body = body_after_headers(&raw);
        let decoded = match encoding.as_str() {
            "base64" => decode_base64_body(body),
            "quoted-printable" => decode_quoted_printable_body(body),
            "7bit" => body.to_vec(),
            other => panic!("unexpected encoding {other}"),
        };
        assert_eq!(
            decoded,
            "你好，世界！\r\n第二行".as_bytes(),
            "encoding={encoding}"
        );
    }

    #[test]
    fn attachments_are_multipart_mixed_base64_and_byte_exact() {
        let binary_a: Vec<u8> = (0..=255u8).chain([0, 0, 13, 10, 255, 128]).collect();
        let binary_b = vec![0u8, 0, 1, 254, 255, b'\r', b'\n', b'x'];
        let mut mail = base_mail();
        mail.subject = "带附件".to_string();
        mail.attachments = vec![
            MimeAttachment {
                file_name: "说明.txt".to_string(),
                content_type: None,
                data: binary_a.clone(),
                is_inline: false,
                content_id: None,
            },
            MimeAttachment {
                file_name: "photo.png".to_string(),
                content_type: None,
                data: binary_b.clone(),
                is_inline: false,
                content_id: None,
            },
            MimeAttachment {
                file_name: "custom.bin".to_string(),
                content_type: Some("application/x-custom".to_string()),
                data: b"abc".to_vec(),
                is_inline: false,
                content_id: None,
            },
        ];
        let raw = build_fixed(&mail);
        assert_crlf_only(&raw);
        assert!(
            raw.is_ascii(),
            "encoded MIME with attachments must be ASCII"
        );
        let content_type = get_header(&raw, "Content-Type").expect("Content-Type");
        assert!(
            content_type.starts_with("multipart/mixed;"),
            "{content_type}"
        );

        let parts = parse_multipart(&raw);
        assert_eq!(parts.len(), 4, "body + 3 attachments");

        let disposition = part_header(&parts[0], "Content-Disposition");
        assert!(disposition.is_none(), "body part has no disposition");
        assert_eq!(
            part_header(&parts[0], "Content-Type"),
            Some("text/plain; charset=utf-8")
        );

        assert_eq!(part_header(&parts[1], "Content-Type"), Some("text/plain"));
        assert_eq!(
            part_header(&parts[1], "Content-Transfer-Encoding"),
            Some("base64")
        );
        let disposition = part_header(&parts[1], "Content-Disposition").expect("disposition");
        assert!(disposition.starts_with("attachment;"), "{disposition}");
        let filename = disposition.split("filename=").nth(1).expect("filename");
        assert_eq!(decode_rfc2047(filename.trim_matches('"')), "说明.txt");
        assert_eq!(decode_base64_body(&parts[1].body), binary_a);

        assert_eq!(part_header(&parts[2], "Content-Type"), Some("image/png"));
        assert_eq!(
            part_header(&parts[2], "Content-Transfer-Encoding"),
            Some("base64")
        );
        let disposition = part_header(&parts[2], "Content-Disposition").expect("disposition");
        assert!(
            disposition.contains("filename=\"photo.png\""),
            "{disposition}"
        );
        assert_eq!(decode_base64_body(&parts[2].body), binary_b);

        assert_eq!(
            part_header(&parts[3], "Content-Type"),
            Some("application/x-custom")
        );
        assert_eq!(decode_base64_body(&parts[3].body), b"abc");
    }

    #[test]
    fn content_type_guessing_covers_common_extensions_and_defaults() {
        assert_eq!(content_type_for_file_name("a.txt"), "text/plain");
        assert_eq!(content_type_for_file_name("a.PDF"), "application/pdf");
        assert_eq!(content_type_for_file_name("a.png"), "image/png");
        assert_eq!(content_type_for_file_name("a.jpg"), "image/jpeg");
        assert_eq!(content_type_for_file_name("a.jpeg"), "image/jpeg");
        assert_eq!(content_type_for_file_name("a.json"), "application/json");
        assert_eq!(content_type_for_file_name("a.zip"), "application/zip");
        assert_eq!(
            content_type_for_file_name("no-extension"),
            "application/octet-stream"
        );
        assert_eq!(
            content_type_for_file_name("a.unknown"),
            "application/octet-stream"
        );
    }

    #[test]
    fn bcc_header_is_written_for_routing_with_mail_builder_format() {
        let mut mail = base_mail();
        mail.cc = vec!["carol@example.com".to_string()];
        mail.bcc = vec![
            "secret-bcc@example.com".to_string(),
            "second-bcc@example.com".to_string(),
        ];
        let raw = build_fixed(&mail);
        assert_crlf_only(&raw);
        let headers = parse_headers(&raw);
        assert!(headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("Bcc")));
        assert_eq!(
            get_header(&raw, "Bcc").as_deref(),
            Some("<secret-bcc@example.com>, <second-bcc@example.com>")
        );
        assert_eq!(
            get_header(&raw, "Cc").as_deref(),
            Some("<carol@example.com>")
        );
        assert_eq!(get_header(&raw, "To").as_deref(), Some("<bob@example.com>"));
        assert_eq!(get_header(&raw, "Subject").as_deref(), Some("Hello"));
    }

    #[test]
    fn bcc_only_recipient_is_valid_and_omits_empty_to_and_cc() {
        let mut mail = base_mail();
        mail.to.clear();
        mail.cc.clear();
        mail.bcc = vec!["secret-bcc@example.com".to_string()];
        let raw = build_fixed(&mail);
        assert_crlf_only(&raw);
        assert!(get_header(&raw, "To").is_none());
        assert!(get_header(&raw, "Cc").is_none());
        assert_eq!(
            get_header(&raw, "Bcc").as_deref(),
            Some("<secret-bcc@example.com>")
        );
        assert_eq!(
            get_header(&raw, "From").as_deref(),
            Some("<alice@example.com>")
        );
    }

    #[test]
    fn header_injection_characters_are_rejected() {
        type Mutation = fn(&mut OutgoingMail);
        let cases: Vec<Mutation> = vec![
            |mail: &mut OutgoingMail| mail.from = "alice@example.com\r\nX-Injected: 1".to_string(),
            |mail: &mut OutgoingMail| {
                mail.to = vec!["bob@example.com\nCc: evil@example.com".to_string()]
            },
            |mail: &mut OutgoingMail| mail.cc = vec!["carol@example.com\0x".to_string()],
            |mail: &mut OutgoingMail| mail.bcc = vec!["dave@example.com\r".to_string()],
            |mail: &mut OutgoingMail| mail.bcc = vec!["dave@example.com\nEvil: 1".to_string()],
            |mail: &mut OutgoingMail| mail.bcc = vec!["dave@example.com\0".to_string()],
            |mail: &mut OutgoingMail| mail.subject = "hi\r\nBcc: evil@example.com".to_string(),
            |mail: &mut OutgoingMail| mail.subject = "hi\nthere".to_string(),
            |mail: &mut OutgoingMail| mail.subject = "hi\0there".to_string(),
            |mail: &mut OutgoingMail| {
                mail.attachments = vec![MimeAttachment {
                    file_name: "a\r\nb.txt".to_string(),
                    content_type: None,
                    data: b"x".to_vec(),
                    is_inline: false,
                    content_id: None,
                }]
            },
            |mail: &mut OutgoingMail| {
                mail.attachments = vec![MimeAttachment {
                    file_name: "a.txt".to_string(),
                    content_type: Some("text/plain\r\nX: y".to_string()),
                    data: b"x".to_vec(),
                    is_inline: false,
                    content_id: None,
                }]
            },
        ];
        for (index, mutate) in cases.iter().enumerate() {
            let mut mail = base_mail();
            mutate(&mut mail);
            let err = try_build_fixed(&mail).expect_err(&format!("case {index} should fail"));
            assert!(
                matches!(err, Error::InvalidInput(_)),
                "case {index}: got {err:?}"
            );
        }
    }

    #[test]
    fn invalid_addresses_and_missing_recipients_are_rejected() {
        let mut mail = base_mail();
        mail.to.clear();
        let err = try_build_fixed(&mail).expect_err("no recipients");
        assert!(matches!(err, Error::InvalidInput(_)));

        for bad in [
            "",
            "not-an-email",
            "a b@example.com",
            "@example.com",
            "alice@",
            "a@b@c",
            "<a@example.com>",
        ] {
            let mut mail = base_mail();
            mail.to = vec![bad.to_string()];
            let err = try_build_fixed(&mail).expect_err(&format!("bad recipient {bad:?}"));
            assert!(matches!(err, Error::InvalidInput(_)), "{bad:?}: {err:?}");
        }

        let mut mail = base_mail();
        mail.bcc = vec!["bad-bcc".to_string()];
        let err = try_build_fixed(&mail).expect_err("bad bcc");
        assert!(matches!(err, Error::InvalidInput(_)));

        let mut mail = base_mail();
        mail.from = "bad-from".to_string();
        let err = try_build_fixed(&mail).expect_err("bad from");
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    #[test]
    fn message_ids_are_unique_with_from_domain_and_fallback() {
        let mail = base_mail();
        let first = build_mail(&mail).expect("first");
        let second = build_mail(&mail).expect("second");
        let first_id = get_header(&first, "Message-ID").expect("id1");
        let second_id = get_header(&second, "Message-ID").expect("id2");
        assert!(first_id.starts_with('<') && first_id.ends_with('>'));
        assert!(first_id.ends_with("@example.com>"), "{first_id}");
        assert!(second_id.ends_with("@example.com>"), "{second_id}");
        assert_ne!(first_id, second_id);
        assert_crlf_only(&first);
        assert_crlf_only(&second);

        let mut fallback = base_mail();
        fallback.from = "alice@例子.invalid".to_string();
        let raw = build_mail(&fallback).expect("build fallback");
        assert!(get_header(&raw, "Message-ID")
            .expect("id")
            .ends_with("@localhost>"));
    }

    #[test]
    fn default_build_sets_current_date_and_mime_version() {
        let raw = build_mail(&base_mail()).expect("build");
        let date = get_header(&raw, "Date").expect("Date");
        assert!(date.ends_with(" +0000"), "{date}");
        assert!(date.contains("20"), "{date}");
        assert_eq!(get_header(&raw, "MIME-Version").as_deref(), Some("1.0"));
    }

    #[test]
    fn parse_headers_unfolds_continuations() {
        let raw = b"From: <a@example.com>\r\nSubject: =?utf-8?B?abc?=\r\n\t=?utf-8?B?def?=\r\nContent-Type: text/plain;\r\n charset=utf-8\r\n\r\nbody";
        let headers = parse_headers(raw);
        assert_eq!(
            headers[0],
            ("From".to_string(), "<a@example.com>".to_string())
        );
        assert_eq!(
            headers[1],
            (
                "Subject".to_string(),
                "=?utf-8?B?abc?= =?utf-8?B?def?=".to_string()
            )
        );
        assert_eq!(
            headers[2],
            (
                "Content-Type".to_string(),
                "text/plain; charset=utf-8".to_string()
            )
        );
    }

    #[test]
    fn ascii_body_with_bare_cr_and_lf_is_normalized_to_crlf() {
        let mut mail = base_mail();
        mail.body = "a\nb\rc\r\nd".to_string();
        let raw = build_fixed(&mail);
        assert_crlf_only(&raw);
        assert_eq!(body_after_headers(&raw), b"a\r\nb\r\nc\r\nd".as_ref());
    }

    #[test]
    fn build_smime_outer_has_expected_headers_crlf_and_base64_payload() {
        let mut mail = base_mail();
        mail.cc = vec!["carol@example.com".to_string()];
        mail.bcc = vec!["hidden@example.com".to_string()];
        mail.subject = "中文 S/MIME".to_string();
        let payload: Vec<u8> = (0..200u8).collect();
        let raw = build_smime_outer(&mail, &payload, "enveloped-data", "smime.p7m").expect("outer");
        assert_crlf_only(&raw);
        assert!(raw.is_ascii());
        let headers = parse_headers(&raw);
        let get = |name: &str| {
            headers
                .iter()
                .find(|(header, _)| header.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        };
        assert_eq!(get("From").as_deref(), Some("<alice@example.com>"));
        assert_eq!(get("To").as_deref(), Some("<bob@example.com>"));
        assert_eq!(get("Cc").as_deref(), Some("<carol@example.com>"));
        assert_eq!(get("Bcc").as_deref(), Some("<hidden@example.com>"));
        assert!(get("Subject").unwrap().starts_with("=?utf-8?"));
        assert_eq!(get("MIME-Version").as_deref(), Some("1.0"));
        assert_eq!(
            get("Content-Type").as_deref(),
            Some("application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"")
        );
        assert_eq!(get("Content-Transfer-Encoding").as_deref(), Some("base64"));
        assert_eq!(
            get("Content-Disposition").as_deref(),
            Some("attachment; filename=\"smime.p7m\"")
        );
        assert!(get("Date").is_some());
        assert!(get("Message-ID").is_some());

        // 正文 base64 可解码回原 DER 字节。
        let body = body_after_headers(&raw);
        let cleaned: Vec<u8> = body
            .iter()
            .copied()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(cleaned)
            .expect("decode base64 payload");
        assert_eq!(decoded, payload);
        assert!(body.ends_with(b"\r\n"));
    }

    #[test]
    fn build_smime_outer_rejects_invalid_smime_type_and_file_name() {
        let mail = base_mail();
        for (smime_type, file_name) in [
            ("enveloped-data\r\nX-Evil: 1", "smime.p7m"),
            ("enveloped-data", "smime.p7m\"\r\n"),
            ("", "smime.p7m"),
            ("enveloped-data", ""),
            ("enveloped-data\n", "smime.p7m"),
            ("enveloped-data", "smime.p7m\""),
        ] {
            let err = build_smime_outer(&mail, b"payload", smime_type, file_name)
                .expect_err("invalid S/MIME outer parameter");
            assert!(matches!(err, Error::InvalidInput(_)), "err={err:?}");
        }
        // 合法常量仍可构建。
        assert!(build_smime_outer(&mail, b"payload", "signed-data", "smime.p7s").is_ok());
    }

    #[test]
    fn build_smime_inner_mail_omits_bcc_but_keeps_other_headers() {
        let mut mail = base_mail();
        mail.cc = vec!["carol@example.com".to_string()];
        mail.bcc = vec!["hidden@example.com".to_string()];
        let raw = build_smime_inner_mail(&mail).expect("inner");
        assert_crlf_only(&raw);
        let headers = parse_headers(&raw);
        assert!(headers
            .iter()
            .any(|(name, value)| name == "To" && value == "<bob@example.com>"));
        assert!(headers
            .iter()
            .any(|(name, value)| name == "Cc" && value == "<carol@example.com>"));
        assert!(!headers.iter().any(|(name, _)| name == "Bcc"));
    }

    #[test]
    fn draft_mail_allows_empty_recipients_subject_and_body_with_crlf() {
        let mail = OutgoingMail {
            from: "alice@example.com".to_string(),
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: String::new(),
            body: String::new(),
            html: false,
            attachments: Vec::new(),
            in_reply_to: None,
            references: Vec::new(),
        };
        let raw = build_draft_mail(&mail).expect("build draft mail");
        assert_crlf_only(&raw);
        let headers = parse_headers(&raw);
        assert_eq!(
            get_header(&raw, "From").as_deref(),
            Some("<alice@example.com>")
        );
        assert!(get_header(&raw, "To").is_none());
        assert!(get_header(&raw, "Cc").is_none());
        assert!(get_header(&raw, "Bcc").is_none());
        assert_eq!(get_header(&raw, "MIME-Version").as_deref(), Some("1.0"));
        assert!(
            headers.iter().any(|(name, _)| name == "Subject"),
            "{headers:?}"
        );
        assert_eq!(
            get_header(&raw, "Content-Type").as_deref(),
            Some("text/plain; charset=utf-8")
        );
    }

    #[test]
    fn draft_mail_supports_html_body_and_omits_bcc() {
        let mail = OutgoingMail {
            from: "alice@example.com".to_string(),
            to: vec!["bob@example.com".to_string()],
            cc: vec!["carol@example.com".to_string()],
            bcc: Vec::new(),
            subject: "HTML 草稿".to_string(),
            body: "<b>hello</b>".to_string(),
            html: true,
            attachments: Vec::new(),
            in_reply_to: None,
            references: Vec::new(),
        };
        let raw = build_draft_mail(&mail).expect("build html draft");
        assert_crlf_only(&raw);
        assert_eq!(
            get_header(&raw, "Content-Type").as_deref(),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(get_header(&raw, "To").as_deref(), Some("<bob@example.com>"));
        assert_eq!(
            get_header(&raw, "Cc").as_deref(),
            Some("<carol@example.com>")
        );
        assert!(get_header(&raw, "Bcc").is_none());

        let mut with_bcc = mail.clone();
        with_bcc.bcc = vec!["hidden@example.com".to_string()];
        let err = build_draft_mail(&with_bcc).expect_err("draft bcc must be rejected");
        assert!(matches!(err, Error::InvalidInput(_)), "{err}");
    }

    #[test]
    fn draft_mail_attachments_use_multipart_mixed_base64() {
        let mail = OutgoingMail {
            from: "alice@example.com".to_string(),
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "files".to_string(),
            body: "see attached".to_string(),
            html: false,
            in_reply_to: None,
            references: Vec::new(),
            attachments: vec![MimeAttachment {
                file_name: "note.txt".to_string(),
                content_type: None,
                data: b"attachment-bytes".to_vec(),
                is_inline: false,
                content_id: None,
            }],
        };
        let raw = build_draft_mail(&mail).expect("draft with attachment");
        assert_crlf_only(&raw);
        let content_type = get_header(&raw, "Content-Type").expect("Content-Type");
        assert!(
            content_type.starts_with("multipart/mixed"),
            "{content_type}"
        );
        let parts = parse_multipart(&raw);
        assert_eq!(parts.len(), 2);
        assert_eq!(
            part_header(&parts[0], "Content-Type"),
            Some("text/plain; charset=utf-8")
        );
        assert!(part_header(&parts[1], "Content-Disposition")
            .unwrap_or("")
            .contains("note.txt"));
        assert_eq!(decode_base64_body(&parts[1].body), b"attachment-bytes");
    }
    #[test]
    fn display_name_addresses_are_preserved_and_angle_only_is_rejected() {
        let parsed = parse_mailbox("Bob <bob@example.com>").expect("display mailbox");
        assert_eq!(parsed.display_name.as_deref(), Some("Bob"));
        assert_eq!(parsed.address, "bob@example.com");
        assert_eq!(
            mailbox_address("Bob <bob@example.com>").unwrap(),
            "bob@example.com"
        );

        let mut mail = base_mail();
        mail.to = vec!["Bob <bob@example.com>".to_string()];
        mail.cc = vec!["Carol Smith <carol@example.com>".to_string()];
        let raw = build_fixed(&mail);
        assert_crlf_only(&raw);
        let to = get_header(&raw, "To").expect("To");
        assert!(to.contains("Bob") && to.contains("bob@example.com"), "{to}");
        let cc = get_header(&raw, "Cc").expect("Cc");
        assert!(
            cc.contains("Carol Smith") && cc.contains("carol@example.com"),
            "{cc}"
        );

        for bad in [
            "<a@example.com>",
            "Bob <>",
            "Bob <a@example.com",
            "Bob <bad>",
        ] {
            assert!(
                parse_mailbox(bad).is_err(),
                "malformed mailbox should fail: {bad:?}"
            );
        }
    }

    #[test]
    fn inline_attachment_uses_related_part_and_content_id() {
        let mut mail = base_mail();
        mail.attachments = vec![
            MimeAttachment {
                file_name: "image.png".to_string(),
                content_type: Some("image/png".to_string()),
                data: b"inline-bytes".to_vec(),
                is_inline: true,
                content_id: Some("cid-1@example.com".to_string()),
            },
            MimeAttachment {
                file_name: "note.txt".to_string(),
                content_type: None,
                data: b"regular-bytes".to_vec(),
                is_inline: false,
                content_id: None,
            },
        ];
        let raw = build_fixed(&mail);
        assert_crlf_only(&raw);
        let text = String::from_utf8_lossy(&raw);
        let content_type = get_header(&raw, "Content-Type").expect("Content-Type");
        assert!(
            content_type.starts_with("multipart/mixed"),
            "{content_type}"
        );
        assert!(text.contains("multipart/related"), "{text}");
        assert!(
            text.to_ascii_lowercase()
                .contains("content-disposition: inline"),
            "{text}"
        );
        assert!(text.contains("Content-ID: <cid-1@example.com>"), "{text}");
        assert!(
            text.contains("filename=image.png") || text.contains("filename=\"image.png\""),
            "{text}"
        );
        assert!(
            text.to_ascii_lowercase()
                .contains("content-disposition: attachment"),
            "{text}"
        );
    }

    #[test]
    fn parse_threading_headers_handles_folding_case_duplicates_and_reply_to_uniqueness() {
        let raw = concat!(
            "From: Alice <alice@example.com>, Bob <bob@example.com>\r\n",
            "MESSAGE-ID: <first@example.com>\r\n",
            "message-id: <second@example.com>\r\n",
            "In-Reply-To: <parent@example.com>\r\n",
            "IN-REPLY-TO: <ignored@example.com>\r\n",
            "References: <r1@example.com> <bad space>\r\n",
            " <r2@example.com>\r\n",
            "\t<r1@example.com> <r3@example.com>\r\n",
            "Reply-To: \"Doe, John\" <John.Doe@Example.com>\r\n",
            "\r\n",
            "body"
        );
        let parsed = parse_threading_headers(raw).expect("parse headers");
        assert_eq!(parsed.message_id, "<first@example.com>");
        assert_eq!(parsed.in_reply_to.as_deref(), Some("<parent@example.com>"));
        assert_eq!(
            parsed.references,
            vec![
                "<r1@example.com>".to_string(),
                "<r2@example.com>".to_string(),
                "<r3@example.com>".to_string()
            ]
        );
        assert_eq!(
            parsed.reply_to_addr.as_deref(),
            Some("John.Doe@Example.com")
        );
        assert_eq!(parsed.from_addr.as_deref(), Some("alice@example.com"));

        // LF-only 与无 Reply-To / From / In-Reply-To。
        let parsed =
            parse_threading_headers("message-id: <m@example.com>\n\nbody").expect("lf headers");
        assert_eq!(parsed.message_id, "<m@example.com>");
        assert_eq!(parsed.in_reply_to, None);
        assert!(parsed.references.is_empty());
        assert_eq!(parsed.reply_to_addr, None);
        assert_eq!(parsed.from_addr, None);

        // Reply-To 多个 / 含非法项 / 0 个均 None（不取第一个）。
        for value in [
            "a@example.com, b@example.com",
            "a@example.com, bad@",
            "group: a@example.com;",
        ] {
            let raw = format!("Message-ID: <m@example.com>\r\nReply-To: {value}\r\n\r\nbody");
            let parsed = parse_threading_headers(&raw).expect("parse reply-to");
            assert_eq!(parsed.reply_to_addr, None, "value={value}");
        }
        // From 取第一个顶层 mailbox（首项合法、后续非法仍取首项）。
        let parsed = parse_threading_headers(
            "Message-ID: <m@example.com>\r\nFrom: Bob <bob@example.com>, bad@\r\n\r\nbody",
        )
        .unwrap();
        assert_eq!(parsed.from_addr.as_deref(), Some("bob@example.com"));
        // 引号内逗号不拆项。
        let parsed = parse_threading_headers(
            "Message-ID: <m@example.com>\r\nFrom: \"Doe, John\" <john@example.com>, bob@example.com\r\n\r\nbody",
        )
        .unwrap();
        assert_eq!(parsed.from_addr.as_deref(), Some("john@example.com"));
        // 首项非法或缺失 → None，即使后续项合法。
        for value in [
            "bad@, bob@example.com",
            ", bob@example.com",
            " , bob@example.com",
        ] {
            let raw = format!("Message-ID: <m@example.com>\r\nFrom: {value}\r\n\r\nbody");
            let parsed = parse_threading_headers(&raw).expect("parse from");
            assert_eq!(parsed.from_addr, None, "value={value}");
        }
    }

    #[test]
    fn parse_threading_headers_skips_invalid_tokens_and_requires_valid_message_id() {
        let parsed = parse_threading_headers(
            "Message-ID: junk <bad token> <ok@example.com>\r\nIn-Reply-To: bad <>\r\nReferences: <>\r\n\r\nbody",
        )
        .unwrap();
        assert_eq!(parsed.message_id, "<ok@example.com>");
        // 非法 token 忽略，结果为空。
        assert_eq!(parsed.in_reply_to, None);
        assert!(parsed.references.is_empty());

        for raw in [
            "Subject: no id\r\n\r\nbody",
            "Message-ID: \r\n\r\nbody",
            "Message-ID: <bad space@example.com>\r\n\r\nbody",
            "Message-ID: <>\r\n\r\nbody",
            "Message-ID: <a@example.com>\r\n\r\nbody",
            "Message-ID: <a@example.com>",
        ] {
            if raw == "Message-ID: <a@example.com>\r\n\r\nbody" {
                continue; // 正常情况由上面的测试覆盖
            }
            let err = parse_threading_headers(raw).expect_err("must reject");
            assert!(matches!(err, Error::Protocol(_)), "raw={raw:?} err={err:?}");
            assert!(!err.to_string().contains("a@example.com"), "{err}");
        }
    }

    #[test]
    fn parse_threading_headers_enforces_size_token_and_control_limits() {
        // 内容 998 接受，999 拒绝。
        let ok_content = format!("{}@x", "a".repeat(996));
        assert_eq!(ok_content.chars().count(), 998);
        let ok_token = format!("<{ok_content}>");
        let raw = format!("Message-ID: {ok_token}\r\n\r\nbody");
        assert_eq!(parse_threading_headers(&raw).unwrap().message_id, ok_token);
        let too_long = format!("Message-ID: <{}@x>\r\n\r\nbody", "a".repeat(997));
        let err = parse_threading_headers(&too_long).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(!err.to_string().contains("aaaa"), "{err}");

        // References 256 接受，257 拒绝。
        let refs = (0..MAX_REFERENCES_TOKENS)
            .map(|i| format!("<r{i}@example.com>"))
            .collect::<Vec<_>>()
            .join(" ");
        let raw = format!("Message-ID: <m@example.com>\r\nReferences: {refs}\r\n\r\nbody");
        assert_eq!(
            parse_threading_headers(&raw).unwrap().references.len(),
            MAX_REFERENCES_TOKENS
        );
        let refs = (0..MAX_REFERENCES_TOKENS + 1)
            .map(|i| format!("<r{i}@example.com>"))
            .collect::<Vec<_>>()
            .join(" ");
        let raw = format!("Message-ID: <m@example.com>\r\nReferences: {refs}\r\n\r\nbody");
        let err = parse_threading_headers(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");

        // 头块 >256 KiB 拒绝。
        let padding = "x".repeat(MAX_HEADER_BLOCK_BYTES);
        let raw = format!("Message-ID: <m@example.com>\r\nX-Pad: {padding}\r\n\r\nbody");
        let err = parse_threading_headers(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");

        // NUL/控制字符与非法行拒绝，错误不含值。
        for raw in [
            "Message-ID: <m@example.com>\r\nX: a\0b\r\n\r\nbody",
            "Message-ID: <m@example.com>\r\nX: a\x01b\r\n\r\nbody",
            " Message-ID: <m@example.com>\r\n\r\nbody",
            "not a header\r\n\r\nbody",
            "Message-ID: <m@example.com>\r\nX: a\rb\r\n\r\nbody",
        ] {
            let err = parse_threading_headers(raw).expect_err("must reject");
            assert!(matches!(err, Error::Protocol(_)), "raw={raw:?} err={err:?}");
            assert!(!err.to_string().contains("m@example.com"), "{err}");
        }
    }

    fn assert_physical_lines_within_limit(raw: &[u8]) {
        assert_crlf_only(raw);
        let text = std::str::from_utf8(raw).expect("mime ascii/utf8");
        for line in text.split("\r\n") {
            assert!(
                line.len() <= 998,
                "header line exceeds 998 chars: len={} line={:?}",
                line.len(),
                &line[..line.len().min(80)]
            );
        }
    }

    #[test]
    fn outbound_threading_headers_are_written_only_when_present_in_all_builders() {
        let mut mail = base_mail();
        let references = vec![
            "<r1@example.com>".to_string(),
            "<r2@example.com>".to_string(),
        ];
        mail.in_reply_to = Some("<parent@example.com>".to_string());
        mail.references = references.clone();

        let plain = build_fixed(&mail);
        assert_crlf_only(&plain);
        assert_eq!(
            get_header(&plain, "In-Reply-To").as_deref(),
            Some("<parent@example.com>")
        );
        assert_eq!(
            get_header(&plain, "References").as_deref(),
            Some("<r1@example.com> <r2@example.com>")
        );

        let draft = build_draft_mail(&mail).expect("draft");
        assert_eq!(
            get_header(&draft, "In-Reply-To").as_deref(),
            Some("<parent@example.com>")
        );
        assert_eq!(
            get_header(&draft, "References").as_deref(),
            Some("<r1@example.com> <r2@example.com>")
        );

        let inner = build_smime_inner_mail(&mail).expect("inner");
        assert_eq!(
            get_header(&inner, "In-Reply-To").as_deref(),
            Some("<parent@example.com>")
        );
        assert_eq!(
            get_header(&inner, "References").as_deref(),
            Some("<r1@example.com> <r2@example.com>")
        );

        let outer =
            build_smime_outer(&mail, b"payload", "signed-data", "smime.p7s").expect("outer");
        assert_eq!(
            get_header(&outer, "In-Reply-To").as_deref(),
            Some("<parent@example.com>")
        );
        assert_eq!(
            get_header(&outer, "References").as_deref(),
            Some("<r1@example.com> <r2@example.com>")
        );

        // 无字段时不写头。
        let plain_absent = base_mail();
        for raw in [
            build_fixed(&plain_absent),
            build_draft_mail(&plain_absent).unwrap(),
            build_smime_inner_mail(&plain_absent).unwrap(),
            build_smime_outer(&plain_absent, b"p", "signed-data", "smime.p7s").unwrap(),
        ] {
            assert!(get_header(&raw, "In-Reply-To").is_none());
            assert!(get_header(&raw, "References").is_none());
        }
    }

    #[test]
    fn outbound_threading_header_validation_and_920_boundary() {
        let max_content = "a".repeat(MAX_OUTBOUND_MESSAGE_ID_TOKEN_CHARS);
        let max_token = format!("<{max_content}>");
        let mut mail = base_mail();
        mail.in_reply_to = Some(max_token.clone());
        let raw = try_build_fixed(&mail).expect("920 accepted");
        assert_eq!(
            get_header(&raw, "In-Reply-To").as_deref(),
            Some(max_token.as_str())
        );
        assert_physical_lines_within_limit(&raw);

        let too_long = format!("<{}>", "a".repeat(MAX_OUTBOUND_MESSAGE_ID_TOKEN_CHARS + 1));
        for bad in [
            too_long,
            "no-brackets".to_string(),
            "<a@example.com> <b@example.com>".to_string(),
            "<a@example.com>\r\nX-Injected: 1".to_string(),
            "<a\0b>".to_string(),
            "<a b>".to_string(),
            "<a<b>".to_string(),
            "<>".to_string(),
            " <a@example.com>".to_string(),
        ] {
            let mut mail = base_mail();
            mail.in_reply_to = Some(bad.clone());
            let err = try_build_fixed(&mail).expect_err("invalid In-Reply-To");
            assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
            assert!(!err.to_string().contains("X-Injected"), "{err}");
            assert!(!err.to_string().contains("a@example.com"), "{err}");

            let mut mail = base_mail();
            mail.references = vec!["<ok@example.com>".to_string(), bad.clone()];
            let err = try_build_fixed(&mail).expect_err("invalid References token");
            assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        }
    }

    #[test]
    fn outbound_references_fold_without_splitting_tokens_or_exceeding_998() {
        // 多个长 token，总长度远超 76 列，验证 mail-builder Raw 折行保留完整 token。
        let tokens: Vec<String> = (0..40)
            .map(|i| format!("<{}-{i}@example.com>", "x".repeat(200)))
            .collect();
        let mut mail = base_mail();
        mail.in_reply_to = Some(format!("<{}@example.com>", "y".repeat(400)));
        mail.references = tokens.clone();
        let raw = try_build_fixed(&mail).expect("folded headers");
        assert_physical_lines_within_limit(&raw);
        let references = get_header(&raw, "References").expect("References header");
        let unfolded: Vec<&str> = references.split_whitespace().collect();
        assert_eq!(
            unfolded,
            tokens.iter().map(String::as_str).collect::<Vec<_>>()
        );
        // 确认确实发生了折行。
        let text = std::str::from_utf8(&raw).unwrap();
        let references_start = text.find("References:").expect("References position");
        let references_end = text[references_start..]
            .find("\r\n\r\n")
            .map(|offset| references_start + offset)
            .unwrap_or(text.len());
        let block = &text[references_start..references_end];
        assert!(block.contains("\r\n\t"), "expected folding: {block:?}");

        // 单 token 接近 920 上限时物理行仍 ≤998。
        let mut mail = base_mail();
        mail.in_reply_to = Some(max_token_920());
        let raw = try_build_fixed(&mail).expect("max token");
        assert_physical_lines_within_limit(&raw);
    }

    fn max_token_920() -> String {
        format!(
            "<{}@example.com>",
            "a".repeat(MAX_OUTBOUND_MESSAGE_ID_TOKEN_CHARS - "@example.com".len())
        )
    }

    #[test]
    fn outbound_references_long_token_starting_at_column_76_folds_within_998() {
        // 4 个 15 字符短 token 加 3 个分隔空格共 63 字符，再加 "References: "(12)
        // 与一个空格，长 token 前已有 76 字节，920 字符长 token 从第 77 列（76 列附近）
        // 开始；mail-builder Raw 只在 ≥76 列的空白处折行，而长 token 内部没有空白，
        // 因此整行长度正好达到 998 上限且在 token 之后折行。
        let leading = vec![
            "<a@example.com>".to_string(),
            "<b@example.com>".to_string(),
            "<c@example.com>".to_string(),
            "<d@example.com>".to_string(),
        ];
        let long = max_token_920();
        let trailing = "<z@example.com>".to_string();
        let mut tokens = leading;
        tokens.push(long.clone());
        tokens.push(trailing.clone());

        let mut mail = base_mail();
        mail.references = tokens.clone();
        let raw = try_build_fixed(&mail).expect("long References token near column 76");
        assert_physical_lines_within_limit(&raw);

        let references = get_header(&raw, "References").expect("References header");
        let unfolded: Vec<&str> = references.split_whitespace().collect();
        assert_eq!(
            unfolded,
            tokens.iter().map(String::as_str).collect::<Vec<_>>()
        );

        let text = std::str::from_utf8(&raw).unwrap();
        let references_start = text.find("References:").expect("References position");
        let references_end = text[references_start..]
            .find("\r\n\r\n")
            .map(|offset| references_start + offset)
            .unwrap_or(text.len());
        let block = &text[references_start..references_end];
        assert!(block.contains("\r\n\t"), "expected folding: {block:?}");

        let mut lines: Vec<&str> = Vec::new();
        for line in block.split("\r\n") {
            if lines.is_empty() || line.starts_with('\t') || line.starts_with(' ') {
                lines.push(line);
            } else {
                break;
            }
        }
        assert_eq!(
            lines.len(),
            2,
            "expected one fold after long token: {block:?}"
        );
        let long_start = lines[0]
            .find(&long)
            .expect("long token on first physical line");
        assert_eq!(long_start, 76, "76 bytes precede the long token");
        assert_eq!(lines[0].len(), 998, "physical line reaches 998 boundary");
        assert!(
            lines[0].ends_with(&long),
            "long token not split across lines"
        );
        assert_eq!(lines[1].trim_start(), trailing.as_str());
    }
}
