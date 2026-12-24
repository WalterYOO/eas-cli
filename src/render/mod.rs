//! P15 读信展示渲染层（DESIGN.md §6.1）：共享视图模型 + 三种渲染器。
//!
//! - [`text`]：默认 human 终端富文本视图；
//! - [`agent`]：`--agent` 结构化 JSON（`eas-blocks-v1`）；
//! - [`preview`]：`--open` 本地只读 HTML 预览页。
//!
//! 三种渲染器共享 [`ReadContent`]：正文来源（外层 HTML/纯文本或 S/MIME 权威内层）、
//! 共享 `DocAst`、统一附件/内嵌图片视图与 warnings；所有进入输出的文本都在渲染前
//! 经 [`crate::html_doc::sanitize_text`] 净化控制字符/转义序列。

pub mod agent;
pub mod preview;
pub mod text;

use serde::Serialize;

use crate::html_doc::{self, DocAst, DocImage, DocLink};
use crate::smime::{InnerMime, SmimeResult};
use crate::store::{is_non_whitespace_html, StoredAttachment, StoredMessage};

/// 附件来源：邮件自身 DB 附件或 S/MIME 内层 MIME part。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentSource {
    Message,
    SmimeInner,
}

impl AttachmentSource {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::SmimeInner => "smime_inner",
        }
    }
}

/// 统一附件/内嵌图片视图（`--agent` 对象字段 + `--open` 头部清单/内层附件写入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentEntry {
    /// `source == Message` 时的本地 attachment id；内层附件为 `None`。
    pub id: Option<i64>,
    pub name: String,
    /// 字节数（未知时 0；内层附件为 `InnerPart.size`）。
    pub size: u64,
    pub inline: bool,
    pub content_id: Option<String>,
    pub source: AttachmentSource,
    /// 内层 MIME 遍历顺序 0-based；邮件自身附件为 `None`。
    pub index: Option<usize>,
    /// 以下为预览/展示所需的附加信息，不进入 `--agent` 的附件对象。
    pub local_path: Option<String>,
    pub file_reference: Option<String>,
    /// 仅 S/MIME 内层附件有 MIME 类型。
    pub mime: Option<String>,
    /// 仅 S/MIME 内层附件携带内存字节（不落盘、不写库）。
    pub data: Option<Vec<u8>>,
    /// 内层附件原始文件名（用于预览扩展名三重校验）。
    pub inner_filename: Option<String>,
}

impl AttachmentEntry {
    pub fn display_size(&self) -> String {
        format_bytes(self.size)
    }
}

/// 正文来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadBody {
    Html(String),
    Text(String),
    Empty,
}

impl ReadBody {
    pub fn html(&self) -> Option<&str> {
        match self {
            Self::Html(html) => Some(html.as_str()),
            _ => None,
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text.as_str()),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Html(html) => html.trim().is_empty(),
            Self::Text(text) => text.trim().is_empty(),
            Self::Empty => true,
        }
    }
}

/// 渲染器共享的读信视图。
#[derive(Debug, Clone)]
pub struct ReadContent {
    pub message: StoredMessage,
    pub folder_name: String,
    pub folder_id: i64,
    pub body: ReadBody,
    pub ast: DocAst,
    pub smime: Option<SmimeResult>,
    pub attachments: Vec<AttachmentEntry>,
    /// 正文实际引用到的 `inline: true` 项，按首次出现顺序去重。
    pub inline_images: Vec<AttachmentEntry>,
    pub warnings: Vec<String>,
    pub truncated: bool,
    /// 正文是否来自 S/MIME 权威内层（加密/opaque signedData）。
    pub authoritative_inner: bool,
}

/// 构造 [`ReadContent`] 的输入（由 P15 读信流程产出）。
#[derive(Debug, Clone)]
pub struct ReadContentInput {
    pub message: StoredMessage,
    pub folder_name: String,
    pub folder_id: i64,
    pub authoritative_inner: bool,
    pub smime: Option<SmimeResult>,
    pub extra_warnings: Vec<String>,
    pub truncated: bool,
}

impl ReadContent {
    pub fn body_html(&self) -> Option<&str> {
        self.body.html()
    }

    pub fn body_text(&self) -> Option<&str> {
        self.body.text()
    }

    /// 正文中安全链接（给 `--agent` 的 `links`）。
    pub fn links(&self) -> &[DocLink] {
        &self.ast.links
    }

    /// 解析正文图片对应的附件项名称（供 block image / 占位显示）。
    pub fn image_display_name(&self, image: &DocImage) -> String {
        if let Some(entry) = self.find_attachment_for_cid(image.content_id.as_deref(), false) {
            return entry.name.clone();
        }
        if let Some(name) = image.name.as_deref().filter(|name| !name.trim().is_empty()) {
            return sanitize_inline(name);
        }
        if let Some(alt) = Some(image.alt.as_str()).filter(|alt| !alt.trim().is_empty()) {
            return sanitize_inline(alt);
        }
        image
            .content_id
            .as_deref()
            .map(sanitize_inline)
            .unwrap_or_else(|| "未命名图片".to_string())
    }

    /// 按 CID 查找附件项；`require_inline` 为 true 时仅匹配 `inline: true` 项。
    /// 权威内层模式下只在 `source == SmimeInner` 中查找，避免命中外层同名 CID。
    pub fn find_attachment_for_cid(
        &self,
        content_id: Option<&str>,
        require_inline: bool,
    ) -> Option<&AttachmentEntry> {
        let want = content_id.and_then(html_doc::normalize_content_id)?;
        let source = if self.authoritative_inner {
            AttachmentSource::SmimeInner
        } else {
            AttachmentSource::Message
        };
        let index = find_cid_attachment_index(&self.attachments, source, require_inline, &want)?;
        self.attachments.get(index)
    }
}

/// 在附件列表中按 CID 查找索引：先做精确匹配；仅当没有精确匹配时才回退到
/// ASCII 大小写不敏感匹配（保持附件顺序）。调用方应传入已规范化的 `cid`。
pub(crate) fn find_cid_attachment_index(
    attachments: &[AttachmentEntry],
    source: AttachmentSource,
    require_inline: bool,
    cid: &str,
) -> Option<usize> {
    let in_scope =
        |entry: &AttachmentEntry| entry.source == source && (!require_inline || entry.inline);
    let exact = attachments.iter().position(|entry| {
        in_scope(entry)
            && entry
                .content_id
                .as_deref()
                .is_some_and(|value| value == cid)
    });
    exact.or_else(|| {
        attachments.iter().position(|entry| {
            in_scope(entry)
                && entry
                    .content_id
                    .as_deref()
                    .is_some_and(|value| cid_matches(value, cid))
        })
    })
}

/// 构建共享读信视图：选择正文（权威内层或外层）、收集 warnings、合并附件与内嵌图。
pub fn build_read_content(input: ReadContentInput) -> ReadContent {
    let ReadContentInput {
        message,
        folder_name,
        folder_id,
        authoritative_inner,
        smime,
        extra_warnings,
        truncated,
    } = input;

    let mut warnings: Vec<String> = Vec::new();
    for warning in extra_warnings {
        push_warning_unique(&mut warnings, &warning);
    }

    if let Some(result) = &smime {
        if let Some(warning) = &result.warning {
            push_warning_unique(&mut warnings, warning);
        }
        if let Some(error) = &result.error {
            push_warning_unique(&mut warnings, error);
        }
        if matches!(result.status, crate::smime::SmimeStatus::VerificationFailed) {
            let warning = result
                .error
                .clone()
                .unwrap_or_else(|| "S/MIME signature verification failed".to_string());
            push_warning_unique(&mut warnings, &warning);
        }
        if let Some(inner) = &result.inner {
            for warning in &inner.warnings {
                push_warning_unique(&mut warnings, warning);
            }
        }
    }

    let body = choose_body(&message, smime.as_ref(), authoritative_inner);

    match &body {
        ReadBody::Html(html) => {
            if html.trim().is_empty() {
                push_warning_unique(&mut warnings, "no body content available");
            }
        }
        ReadBody::Text(text) => {
            if text.trim().is_empty() {
                push_warning_unique(&mut warnings, "no body content available");
            } else if !warnings.iter().any(|warning| {
                warning.contains("only plain text") || warning.contains("no HTML body")
            }) {
                push_warning_unique(
                    &mut warnings,
                    "no HTML body available; showing plain-text body",
                );
            }
        }
        ReadBody::Empty => {
            push_warning_unique(&mut warnings, "no body content available");
        }
    }

    if truncated {
        push_warning_unique(
            &mut warnings,
            "message body is truncated or only partially fetched",
        );
    }

    let html = body.html();
    let text = body.text().or_else(|| {
        if authoritative_inner {
            smime
                .as_ref()
                .and_then(|result| result.body_text.as_deref())
        } else {
            message.body_text.as_deref()
        }
    });
    let ast = html_doc::parse_body(html, text);
    for warning in &ast.warnings {
        push_warning_unique(&mut warnings, warning);
    }

    let mut attachments = Vec::new();
    let mut missing_message_names = 0usize;
    for attachment in &message.attachments {
        attachments.push(message_attachment_entry(
            attachment,
            &mut missing_message_names,
        ));
    }
    if authoritative_inner {
        if let Some(inner) = smime.as_ref().and_then(|result| result.inner.as_ref()) {
            append_inner_attachments(&mut attachments, inner);
        }
    }

    let mut inline_images = Vec::new();
    type InlineImageKey = (AttachmentSource, Option<i64>, Option<usize>, Option<String>);
    let mut seen_entries: Vec<InlineImageKey> = Vec::new();
    let source = if authoritative_inner {
        AttachmentSource::SmimeInner
    } else {
        AttachmentSource::Message
    };
    for image in &ast.images {
        let Some(cid) = image.content_id.as_deref() else {
            continue;
        };
        let entry_index = html_doc::normalize_content_id(cid)
            .and_then(|want| find_cid_attachment_index(&attachments, source, true, &want));
        let Some(entry_index) = entry_index else {
            push_warning_unique(
                &mut warnings,
                &format!(
                    "inline image referenced in body not found in attachments: {}",
                    sanitize_inline(cid)
                ),
            );
            continue;
        };
        let entry = &attachments[entry_index];
        let key = (
            entry.source,
            entry.id,
            entry.index,
            entry.content_id.clone(),
        );
        if seen_entries.contains(&key) {
            continue;
        }
        seen_entries.push(key);
        inline_images.push(entry.clone());
    }

    ReadContent {
        message,
        folder_name: sanitize_inline(&folder_name),
        folder_id,
        body,
        ast,
        smime,
        attachments,
        inline_images,
        warnings,
        truncated,
        authoritative_inner,
    }
}

fn choose_body(
    message: &StoredMessage,
    smime: Option<&SmimeResult>,
    authoritative_inner: bool,
) -> ReadBody {
    if authoritative_inner {
        if let Some(inner) = smime.and_then(|result| result.inner.as_ref()) {
            if let Some(html) = inner
                .html
                .as_deref()
                .filter(|html| is_non_whitespace_html(html))
            {
                return ReadBody::Html(html.to_string());
            }
            if let Some(text) = inner.text.as_deref().filter(|text| !text.trim().is_empty()) {
                return ReadBody::Text(text.to_string());
            }
        }
        if let Some(text) = smime
            .and_then(|result| result.body_text.as_deref())
            .filter(|text| !text.trim().is_empty())
        {
            return ReadBody::Text(text.to_string());
        }
        return ReadBody::Empty;
    }
    if let Some(html) = message
        .body_html
        .as_deref()
        .filter(|html| is_non_whitespace_html(html))
    {
        return ReadBody::Html(html.to_string());
    }
    if let Some(text) = message
        .body_text
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        return ReadBody::Text(text.to_string());
    }
    ReadBody::Empty
}

fn message_attachment_entry(
    attachment: &StoredAttachment,
    missing_names: &mut usize,
) -> AttachmentEntry {
    let name = attachment
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(sanitize_inline)
        .unwrap_or_else(|| {
            *missing_names += 1;
            format!("attachment-{missing_names}")
        });
    let content_id = attachment
        .content_id
        .as_deref()
        .and_then(html_doc::normalize_content_id);
    AttachmentEntry {
        id: Some(attachment.id),
        name,
        size: attachment.size.unwrap_or(0) as u64,
        inline: attachment.is_inline,
        content_id,
        source: AttachmentSource::Message,
        index: None,
        local_path: attachment.local_path.clone(),
        file_reference: Some(attachment.file_reference.clone()),
        mime: None,
        data: None,
        inner_filename: None,
    }
}

fn append_inner_attachments(entries: &mut Vec<AttachmentEntry>, inner: &InnerMime) {
    let mut missing_names = 0usize;
    for (next_index, (part, is_inline)) in inner.ordered_parts().into_iter().enumerate() {
        let name = part
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(sanitize_inline)
            .unwrap_or_else(|| {
                missing_names += 1;
                format!("attachment-{missing_names}")
            });
        let content_id = part
            .content_id
            .as_deref()
            .and_then(html_doc::normalize_content_id);
        entries.push(AttachmentEntry {
            id: None,
            name,
            size: part.size as u64,
            inline: is_inline,
            content_id,
            source: AttachmentSource::SmimeInner,
            index: Some(next_index),
            local_path: None,
            file_reference: None,
            mime: Some(part.mime.clone()),
            data: Some(part.data.clone()),
            inner_filename: part.filename.clone(),
        });
    }
}

fn push_warning_unique(warnings: &mut Vec<String>, message: &str) {
    let cleaned = sanitize_inline(message);
    if cleaned.is_empty() {
        return;
    }
    if !warnings.iter().any(|existing| existing == &cleaned) {
        warnings.push(cleaned);
    }
}

pub fn cid_matches(left: &str, right: &str) -> bool {
    left == right || left.eq_ignore_ascii_case(right)
}

/// 清理单行文本（移除控制字符/转义序列并压平换行使输出不可注入控制序列）。
pub fn sanitize_inline(input: &str) -> String {
    let cleaned = html_doc::sanitize_text(input);
    let mut out = String::with_capacity(cleaned.len());
    for ch in cleaned.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' {
            if !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

/// 保留多行结构的净化（正文/代码）：清理 C0/C1 与 ESC/CSI/OSC，`\n`/`\t` 保留。
pub fn sanitize_multiline(input: &str) -> String {
    html_doc::sanitize_text(input)
}

/// HTML 文本/属性转义。
pub fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// 稳定哈希（FNV-1a 64-bit，十六进制），用于预览目录名/账号目录以避免路径冲突。
pub fn stable_hash(input: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// 人类可读字节大小（用于终端/预览头栏）。
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// 解析地址字符串为 `(name, address)`；解析失败时 `name=None, address=raw.trim()`。
pub fn parse_address_parts(raw: &str) -> (Option<String>, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    match crate::mime::parse_mailbox(trimmed) {
        Ok(mailbox) => (
            mailbox.display_name.map(|name| sanitize_inline(&name)),
            Some(sanitize_inline(&mailbox.address)),
        ),
        Err(_) => (None, Some(sanitize_inline(trimmed))),
    }
}

/// 将 `received_at` 规范化为 RFC 3339 UTC（秒精度，`Z` 后缀）；缺失/非法返回 `None`。
pub fn normalize_rfc3339_utc(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = chrono::DateTime::parse_from_rfc3339(raw).ok()?;
    Some(
        parsed
            .with_timezone(&chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
}

/// 正文引用到的 `cid:`（按 AST 图片首次出现顺序，规范化且去重）。
#[allow(dead_code)]
pub fn body_cid_references(content: &ReadContent) -> Vec<String> {
    let mut cids = Vec::new();
    for image in &content.ast.images {
        let Some(cid) = image
            .content_id
            .as_deref()
            .and_then(html_doc::normalize_content_id)
        else {
            continue;
        };
        if !cids.iter().any(|existing: &String| existing == &cid) {
            cids.push(cid);
        }
    }
    cids
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::store::StoredMessage;

    pub(crate) fn stored_message() -> StoredMessage {
        StoredMessage {
            id: 101,
            folder_id: 7,
            server_id: "1:EXAMPLE".to_string(),
            subject: Some("示例主题".to_string()),
            from_addr: Some("发件人示例 <sender@example.com>".to_string()),
            to_addrs: vec!["收件人示例 <recipient@example.com>".to_string()],
            cc_addrs: Vec::new(),
            received_at: Some("2026-01-02T03:04:05+08:00".to_string()),
            read: false,
            importance: 1,
            message_class: Some("IPM.Note".to_string()),
            body_text: None,
            body_state: "full".to_string(),
            body_html: None,
            html_state: "missing".to_string(),
            body_is_html: false,
            internet_message_id: None,
            in_reply_to: None,
            references_header: None,
            reply_to_addr: None,
            has_attachments: false,
            smime: None,
            attachments: Vec::new(),
        }
    }

    pub(crate) fn content_with_html(
        html: Option<&str>,
        text: Option<&str>,
        mut message: StoredMessage,
    ) -> ReadContent {
        message.body_html = html.map(str::to_string);
        message.body_text = text.map(str::to_string);
        message.html_state = if html.is_some() { "full" } else { "missing" }.to_string();
        message.body_state = if text.is_some() { "full" } else { "missing" }.to_string();
        build_read_content(ReadContentInput {
            folder_name: "Inbox".to_string(),
            folder_id: message.folder_id,
            message,
            authoritative_inner: false,
            smime: None,
            extra_warnings: Vec::new(),
            truncated: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::stored_message;
    use super::*;
    use crate::smime::{InnerMime, InnerPart, InnerPartSlot, SmimeKind, SmimeResult, SmimeStatus};
    use crate::store::StoredAttachment;

    fn inline_attachment(id: i64, name: &str, cid: &str) -> StoredAttachment {
        StoredAttachment {
            id,
            display_name: Some(name.to_string()),
            file_reference: format!("ref-{id}"),
            size: Some(4),
            is_inline: true,
            content_id: Some(cid.to_string()),
            local_path: None,
        }
    }

    fn inner_part(filename: &str) -> InnerPart {
        InnerPart {
            content_id: None,
            filename: Some(filename.to_string()),
            mime: "application/octet-stream".to_string(),
            size: 4,
            data: b"data".to_vec(),
        }
    }

    #[test]
    fn inline_images_prefer_exact_cid_in_both_attachment_orders() {
        for order in [
            [("lower.png", "cidX"), ("upper.gif", "CIDX")],
            [("upper.gif", "CIDX"), ("lower.png", "cidX")],
        ] {
            for (request, expected) in [
                ("cidX", "lower.png"),
                ("CIDX", "upper.gif"),
                ("Cidx", order[0].0),
            ] {
                let mut message = stored_message();
                message.attachments = order
                    .iter()
                    .enumerate()
                    .map(|(index, (name, cid))| inline_attachment(index as i64 + 1, name, cid))
                    .collect();
                message.body_html = Some(format!("<p><img src=\"cid:{request}\"></p>"));
                message.html_state = "full".to_string();
                let content = build_read_content(ReadContentInput {
                    message,
                    folder_name: "Inbox".to_string(),
                    folder_id: 7,
                    authoritative_inner: false,
                    smime: None,
                    extra_warnings: Vec::new(),
                    truncated: false,
                });
                assert_eq!(
                    content.inline_images.len(),
                    1,
                    "order={order:?} request={request}"
                );
                assert_eq!(
                    content.inline_images[0].name, expected,
                    "order={order:?} request={request}"
                );
                let found = content
                    .find_attachment_for_cid(Some(&format!("cid:{request}")), true)
                    .unwrap_or_else(|| panic!("missing attachment for {request}"));
                assert_eq!(found.name, expected, "order={order:?} request={request}");
            }
        }
    }

    #[test]
    fn unmatched_cid_warning_is_deduped_and_reaches_human_and_agent_outputs() {
        let mut message = stored_message();
        message.attachments = vec![inline_attachment(1, "present.png", "present")];
        message.body_html = Some(
            "<p><img src=\"cid:missing-cid\"><img src=\"cid:missing-cid\"><img src=\"cid:present\"></p>"
                .to_string(),
        );
        message.html_state = "full".to_string();
        let content = build_read_content(ReadContentInput {
            message,
            folder_name: "Inbox".to_string(),
            folder_id: 7,
            authoritative_inner: false,
            smime: None,
            extra_warnings: Vec::new(),
            truncated: false,
        });
        let missing_warnings: Vec<_> = content
            .warnings
            .iter()
            .filter(|warning| warning.contains("not found in attachments: missing-cid"))
            .collect();
        assert_eq!(missing_warnings.len(), 1, "warnings={:?}", content.warnings);
        assert_eq!(content.inline_images.len(), 1);

        let text = crate::render::text::render_text(
            &content,
            &crate::render::text::TextRenderOptions::plain(100),
        );
        assert_eq!(
            text.matches("not found in attachments: missing-cid")
                .count(),
            1,
            "text={text}"
        );
        let agent = crate::render::agent::render_agent_json(&content).unwrap();
        let value: serde_json::Value = serde_json::from_str(&agent).unwrap();
        let warnings = value["warnings"].as_array().unwrap();
        assert_eq!(
            warnings
                .iter()
                .filter(|warning| warning
                    .as_str()
                    .unwrap()
                    .contains("not found in attachments: missing-cid"))
                .count(),
            1,
            "agent={agent}"
        );
    }

    #[test]
    fn inner_attachment_index_preserves_interleaved_mime_traversal_order() {
        let inner = InnerMime {
            html: Some("<p>inner</p>".to_string()),
            inline_parts: vec![inner_part("inline-a.png"), inner_part("inline-b.gif")],
            attachments: vec![inner_part("attach-1.pdf"), inner_part("attach-2.txt")],
            part_order: vec![
                InnerPartSlot {
                    inline: false,
                    index: 0,
                },
                InnerPartSlot {
                    inline: true,
                    index: 0,
                },
                InnerPartSlot {
                    inline: false,
                    index: 1,
                },
                InnerPartSlot {
                    inline: true,
                    index: 1,
                },
            ],
            ..InnerMime::default()
        };
        let smime = SmimeResult {
            kind: SmimeKind::Encrypted,
            status: SmimeStatus::Decrypted,
            backend: None,
            signer: None,
            body_text: None,
            warning: None,
            error: None,
            body_authoritative: true,
            inner: Some(inner),
        };
        let content = build_read_content(ReadContentInput {
            message: stored_message(),
            folder_name: "Inbox".to_string(),
            folder_id: 7,
            authoritative_inner: true,
            smime: Some(smime),
            extra_warnings: Vec::new(),
            truncated: false,
        });
        let observed: Vec<(&str, Option<usize>, bool)> = content
            .attachments
            .iter()
            .map(|entry| (entry.name.as_str(), entry.index, entry.inline))
            .collect();
        assert_eq!(
            observed,
            vec![
                ("attach-1.pdf", Some(0), false),
                ("inline-a.png", Some(1), true),
                ("attach-2.txt", Some(2), false),
                ("inline-b.gif", Some(3), true),
            ]
        );
        assert!(content
            .attachments
            .iter()
            .all(|entry| entry.source == AttachmentSource::SmimeInner));
    }
}
