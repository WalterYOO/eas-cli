//! 共享原始 EML 导入预处理（DESIGN.md §7.2 P13）。
//!
//! 协议/IO 解耦：文件读取受控（仅普通文件、上限 64 MiB）；结构校验、顶层 From 校验、
//! `--fix-from` 重写与顶层收件人解析均为纯函数。错误信息不包含正文或 Bcc 地址。

use std::fs;
use std::io::Read;
use std::path::Path;

use base64::Engine as _;

use crate::address::parse_address_list;
use crate::error::{Error, Result};
use crate::html_text::html_to_text;
use crate::mime::{validate_bare_address, MAX_HEADER_BLOCK_BYTES};

/// 原始 EML 文件最大字节数（与 MIME Fetch 响应上限一致：64 MiB）。
pub const MAX_RAW_EML_BYTES: usize = 64 * 1024 * 1024;
const MAX_DETECTED_FROM_CHARS: usize = 256;

/// 顶层 From 校验结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromCheck {
    /// 恰好一个合法地址，且裸地址与当前账号大小写不敏感一致。
    Matched { address: String },
    /// 恰好一个合法地址，但与当前账号不一致。
    Mismatch { address: String },
    /// 无顶层 From 头。
    Missing,
    /// 多个 From 头、From 内多个地址、非法项/解析失败（含空值）。
    Invalid {
        detected: Option<String>,
        reason: String,
    },
}

impl FromCheck {
    pub fn is_matched(&self) -> bool {
        matches!(self, Self::Matched { .. })
    }

    /// 状态名（`matched` / `mismatch` / `missing` / `invalid`；测试断言用）。
    #[cfg(test)]
    pub fn state_name(&self) -> &'static str {
        match self {
            Self::Matched { .. } => "matched",
            Self::Mismatch { .. } => "mismatch",
            Self::Missing => "missing",
            Self::Invalid { .. } => "invalid",
        }
    }

    /// 检测到的 From（用于错误/输出；missing 为 `None`）。
    pub fn detected(&self) -> Option<&str> {
        match self {
            Self::Matched { address } | Self::Mismatch { address } => Some(address),
            Self::Missing => None,
            Self::Invalid { detected, .. } => detected.as_deref(),
        }
    }
}

/// 校验并（按需）修正后的原始 EML。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedRawEml {
    /// 最终 MIME 字节（已匹配/未修正时与输入逐字节一致）。
    pub mime: Vec<u8>,
    /// 是否重写了顶层 From 头。
    pub from_corrected: bool,
    /// 原顶层 From（match/mismatch 为裸地址；invalid 为检测到的原始值；missing 为 None）。
    pub from_original: Option<String>,
    /// 最终生效的 From 地址（当前账号邮箱）。
    pub from_final: String,
}

/// 顶层 To/Cc/Bcc 解析结果（裸 addr-spec，保留原大小写）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawRecipients {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
}

struct ParsedRaw<'a> {
    text: &'a str,
    lines: Vec<&'a str>,
    sep: usize,
}

struct HeaderField {
    name: String,
    value: String,
}

/// 读取原始 EML 文件：仅普通文件（拒绝目录/设备/FIFO/符号链接与 `-` 标准输入）、
/// 非空、上限 [`MAX_RAW_EML_BYTES`]。
pub fn read_raw_eml_file(path: &Path) -> Result<Vec<u8>> {
    if path == Path::new("-") {
        return Err(Error::InvalidInput(
            "raw EML input must be a file path (standard input `-` is not supported)".to_string(),
        ));
    }
    let link_meta = fs::symlink_metadata(path).map_err(|err| {
        Error::InvalidInput(format!(
            "failed to read raw EML file {}: {err}",
            path.display()
        ))
    })?;
    let link_type = link_meta.file_type();
    if link_type.is_symlink() {
        return Err(Error::InvalidInput(format!(
            "raw EML path must be a regular file, not a symlink: {}",
            path.display()
        )));
    }
    if !link_type.is_file() {
        return Err(Error::InvalidInput(format!(
            "raw EML path must be a regular file (directories, devices, and FIFOs are not supported): {}",
            path.display()
        )));
    }
    if link_meta.len() > MAX_RAW_EML_BYTES as u64 {
        return Err(too_large_error());
    }

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let file = options.open(path).map_err(|err| {
        Error::InvalidInput(format!(
            "failed to read raw EML file {}: {err}",
            path.display()
        ))
    })?;
    let meta = file.metadata().map_err(|err| {
        Error::InvalidInput(format!(
            "failed to inspect raw EML file {}: {err}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(Error::InvalidInput(format!(
            "raw EML path must be a regular file: {}",
            path.display()
        )));
    }
    if meta.len() > MAX_RAW_EML_BYTES as u64 {
        return Err(too_large_error());
    }
    let mut bytes = Vec::new();
    let mut reader = file.take((MAX_RAW_EML_BYTES as u64) + 1);
    reader.read_to_end(&mut bytes).map_err(|err| {
        Error::InvalidInput(format!(
            "failed to read raw EML file {}: {err}",
            path.display()
        ))
    })?;
    if bytes.len() > MAX_RAW_EML_BYTES {
        return Err(too_large_error());
    }
    if bytes.is_empty() {
        return Err(Error::InvalidInput("raw EML must not be empty".to_string()));
    }
    Ok(bytes)
}

fn too_large_error() -> Error {
    Error::InvalidInput(format!(
        "raw EML exceeds maximum allowed size of {MAX_RAW_EML_BYTES} bytes (64 MiB)"
    ))
}

/// 校验原始 EML 结构：非空、≤64 MiB、合法 UTF-8/ASCII、CRLF-only、存在 `\r\n\r\n`
/// 头体分隔、顶层头块 ≤256 KiB 且头行语法合法。不归一化、不重编码。
pub fn validate_raw_eml(raw: &[u8]) -> Result<()> {
    parse_structure(raw).map(|_| ())
}

/// 校验结构并解析顶层 From 与当前账号比较（纯函数）。
pub fn check_from(raw: &[u8], account_email: &str) -> Result<FromCheck> {
    let structure = parse_structure(raw)?;
    Ok(check_from_in(&structure, account_email))
}

/// 仅重写顶层 From：删除所有顶层 From 字段（含折叠续行），在首个原位置写入
/// `From: <account_email>`；无 From 时插入头块最前。其余字节逐字节不变。
pub fn fix_from(raw: &[u8], account_email: &str) -> Result<Vec<u8>> {
    validate_account_email(account_email)?;
    let structure = parse_structure(raw)?;
    if check_from_in(&structure, account_email).is_matched() {
        return Ok(raw.to_vec());
    }
    Ok(rewrite_from(&structure, account_email))
}

/// 完整的原始 EML 导入预处理：校验结构 → From 校验 → 未匹配时仅在 `fix_from=true`
/// 下重写顶层 From；否则返回 `InvalidInput`（含账号、检测到的 From 与 `--fix-from` 提示）。
pub fn prepare_raw_eml(
    raw: &[u8],
    account_email: &str,
    allow_fix_from: bool,
) -> Result<PreparedRawEml> {
    validate_account_email(account_email)?;
    let check = check_from(raw, account_email)?;
    if check.is_matched() {
        return Ok(PreparedRawEml {
            mime: raw.to_vec(),
            from_corrected: false,
            from_original: check.detected().map(str::to_string),
            from_final: account_email.to_string(),
        });
    }
    if !allow_fix_from {
        return Err(from_rejection_error(&check, account_email));
    }
    let mime = fix_from(raw, account_email)?;
    Ok(PreparedRawEml {
        mime,
        from_corrected: true,
        from_original: check.detected().map(str::to_string),
        from_final: account_email.to_string(),
    })
}

/// 解析最终 MIME 顶层 To/Cc/Bcc（含重复/折叠头）。任一非法项或无任何合法收件人报
/// `InvalidInput`；不修改/增删收件人头，错误不包含地址或正文。
pub fn parse_top_level_recipients(mime: &[u8]) -> Result<RawRecipients> {
    let structure = parse_structure(mime)?;
    let fields = collect_fields(&structure.lines);
    let parse_field = |header: &str, name: &str| -> Result<Vec<String>> {
        let mut out = Vec::new();
        for field in fields.iter().filter(|field| field.name == name) {
            let parsed = parse_address_list(&field.value);
            if !parsed.invalid.is_empty() {
                return Err(Error::InvalidInput(format!(
                    "invalid address item in top-level {header} header ({} invalid item(s))",
                    parsed.invalid.len()
                )));
            }
            out.extend(parsed.addresses);
        }
        Ok(out)
    };
    let to = parse_field("To", "to")?;
    let cc = parse_field("Cc", "cc")?;
    let bcc = parse_field("Bcc", "bcc")?;
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return Err(Error::InvalidInput(
            "raw EML has no valid top-level recipients in To/Cc/Bcc headers".to_string(),
        ));
    }
    Ok(RawRecipients { to, cc, bcc })
}

/// 解析顶层首个 Subject 头（展开折叠，保留原值，不解码 RFC 2047）；缺失返回空串。
pub fn top_level_subject(mime: &[u8]) -> Result<String> {
    let structure = parse_structure(mime)?;
    let fields = collect_fields(&structure.lines);
    Ok(fields
        .iter()
        .find(|field| field.name == "subject")
        .map(|field| field.value.clone())
        .unwrap_or_default())
}

fn top_level_loose_addresses(mime: &[u8], name: &str) -> Result<Vec<String>> {
    let structure = parse_structure(mime)?;
    let fields = collect_fields(&structure.lines);
    Ok(fields
        .iter()
        .filter(|field| field.name == name)
        .flat_map(|field| parse_address_list(&field.value).addresses)
        .collect())
}

/// 宽松解析顶层 To/Cc（仅用于导入草稿的本地行元数据；非法项忽略）。
pub fn top_level_to_cc_addresses(mime: &[u8]) -> Result<(Vec<String>, Vec<String>)> {
    Ok((
        top_level_loose_addresses(mime, "to")?,
        top_level_loose_addresses(mime, "cc")?,
    ))
}

/// 提取顶层 Bcc 的全部错误脱敏源：原始未折叠头值（含物理折行 CRLF+WSP 与空白长度）、
/// 按 transport 控制字符清洗后形式、显示名、合法裸地址与非法项。
/// 不用于结构化收件人解析（`parse_top_level_recipients` 规则不变），也不落本地行。
pub fn top_level_bcc_redaction_terms(mime: &[u8]) -> Result<Vec<String>> {
    let structure = parse_structure(mime)?;
    let fields = collect_fields(&structure.lines);
    let mut out = Vec::new();
    // 从物理头行恢复未折叠值，避免 collect_fields 折叠成单空格后丢失
    // CRLF+WSP 的字符数与 transport 清洗后的回显形式。
    for raw_value in collect_raw_bcc_values(&structure) {
        collect_bcc_field_redaction_terms(&raw_value, &mut out);
    }
    for field in fields.iter().filter(|field| field.name == "bcc") {
        collect_bcc_field_redaction_terms(&field.value, &mut out);
        let parsed = parse_address_list(&field.value);
        for address in parsed.addresses {
            push_unique_redaction_term(&mut out, &address);
        }
        for invalid in parsed.invalid {
            push_unique_redaction_term(&mut out, &invalid);
        }
    }
    Ok(out)
}

fn push_unique_redaction_term(out: &mut Vec<String>, term: &str) {
    let trimmed = term.trim();
    if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
        out.push(trimmed.to_string());
    }
}

/// 收集顶层 Bcc 字段的空白变体与显示名脱敏源：
/// - 未折叠原文（保留 CRLF+WSP 与空白长度）
/// - 仅 CR/LF 各变空格形式（保持字符长度）
/// - transport 清洗后形式（所有控制字符变空格，含 TAB）
/// - 上述形式的空白折叠与去空白变体
/// - 各形式中提取的显示名变体
fn collect_bcc_field_redaction_terms(raw_value: &str, out: &mut Vec<String>) {
    let raw_value = raw_value.trim();
    if raw_value.is_empty() {
        return;
    }
    let crlf_spaces = sanitize_crlf_to_spaces(raw_value);
    let transport = sanitize_control_to_spaces(raw_value);
    for form in [raw_value, crlf_spaces.as_str(), transport.as_str()] {
        push_unique_redaction_term(out, form);
        push_unique_redaction_term(out, &collapsed_words(form));
        let compact: String = form.chars().filter(|ch| !ch.is_whitespace()).collect();
        push_unique_redaction_term(out, &compact);
        collect_bcc_display_redaction_terms(form, out);
    }
}

fn collect_raw_bcc_values(structure: &ParsedRaw<'_>) -> Vec<String> {
    let mut values = Vec::new();
    let mut current: Option<(String, String)> = None;
    for line in &structure.lines {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some((_, value)) = current.as_mut() {
                value.push_str("\r\n");
                value.push_str(line);
            }
            continue;
        }
        if let Some((name, value)) = current.take() {
            if name == "bcc" {
                values.push(value);
            }
        }
        current = line
            .split_once(':')
            .map(|(name, value)| (name.to_ascii_lowercase(), value.to_string()));
    }
    if let Some((name, value)) = current {
        if name == "bcc" {
            values.push(value);
        }
    }
    values
}

fn sanitize_crlf_to_spaces(value: &str) -> String {
    value
        .chars()
        .map(|ch| if matches!(ch, '\r' | '\n') { ' ' } else { ch })
        .collect()
}

fn sanitize_control_to_spaces(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn collect_bcc_display_redaction_terms(value: &str, out: &mut Vec<String>) {
    for raw_item in crate::address::split_address_items(value) {
        let item = raw_item.trim();
        if item.is_empty() {
            continue;
        }
        if let Some(open) = item.find('<') {
            let display = item[..open].trim();
            collect_display_redaction_terms(display, out);
        }
    }
}

/// 收集显示名的多种脱敏形式：原文（含引号/去引号）、带空白解码、按 RFC 2047
/// 忽略相邻 encoded-word 间空白后的解码、去掉解码结果空白以及空白折叠形式。
fn collect_display_redaction_terms(display: &str, out: &mut Vec<String>) {
    let display = display.trim();
    if display.is_empty() {
        return;
    }
    let unquoted = unquote_param(display);
    let mut sources = vec![display.to_string()];
    if !unquoted.is_empty() && unquoted != display {
        sources.push(unquoted);
    }
    for source in sources {
        let mut forms = vec![source.clone(), collapsed_words(&source)];
        let decoded_with_whitespace = decode_rfc2047_with_whitespace(&source, false);
        let decoded_ignoring_whitespace = decode_rfc2047(&source);
        for decoded in [&decoded_with_whitespace, &decoded_ignoring_whitespace] {
            if decoded != &source {
                forms.push(decoded.clone());
                forms.push(collapsed_words(decoded));
                let compact: String = decoded.chars().filter(|ch| !ch.is_whitespace()).collect();
                forms.push(compact);
            }
        }
        for form in forms {
            push_unique_redaction_term(out, &form);
        }
    }
}

const MAX_MIME_DEPTH: usize = 32;

/// 从原始 EML 可靠提取的元数据（用于 `send --eml` 输出与 `draft import` 本地投影）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RawMimeMetadata {
    /// 顶层及嵌套 multipart 中识别出的附件名（按出现顺序）。
    pub attachments: Vec<String>,
    /// 遇到 S/MIME 不透明信封或无法可靠解析的 multipart 时为 true（附件列表未知）。
    pub attachments_unknown: bool,
    /// 可提取的正文纯文本（优先 text/plain；仅 text/html 时转为文本）。
    pub body_text: Option<String>,
    /// 提取出的正文是否为 HTML（仅当只有 HTML 正文时为 true）。
    pub body_is_html: bool,
    /// 所有正文候选（原始 text/plain、原始 HTML、可读文本），用于错误脱敏。
    pub body_candidates: Vec<String>,
    /// 识别到的 S/MIME 形态（`signed` / `encrypted`）。
    pub smime: Option<String>,
}

struct RawPart<'a> {
    headers: Vec<HeaderField>,
    body: &'a str,
    /// 嵌套 part 缺少头体分隔（无法可靠判定结构）时为 true。
    malformed: bool,
}

#[derive(Default)]
struct ScanState {
    attachments: Vec<String>,
    unknown: bool,
    text_plain: Option<String>,
    text_html: Option<String>,
    /// 所有非附件文本叶节点（text/plain 解码内容、text/html 原文及 HTML 转文本）。
    body_candidates: Vec<String>,
    smime: Option<String>,
}

impl ScanState {
    fn note_smime(&mut self, kind: &str) {
        if self.smime.as_deref() != Some("encrypted") {
            self.smime = Some(kind.to_string());
        }
    }

    fn note_body_candidate(&mut self, candidate: String) {
        if !candidate.trim().is_empty() && !self.body_candidates.contains(&candidate) {
            self.body_candidates.push(candidate);
        }
    }
}

/// 解析最终 MIME 的附件枚举、正文可用文本与 S/MIME 形态（纯函数；容忍不完整/陌生结构）。
pub fn inspect_raw_mime(mime: &[u8]) -> Result<RawMimeMetadata> {
    let structure = parse_structure(mime)?;
    let headers = collect_fields(&structure.lines);
    let root = RawPart {
        headers,
        body: &structure.text[structure.sep + 4..],
        malformed: false,
    };
    let mut state = ScanState::default();
    scan_part(&root, 0, &mut state);
    let text_plain = state.text_plain.filter(|text| !text.trim().is_empty());
    let text_html = state.text_html.filter(|text| !text.trim().is_empty());
    let mut body_candidates = state.body_candidates;
    if let Some(plain) = text_plain.as_ref() {
        if !body_candidates.contains(plain) {
            body_candidates.push(plain.clone());
        }
    }
    if let Some(html) = text_html.as_ref() {
        if !body_candidates.contains(html) {
            body_candidates.push(html.clone());
        }
        let readable = html_to_text(html);
        if !readable.trim().is_empty() && !body_candidates.contains(&readable) {
            body_candidates.push(readable);
        }
    }
    let (body_text, body_is_html) = if let Some(plain) = text_plain {
        (Some(plain), false)
    } else if let Some(html) = text_html {
        let text = html_to_text(&html);
        (
            if text.trim().is_empty() {
                None
            } else {
                Some(text)
            },
            true,
        )
    } else {
        (None, false)
    };
    if let Some(text) = body_text.as_ref() {
        if !body_candidates.contains(text) {
            body_candidates.push(text.clone());
        }
    }
    Ok(RawMimeMetadata {
        attachments: state.attachments,
        attachments_unknown: state.unknown,
        body_text,
        body_is_html,
        body_candidates,
        smime: state.smime,
    })
}

fn scan_part(part: &RawPart<'_>, depth: usize, state: &mut ScanState) {
    if depth > MAX_MIME_DEPTH || part.malformed {
        state.unknown = true;
        return;
    }
    let content_type = header_value(&part.headers, "content-type");
    let (media_type, ct_params) = parse_header_params(content_type.unwrap_or("text/plain"));
    let media_type = if media_type.is_empty() {
        "text/plain".to_string()
    } else {
        media_type.to_ascii_lowercase()
    };

    if media_type == "application/pkcs7-mime" || media_type == "application/x-pkcs7-mime" {
        let smime_type = param_value(&ct_params, "smime-type")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if smime_type.contains("signed") {
            state.note_smime("signed");
        } else {
            state.note_smime("encrypted");
        }
        state.unknown = true;
        return;
    }
    if media_type == "multipart/encrypted" {
        state.note_smime("encrypted");
        state.unknown = true;
        return;
    }
    if media_type == "multipart/signed" {
        state.note_smime("signed");
    }

    if media_type.starts_with("multipart/") {
        let Some(boundary) = param_value(&ct_params, "boundary") else {
            state.unknown = true;
            return;
        };
        let Some(children) = split_multipart(part.body, boundary) else {
            state.unknown = true;
            return;
        };
        for child_raw in children {
            let child = parse_raw_part(child_raw);
            if media_type == "multipart/signed" && is_pkcs7_signature_part(&child) {
                continue;
            }
            scan_part(&child, depth + 1, state);
        }
        return;
    }

    let disposition_raw = header_value(&part.headers, "content-disposition");
    let (disp_type, disp_params) = parse_header_params(disposition_raw.unwrap_or(""));
    let disposition = (!disp_type.is_empty()).then(|| disp_type.to_ascii_lowercase());
    let filename = param_value(&disp_params, "filename")
        .or_else(|| param_value(&ct_params, "filename"))
        .or_else(|| param_value(&ct_params, "name"))
        .map(sanitize_attachment_name)
        .filter(|name| !name.is_empty());
    let content_id = header_value(&part.headers, "content-id")
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let is_body_type = matches!(media_type.as_str(), "text/plain" | "text/html");
    let disposition_unknown = matches!(
        disposition.as_deref(),
        Some(kind) if kind != "attachment" && kind != "inline"
    );
    if disposition_unknown {
        state.unknown = true;
    }
    if media_type == "message/rfc822" {
        // 内嵌 message 的附件未递归枚举，标记未知。
        state.unknown = true;
    }
    let is_inline_without_name = (disposition.as_deref() == Some("inline")
        && (content_id.is_some() || !is_body_type))
        || (!is_body_type && content_id.is_some());
    // 非正文叶节点（如 multipart/related 的 Content-ID 内嵌图）即使没有
    // Content-Disposition/filename 也必须按匿名/inline 附件计数。
    let is_attachment = disposition.as_deref() == Some("attachment")
        || filename.is_some()
        || is_inline_without_name
        || !is_body_type
        || disposition_unknown;
    if is_attachment {
        let name = filename.unwrap_or_else(|| {
            if is_inline_without_name || matches!(disposition.as_deref(), Some("inline")) {
                "(inline attachment)".to_string()
            } else {
                "(unnamed attachment)".to_string()
            }
        });
        if is_smime_attachment_name(&name) {
            if name.to_ascii_lowercase().contains("p7m") {
                state.note_smime("encrypted");
            } else {
                state.note_smime("signed");
            }
        }
        state.attachments.push(name);
        return;
    }

    let encoding = header_value(&part.headers, "content-transfer-encoding");
    if matches!(media_type.as_str(), "text/plain" | "text/html") {
        let decoded = decode_transfer_body(part.body, encoding);
        if !decoded.trim().is_empty() {
            // 所有非附件文本叶节点都进入脱敏候选；正文投影仍只取首个非空
            // text/plain（优先）或 text/html。
            state.note_body_candidate(decoded.clone());
            if media_type == "text/html" {
                state.note_body_candidate(html_to_text(&decoded));
                if state.text_html.is_none() {
                    state.text_html = Some(decoded);
                }
            } else if state.text_plain.is_none() {
                state.text_plain = Some(decoded);
            }
        }
    }
}

fn is_valid_header_field_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| (0x21..=0x7e).contains(&byte) && byte != b':')
}

fn nested_header_block_is_valid(header_block: &str, lines: &[&str]) -> bool {
    if header_block
        .chars()
        .any(|ch| (ch.is_control() && ch != '\r' && ch != '\n' && ch != '\t') || ch == '\u{7f}')
    {
        return false;
    }
    let mut seen_header = false;
    for line in lines {
        if line.is_empty() {
            return false;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if !seen_header {
                return false;
            }
            continue;
        }
        let Some((name, _)) = line.split_once(':') else {
            return false;
        };
        if !is_valid_header_field_name(name) {
            return false;
        }
        seen_header = true;
    }
    true
}

fn parse_raw_part(raw: &str) -> RawPart<'_> {
    if let Some(sep) = raw.find("\r\n\r\n") {
        let header_block = &raw[..sep];
        let lines: Vec<&str> = if header_block.is_empty() {
            Vec::new()
        } else {
            header_block.split("\r\n").collect()
        };
        if !nested_header_block_is_valid(header_block, &lines) {
            return RawPart {
                headers: Vec::new(),
                body: &raw[sep + 4..],
                malformed: true,
            };
        }
        RawPart {
            headers: collect_fields(&lines),
            body: &raw[sep + 4..],
            malformed: false,
        }
    } else {
        RawPart {
            headers: Vec::new(),
            body: raw,
            malformed: !raw.is_empty(),
        }
    }
}

fn header_value<'a>(headers: &'a [HeaderField], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|field| field.name == name)
        .map(|field| field.value.as_str())
}

fn is_pkcs7_signature_part(part: &RawPart<'_>) -> bool {
    let media_type = parse_header_params(header_value(&part.headers, "content-type").unwrap_or(""))
        .0
        .to_ascii_lowercase();
    matches!(
        media_type.as_str(),
        "application/pkcs7-signature" | "application/x-pkcs7-signature"
    )
}

fn is_smime_attachment_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "smime.p7m"
        || lower == "smime.p7s"
        || lower.ends_with(".p7m")
        || lower.ends_with(".p7s")
}

fn param_value<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn split_header_parts(value: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if in_quotes && ch == '\\' {
            current.push(ch);
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            current.push(ch);
            continue;
        }
        if ch == ';' && !in_quotes {
            parts.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    parts.push(current);
    parts
}

fn unquote_param(raw: &str) -> String {
    let raw = raw.trim();
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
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
    } else {
        raw.to_string()
    }
}

/// 清理解码后的附件名：控制字符（CR/LF/TAB/ESC 等）替换为空格并折叠，
/// 避免进入 human 输出或本地元数据；空结果由调用方回退为匿名。
fn sanitize_attachment_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_control() || ch == '\u{7f}' {
                ' '
            } else {
                ch
            }
        })
        .collect();
    collapsed_words(&cleaned)
}

fn collapsed_words(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_param_value(raw: &str, extended: bool) -> String {
    let unquoted = unquote_param(raw);
    if extended {
        decode_rfc2231(&unquoted)
    } else {
        decode_rfc2047(&unquoted)
    }
}

/// 解析 `type/subtype; param=...; name*=...`（含引号/转义、RFC 2231 单段与续段、RFC 2047）。
fn parse_header_params(value: &str) -> (String, Vec<(String, String)>) {
    let parts = split_header_parts(value);
    let head = parts
        .first()
        .map(|part| part.trim().to_string())
        .unwrap_or_default();
    struct Segment {
        base: String,
        index: Option<usize>,
        extended: bool,
        value: String,
    }
    let mut segments: Vec<Segment> = Vec::new();
    for part in parts.iter().skip(1) {
        let Some((raw_key, raw_value)) = part.split_once('=') else {
            continue;
        };
        let raw_key = raw_key.trim().to_ascii_lowercase();
        if raw_key.is_empty() {
            continue;
        }
        let mut base = raw_key.clone();
        let mut extended = false;
        let mut index = None;
        if let Some(stripped) = base.strip_suffix('*') {
            extended = true;
            base = stripped.to_string();
        }
        if let Some((prefix, suffix)) = base.rsplit_once('*') {
            if !prefix.is_empty() && suffix.chars().all(|ch| ch.is_ascii_digit()) {
                index = suffix.parse::<usize>().ok();
                base = prefix.to_string();
            }
        }
        segments.push(Segment {
            base,
            index,
            extended,
            value: raw_value.to_string(),
        });
    }
    let mut params: Vec<(String, String)> = Vec::new();
    let mut bases: Vec<String> = Vec::new();
    for segment in &segments {
        if !bases.contains(&segment.base) {
            bases.push(segment.base.clone());
        }
    }
    for base in bases {
        // 同一参数同时出现 legacy `filename=` 与 RFC 2231 `filename*=`/续段时，
        // 只使用 RFC 2231 系列，绝不把两套值拼接。
        let has_rfc2231 = segments
            .iter()
            .any(|segment| segment.base == base && (segment.extended || segment.index.is_some()));
        let mut group: Vec<&Segment> = segments
            .iter()
            .filter(|segment| {
                segment.base == base
                    && (!has_rfc2231 || segment.extended || segment.index.is_some())
            })
            .collect();
        group.sort_by_key(|segment| segment.index.unwrap_or(0));
        let any_extended = group.iter().any(|segment| segment.extended);
        let any_continuation = group.len() > 1 || group.iter().any(|s| s.index.is_some());
        if !any_continuation && !any_extended {
            if let Some(segment) = group.first() {
                params.push((base, decode_param_value(&segment.value, false)));
            }
            continue;
        }
        let mut decoded = String::new();
        if any_extended {
            // RFC 2231 扩展值/续段可能把同一个 UTF-8 字符拆到多个段：先按顺序
            // 拼接所有段的百分号解码字节，再按首段 charset/language 统一解码一次。
            let mut bytes = Vec::new();
            let mut charset: Option<String> = None;
            for (position, segment) in group.iter().enumerate() {
                let raw = unquote_param(&segment.value);
                if segment.extended {
                    let encoded = if position == 0 {
                        let (segment_charset, encoded) = split_rfc2231_value(&raw);
                        charset = segment_charset.map(str::to_string);
                        encoded
                    } else {
                        raw.as_str()
                    };
                    bytes.extend(percent_decode(encoded));
                } else {
                    let text = decode_rfc2047(&raw);
                    bytes.extend_from_slice(text.as_bytes());
                }
            }
            decoded = decode_charset(charset.as_deref(), &bytes);
        } else {
            for segment in &group {
                let raw = unquote_param(&segment.value);
                decoded.push_str(&decode_rfc2047(&raw));
            }
        }
        params.push((base, decoded));
    }
    (head, params)
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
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

fn decode_charset(charset: Option<&str>, bytes: &[u8]) -> String {
    let charset = charset.unwrap_or("utf-8").trim();
    if charset.eq_ignore_ascii_case("iso-8859-1") || charset.eq_ignore_ascii_case("latin1") {
        bytes.iter().map(|byte| *byte as char).collect()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn split_rfc2231_value(value: &str) -> (Option<&str>, &str) {
    match value.find('\'') {
        Some(first) => {
            let rest = &value[first + 1..];
            match rest.find('\'') {
                Some(second) => (Some(&value[..first]), &rest[second + 1..]),
                None => (None, value),
            }
        }
        None => (None, value),
    }
}

fn decode_rfc2231(value: &str) -> String {
    let (charset, encoded) = split_rfc2231_value(value);
    let bytes = percent_decode(encoded);
    decode_charset(charset, &bytes)
}

pub(crate) fn decode_rfc2047(input: &str) -> String {
    decode_rfc2047_with_whitespace(input, true)
}

/// 解码 RFC 2047 encoded-word。`ignore_adjacent_whitespace=true` 时按 RFC 2047
/// 忽略相邻 encoded-word 之间仅由线性空白组成的间隔；为 false 时保留该空白，
/// 用于收集“带空白解码”的脱敏形式。
fn decode_rfc2047_with_whitespace(input: &str, ignore_adjacent_whitespace: bool) -> String {
    if !input.contains("=?") {
        return input.to_string();
    }
    let mut out = String::new();
    let mut rest = input;
    let mut last_was_encoded_word = false;
    while let Some(start) = rest.find("=?") {
        let gap = &rest[..start];
        let after = &rest[start + 2..];
        let decoded = after.split_once('?').and_then(|(charset, after_charset)| {
            after_charset
                .split_once('?')
                .and_then(|(encoding, after_encoding)| {
                    let end = after_encoding.find("?=")?;
                    let payload = &after_encoding[..end];
                    let text = if encoding.eq_ignore_ascii_case("B") {
                        let bytes = base64_decode_bytes(payload)?;
                        decode_charset(Some(charset), &bytes)
                    } else if encoding.eq_ignore_ascii_case("Q") {
                        let bytes = qp_decode_bytes(&payload.replace('_', " "));
                        decode_charset(Some(charset), &bytes)
                    } else {
                        return None;
                    };
                    Some((text, &after_encoding[end + 2..]))
                })
        });
        if let Some((text, remaining)) = decoded {
            let linear_whitespace_gap =
                !gap.is_empty() && gap.chars().all(|ch| matches!(ch, ' ' | '\t' | '\r' | '\n'));
            if !(ignore_adjacent_whitespace && last_was_encoded_word && linear_whitespace_gap) {
                out.push_str(gap);
            }
            out.push_str(&text);
            rest = remaining;
            last_was_encoded_word = true;
        } else {
            out.push_str(gap);
            out.push_str("=?");
            rest = after;
            last_was_encoded_word = false;
        }
    }
    out.push_str(rest);
    out
}

fn base64_decode_bytes(input: &str) -> Option<Vec<u8>> {
    let cleaned: String = input.chars().filter(|ch| !ch.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(cleaned)
        .ok()
}

fn qp_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'=' {
            if index + 2 < bytes.len() && bytes[index + 1] == b'\r' && bytes[index + 2] == b'\n' {
                index += 3;
                continue;
            }
            if index + 2 < bytes.len() {
                if let (Some(high), Some(low)) =
                    (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
                {
                    out.push((high << 4) | low);
                    index += 3;
                    continue;
                }
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

fn decode_transfer_body(body: &str, encoding: Option<&str>) -> String {
    match encoding.map(|value| value.trim().to_ascii_lowercase()) {
        Some(encoding) if encoding == "base64" => base64_decode_bytes(body)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_else(|| body.to_string()),
        Some(encoding) if encoding == "quoted-printable" => {
            String::from_utf8_lossy(&qp_decode_bytes(body)).into_owned()
        }
        _ => body.to_string(),
    }
}

fn split_multipart<'a>(body: &'a str, boundary: &str) -> Option<Vec<&'a str>> {
    if boundary.is_empty() {
        return None;
    }
    let delimiter = format!("--{boundary}");
    let mut parts = Vec::new();
    let mut part_start: Option<usize> = None;
    let mut pos = 0usize;
    let mut saw_close = false;
    while pos < body.len() {
        let line_end = body[pos..]
            .find("\r\n")
            .map(|i| pos + i)
            .unwrap_or(body.len());
        let next_pos = if line_end < body.len() {
            line_end + 2
        } else {
            body.len()
        };
        let line = &body[pos..line_end];
        if let Some(rest) = line.strip_prefix(&delimiter) {
            let is_close = rest
                .strip_prefix("--")
                .is_some_and(|tail| tail.trim().is_empty());
            let is_open = rest.trim().is_empty();
            if is_close || is_open {
                if let Some(start) = part_start {
                    let mut part = &body[start..pos];
                    if let Some(stripped) = part.strip_suffix("\r\n") {
                        part = stripped;
                    }
                    parts.push(part);
                }
                if is_close {
                    saw_close = true;
                    break;
                }
                part_start = Some(next_pos);
                pos = next_pos;
                continue;
            }
        }
        if line_end >= body.len() {
            break;
        }
        pos = next_pos;
    }
    saw_close.then_some(parts)
}

fn validate_account_email(account_email: &str) -> Result<()> {
    validate_bare_address("account email", account_email).map_err(|err| {
        Error::InvalidInput(format!(
            "invalid current account email for From validation: {err}"
        ))
    })
}

fn parse_structure(raw: &[u8]) -> Result<ParsedRaw<'_>> {
    if raw.is_empty() {
        return Err(Error::InvalidInput("raw EML must not be empty".to_string()));
    }
    if raw.len() > MAX_RAW_EML_BYTES {
        return Err(too_large_error());
    }
    let text = std::str::from_utf8(raw).map_err(|_| {
        Error::InvalidInput(
            "raw EML must be valid UTF-8/ASCII RFC 822 text (non-UTF-8/8bit MIME is not supported)"
                .to_string(),
        )
    })?;
    for (index, byte) in raw.iter().enumerate() {
        if *byte == b'\n' && (index == 0 || raw[index - 1] != b'\r') {
            return Err(Error::InvalidInput(
                "raw EML must use CRLF line endings (bare LF is not allowed)".to_string(),
            ));
        }
        if *byte == b'\r' && raw.get(index + 1) != Some(&b'\n') {
            return Err(Error::InvalidInput(
                "raw EML must use CRLF line endings (bare CR is not allowed)".to_string(),
            ));
        }
    }
    let sep = text.find("\r\n\r\n").ok_or_else(|| {
        Error::InvalidInput(
            "raw EML must be a complete RFC 822 message with a CRLF header/body separator"
                .to_string(),
        )
    })?;
    let header_block = &text[..sep];
    if header_block.len() > MAX_HEADER_BLOCK_BYTES {
        return Err(Error::InvalidInput(format!(
            "raw EML header block exceeds maximum allowed size of {MAX_HEADER_BLOCK_BYTES} bytes"
        )));
    }
    if header_block
        .chars()
        .any(|ch| (ch.is_control() && ch != '\r' && ch != '\n' && ch != '\t') || ch == '\u{7f}')
    {
        return Err(Error::InvalidInput(
            "raw EML header block contains a forbidden control character".to_string(),
        ));
    }
    let lines: Vec<&str> = if header_block.is_empty() {
        Vec::new()
    } else {
        header_block.split("\r\n").collect()
    };
    let mut seen_header = false;
    for line in &lines {
        if line.is_empty() {
            return Err(Error::InvalidInput(
                "raw EML header block contains an empty header line".to_string(),
            ));
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if !seen_header {
                return Err(Error::InvalidInput(
                    "raw EML header block starts with a folded continuation line".to_string(),
                ));
            }
            continue;
        }
        let Some((name, _)) = line.split_once(':') else {
            return Err(Error::InvalidInput(
                "raw EML header block contains a malformed header line".to_string(),
            ));
        };
        // RFC 5322 field-name：冒号前不得有 SPACE/HTAB，也不得 trim 后再校验。
        if !is_valid_header_field_name(name) {
            return Err(Error::InvalidInput(
                "raw EML header block contains an invalid header name".to_string(),
            ));
        }
        seen_header = true;
    }
    Ok(ParsedRaw { text, lines, sep })
}

fn collect_fields(lines: &[&str]) -> Vec<HeaderField> {
    let mut fields: Vec<HeaderField> = Vec::new();
    for line in lines {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(field) = fields.last_mut() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    field.value.push(' ');
                    field.value.push_str(trimmed);
                }
            }
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            fields.push(HeaderField {
                name: name.to_ascii_lowercase(),
                value: value.trim().to_string(),
            });
        }
    }
    fields
}

fn check_from_in(structure: &ParsedRaw<'_>, account_email: &str) -> FromCheck {
    let fields = collect_fields(&structure.lines);
    let from_fields: Vec<&HeaderField> =
        fields.iter().filter(|field| field.name == "from").collect();
    if from_fields.is_empty() {
        return FromCheck::Missing;
    }
    if from_fields.len() > 1 {
        let joined = from_fields
            .iter()
            .map(|field| field.value.as_str())
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        return FromCheck::Invalid {
            detected: non_empty_detected(&joined),
            reason: format!("multiple top-level From headers ({})", from_fields.len()),
        };
    }
    let value = &from_fields[0].value;
    let parsed = parse_address_list(value);
    if !parsed.invalid.is_empty() {
        return FromCheck::Invalid {
            detected: non_empty_detected(value),
            reason: "invalid address item in From header".to_string(),
        };
    }
    match parsed.addresses.len() {
        0 => FromCheck::Invalid {
            detected: non_empty_detected(value),
            reason: "empty From header".to_string(),
        },
        1 => {
            let address = parsed
                .addresses
                .into_iter()
                .next()
                .expect("length checked above");
            if address.eq_ignore_ascii_case(account_email.trim()) {
                FromCheck::Matched { address }
            } else {
                FromCheck::Mismatch { address }
            }
        }
        _ => FromCheck::Invalid {
            detected: non_empty_detected(value),
            reason: "multiple addresses in From header".to_string(),
        },
    }
}

fn non_empty_detected(raw: &str) -> Option<String> {
    let collapsed = raw
        .chars()
        .map(|ch| {
            if ch.is_control() || ch == '\u{7f}' || ch.is_whitespace() {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>();
    let collapsed = collapsed.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() <= MAX_DETECTED_FROM_CHARS {
        Some(collapsed)
    } else {
        let prefix: String = collapsed.chars().take(MAX_DETECTED_FROM_CHARS).collect();
        Some(format!("{prefix}..."))
    }
}

fn from_rejection_error(check: &FromCheck, account_email: &str) -> Error {
    let hint = format!(
        "pass --fix-from to rewrite only the top-level From header to From: {account_email} (all other MIME bytes stay unchanged)"
    );
    match check {
        FromCheck::Mismatch { address } => Error::InvalidInput(format!(
            "top-level From address {address:?} does not match the current account {account_email}; {hint}"
        )),
        FromCheck::Missing => Error::InvalidInput(format!(
            "raw EML has no top-level From header; current account is {account_email}; {hint}"
        )),
        FromCheck::Invalid { detected, reason } => {
            let detected_text = detected.as_deref().unwrap_or("(none)");
            Error::InvalidInput(format!(
                "raw EML has an invalid top-level From header ({reason}); detected From: {detected_text}; current account is {account_email}; {hint}"
            ))
        }
        FromCheck::Matched { address } => Error::InvalidInput(format!(
            "top-level From address {address:?} unexpectedly rejected for current account {account_email}; {hint}"
        )),
    }
}

fn rewrite_from(structure: &ParsedRaw<'_>, account_email: &str) -> Vec<u8> {
    let mut out_lines: Vec<String> = Vec::with_capacity(structure.lines.len() + 1);
    let mut inserted = false;
    let mut index = 0usize;
    while index < structure.lines.len() {
        let line = structure.lines[index];
        if line.starts_with(' ') || line.starts_with('\t') {
            // 校验后不会出现孤立续行；保守逐行复制。
            out_lines.push(line.to_string());
            index += 1;
            continue;
        }
        let mut end = index + 1;
        while end < structure.lines.len()
            && (structure.lines[end].starts_with(' ') || structure.lines[end].starts_with('\t'))
        {
            end += 1;
        }
        let is_from = line
            .split_once(':')
            .map(|(name, _)| name.trim().eq_ignore_ascii_case("from"))
            .unwrap_or(false);
        if is_from {
            if !inserted {
                out_lines.push(format!("From: {account_email}"));
                inserted = true;
            }
        } else {
            for copied in &structure.lines[index..end] {
                out_lines.push((*copied).to_string());
            }
        }
        index = end;
    }
    if !inserted {
        out_lines.insert(0, format!("From: {account_email}"));
    }
    let header = out_lines.join("\r\n");
    let body = &structure.text[structure.sep + 4..];
    let mut out = Vec::with_capacity(header.len() + 4 + body.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    out.extend_from_slice(body.as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn raw(text: &str) -> Vec<u8> {
        text.as_bytes().to_vec()
    }

    fn temp_file(tag: &str, bytes: &[u8]) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "eas-cli-eml-import-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.eml");
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn from_check_covers_matched_mismatch_missing_invalid_display_folded_and_case() {
        let matched = raw("From: alice@example.com\r\nSubject: s\r\n\r\nbody");
        assert_eq!(
            check_from(&matched, "alice@example.com").unwrap(),
            FromCheck::Matched {
                address: "alice@example.com".to_string()
            }
        );

        let case_folded =
            raw("From: Alice Example\r\n <ALICE@Example.COM>\r\nSubject: s\r\n\r\nbody");
        assert_eq!(
            check_from(&case_folded, "alice@example.com").unwrap(),
            FromCheck::Matched {
                address: "ALICE@Example.COM".to_string()
            }
        );

        let mismatch = raw("FROM: Bob <bob@example.com>\r\n\r\nbody");
        assert_eq!(
            check_from(&mismatch, "alice@example.com").unwrap(),
            FromCheck::Mismatch {
                address: "bob@example.com".to_string()
            }
        );

        let missing = raw("Subject: s\r\n\r\nbody");
        assert_eq!(
            check_from(&missing, "alice@example.com").unwrap(),
            FromCheck::Missing
        );

        let multiple_headers =
            raw("From: alice@example.com\r\nFrom: alice@example.com\r\n\r\nbody");
        let check = check_from(&multiple_headers, "alice@example.com").unwrap();
        assert_eq!(check.state_name(), "invalid");
        assert!(check
            .detected()
            .unwrap()
            .contains("alice@example.com, alice@example.com"));

        let multiple_addresses = raw("From: alice@example.com, bob@example.com\r\n\r\nbody");
        let check = check_from(&multiple_addresses, "alice@example.com").unwrap();
        assert_eq!(check.state_name(), "invalid");

        let group = raw("From: Friends: alice@example.com;\r\n\r\nbody");
        assert_eq!(
            check_from(&group, "alice@example.com")
                .unwrap()
                .state_name(),
            "invalid"
        );

        let comment = raw("From: alice@example.com (Alice)\r\n\r\nbody");
        assert_eq!(
            check_from(&comment, "alice@example.com")
                .unwrap()
                .state_name(),
            "invalid"
        );

        let empty = raw("From: \r\n\r\nbody");
        let check = check_from(&empty, "alice@example.com").unwrap();
        assert_eq!(check.state_name(), "invalid");
        assert_eq!(check.detected(), None);

        let bad = raw("From: not-an-address\r\n\r\nbody");
        let check = check_from(&bad, "alice@example.com").unwrap();
        assert_eq!(check.state_name(), "invalid");
        assert_eq!(check.detected(), Some("not-an-address"));
    }

    #[test]
    fn prepare_rejects_unmatched_from_with_account_detected_hint_and_no_body_or_bcc() {
        let mime = raw(concat!(
            "From: Bob <bob@example.com>\r\n",
            "To: carol@example.com\r\n",
            "Bcc: hidden-bcc@example.com\r\n",
            "Subject: secret-subject\r\n",
            "\r\n",
            "secret body text\r\n"
        ));
        let err = prepare_raw_eml(&mime, "alice@example.com", false).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("alice@example.com"), "{message}");
        assert!(message.contains("bob@example.com"), "{message}");
        assert!(message.contains("--fix-from"), "{message}");
        assert!(!message.contains("hidden-bcc@example.com"), "{message}");
        assert!(!message.contains("secret-subject"), "{message}");
        assert!(!message.contains("secret body text"), "{message}");

        let missing = raw("To: b@example.com\r\n\r\nbody");
        let err = prepare_raw_eml(&missing, "alice@example.com", false).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("alice@example.com"), "{message}");
        assert!(message.contains("--fix-from"), "{message}");
        assert!(!message.contains("body"), "{message}");

        let invalid = raw("From: a@example.com, b@example.com\r\n\r\nbody");
        let err = prepare_raw_eml(&invalid, "alice@example.com", false).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("a@example.com, b@example.com"),
            "{message}"
        );
        assert!(message.contains("--fix-from"), "{message}");
    }

    #[test]
    fn prepare_matched_from_returns_bytes_unchanged_and_not_corrected() {
        let mime = raw(concat!(
            "From: \"Alice, Example\" <ALICE@example.com>\r\n",
            "Date: Mon, 24 Dec 2026 00:00:00 +0000\r\n",
            "Message-ID: <keep-me@example.com>\r\n",
            "Bcc: hidden@example.com\r\n",
            "\r\n",
            "body\r\n"
        ));
        let prepared = prepare_raw_eml(&mime, "alice@example.com", true).unwrap();
        assert_eq!(prepared.mime, mime);
        assert!(!prepared.from_corrected);
        assert_eq!(prepared.from_original.as_deref(), Some("ALICE@example.com"));
        assert_eq!(prepared.from_final, "alice@example.com");
    }

    #[test]
    fn fix_from_rewrites_only_top_level_from_and_preserves_other_bytes() {
        let body = concat!(
            "--sigboundary\r\n",
            "Content-Type: application/pkcs7-signature; name=\"smime.p7s\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "U1lOVEhFVElD\r\n",
            "--sigboundary--\r\n"
        );
        let mime = raw(&format!(
            concat!(
                "From: Bob\r\n",
                "  <bob@example.com>\r\n",
                "Date: Mon, 24 Dec 2026 00:00:00 +0000\r\n",
                "Message-ID: <original@example.com>\r\n",
                "DKIM-Signature: v=1; a=rsa-sha256; d=example.com; s=test;\r\n",
                " bh=abc; b=def\r\n",
                "Bcc: hidden@example.com\r\n",
                "Sender: other@example.com\r\n",
                "Subject: keep\r\n",
                "Content-Type: multipart/signed; boundary=\"sigboundary\"\r\n",
                "\r\n",
                "{}"
            ),
            body
        ));
        let fixed = fix_from(&mime, "alice@example.com").unwrap();
        let expected = raw(&format!(
            concat!(
                "From: alice@example.com\r\n",
                "Date: Mon, 24 Dec 2026 00:00:00 +0000\r\n",
                "Message-ID: <original@example.com>\r\n",
                "DKIM-Signature: v=1; a=rsa-sha256; d=example.com; s=test;\r\n",
                " bh=abc; b=def\r\n",
                "Bcc: hidden@example.com\r\n",
                "Sender: other@example.com\r\n",
                "Subject: keep\r\n",
                "Content-Type: multipart/signed; boundary=\"sigboundary\"\r\n",
                "\r\n",
                "{}"
            ),
            body
        ));
        assert_eq!(fixed, expected);
        let fixed_text = String::from_utf8(fixed).unwrap();
        assert!(fixed_text.ends_with(&format!("\r\n\r\n{body}")));

        let prepared = prepare_raw_eml(&mime, "alice@example.com", true).unwrap();
        assert!(prepared.from_corrected);
        assert_eq!(prepared.from_original.as_deref(), Some("bob@example.com"));
        assert_eq!(prepared.from_final, "alice@example.com");
        assert!(prepared.mime.ends_with(body.as_bytes()));

        // 生成后仍可通过 From 校验。
        assert!(check_from(&prepared.mime, "alice@example.com")
            .unwrap()
            .is_matched());
    }

    #[test]
    fn fix_from_replaces_first_from_position_removes_all_from_headers_and_inserts_when_missing() {
        let multiple = raw(concat!(
            "Subject: s\r\n",
            "From: first@example.com\r\n",
            "Cc: keep@example.com\r\n",
            "From: second@example.com\r\n",
            " folded\r\n",
            "\r\n",
            "body\r\n"
        ));
        let fixed = fix_from(&multiple, "alice@example.com").unwrap();
        assert_eq!(
            fixed,
            raw("Subject: s\r\nFrom: alice@example.com\r\nCc: keep@example.com\r\n\r\nbody\r\n")
        );

        let missing = raw("Subject: s\r\nTo: bob@example.com\r\n\r\nbody\r\n");
        let fixed = fix_from(&missing, "alice@example.com").unwrap();
        assert_eq!(
            fixed,
            raw("From: alice@example.com\r\nSubject: s\r\nTo: bob@example.com\r\n\r\nbody\r\n")
        );

        let empty_headers = raw("\r\n\r\nbody");
        let fixed = fix_from(&empty_headers, "alice@example.com").unwrap();
        assert_eq!(fixed, raw("From: alice@example.com\r\n\r\nbody"));
    }

    #[test]
    fn raw_eml_structure_validation_rejects_bad_input() {
        assert!(validate_raw_eml(b"").is_err());
        assert!(validate_raw_eml(b"no separator\r\n").is_err());
        assert!(validate_raw_eml(b"From: a@example.com\n\nbody").is_err());
        assert!(validate_raw_eml(b"From: a@example.com\r\r\n\r\nbody").is_err());
        assert!(validate_raw_eml(b"From: a@example.com\r\n\r\nbody").is_ok());

        let non_utf8 = b"From: a@example.com\r\nSubject: \xff\xfe\r\n\r\nbody";
        let err = validate_raw_eml(non_utf8).unwrap_err();
        assert!(err.to_string().contains("UTF-8"), "{err}");

        let malformed = raw("From a@example.com\r\n\r\nbody");
        assert!(validate_raw_eml(&malformed).is_err());

        let orphan_continuation = raw(" folded first\r\nFrom: a@example.com\r\n\r\nbody");
        assert!(validate_raw_eml(&orphan_continuation).is_err());

        let control = raw("From: a@example.com\x07\r\n\r\nbody");
        assert!(validate_raw_eml(&control).is_err());

        let mut large_header = Vec::new();
        large_header.extend_from_slice(b"X-Big: ");
        large_header.extend(std::iter::repeat_n(b'a', MAX_HEADER_BLOCK_BYTES + 1));
        large_header.extend_from_slice(b"\r\n\r\nbody");
        let err = validate_raw_eml(&large_header).unwrap_err();
        assert!(err.to_string().contains("header block"), "{err}");

        let mut too_large = b"From: a@example.com\r\n\r\n".to_vec();
        too_large.resize(MAX_RAW_EML_BYTES + 1, b'x');
        let err = validate_raw_eml(&too_large).unwrap_err();
        assert!(err.to_string().contains("64 MiB"), "{err}");
    }

    #[test]
    fn parse_top_level_recipients_handles_repeated_folded_headers_and_bcc() {
        let mime = raw(concat!(
            "From: alice@example.com\r\n",
            "To: Bob <Bob@Example.com>\r\n",
            "To: carol@example.com,\r\n",
            " \"Doe, John\" <john@example.com>\r\n",
            "Cc: dave@example.com\r\n",
            "Bcc: hidden1@example.com\r\n",
            "BCC: Hidden2 <hidden2@example.com>\r\n",
            "\r\n",
            "body\r\n"
        ));
        let recipients = parse_top_level_recipients(&mime).unwrap();
        assert_eq!(
            recipients.to,
            vec![
                "Bob@Example.com".to_string(),
                "carol@example.com".to_string(),
                "john@example.com".to_string()
            ]
        );
        assert_eq!(recipients.cc, vec!["dave@example.com".to_string()]);
        assert_eq!(
            recipients.bcc,
            vec![
                "hidden1@example.com".to_string(),
                "hidden2@example.com".to_string()
            ]
        );

        let invalid = raw("To: good@example.com, bad item\r\n\r\nbody");
        let err = parse_top_level_recipients(&invalid).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        assert!(!err.to_string().contains("good@example.com"), "{err}");
        assert!(!err.to_string().contains("bad item"), "{err}");

        let invalid_bcc =
            raw("To: good@example.com\r\nBcc: hidden@example.com, bad item\r\n\r\nbody");
        let err = parse_top_level_recipients(&invalid_bcc).unwrap_err();
        assert!(!err.to_string().contains("hidden@example.com"), "{err}");

        let empty = raw("Subject: s\r\n\r\nbody");
        let err = parse_top_level_recipients(&empty).unwrap_err();
        assert!(
            err.to_string().contains("no valid top-level recipients"),
            "{err}"
        );
    }

    #[test]
    fn top_level_subject_and_lenient_to_cc_extract_metadata() {
        let mime = raw(concat!(
            "From: alice@example.com\r\n",
            "Subject: folded\r\n",
            " subject value\r\n",
            "To: bob@example.com, bad item\r\n",
            "Cc: carol@example.com\r\n",
            "\r\n",
            "body\r\n"
        ));
        assert_eq!(top_level_subject(&mime).unwrap(), "folded subject value");
        let (to, cc) = top_level_to_cc_addresses(&mime).unwrap();
        assert_eq!(to, vec!["bob@example.com".to_string()]);
        assert_eq!(cc, vec!["carol@example.com".to_string()]);
        assert_eq!(
            top_level_subject(&raw("From: a@example.com\r\n\r\nx")).unwrap(),
            ""
        );
    }

    #[test]
    fn header_name_with_whitespace_before_colon_is_rejected() {
        let from_space = raw("From : alice@example.com\r\nTo: bob@example.com\r\n\r\nbody\r\n");
        let err = validate_raw_eml(&from_space).unwrap_err();
        assert!(err.to_string().contains("invalid header name"), "{err}");
        assert!(check_from(&from_space, "alice@example.com").is_err());
        assert!(prepare_raw_eml(&from_space, "alice@example.com", true).is_err());
        assert!(fix_from(&from_space, "alice@example.com").is_err());

        let from_tab = raw("From\t: alice@example.com\r\nTo: bob@example.com\r\n\r\nbody\r\n");
        let err = validate_raw_eml(&from_tab).unwrap_err();
        assert!(err.to_string().contains("invalid header name"), "{err}");
        assert!(check_from(&from_tab, "alice@example.com").is_err());

        // 合法无空白的 From 仍匹配。
        let valid = raw("From: alice@example.com\r\nTo: bob@example.com\r\n\r\nbody\r\n");
        validate_raw_eml(&valid).unwrap();
        assert!(check_from(&valid, "alice@example.com")
            .unwrap()
            .is_matched());
    }

    #[test]
    fn fix_from_returns_original_bytes_when_from_already_matches() {
        let matched = raw(concat!(
            "From: Alice <ALICE@example.com>\r\n",
            "Subject: keep formatting\r\n",
            "To: bob@example.com\r\n",
            "\r\n",
            "body\r\n"
        ));
        let fixed = fix_from(&matched, "alice@example.com").unwrap();
        assert_eq!(fixed, matched);
        assert!(check_from(&fixed, "alice@example.com")
            .unwrap()
            .is_matched());

        let mismatch = raw("From: Bob <bob@example.com>\r\n\r\nbody\r\n");
        let fixed = fix_from(&mismatch, "alice@example.com").unwrap();
        assert_ne!(fixed, mismatch);
        assert_eq!(
            String::from_utf8(fixed).unwrap(),
            "From: alice@example.com\r\n\r\nbody\r\n"
        );
    }

    #[test]
    fn read_raw_eml_file_accepts_regular_file_and_rejects_non_files_stdin_and_oversize() {
        let bytes = raw("From: a@example.com\r\n\r\nbody");
        let path = temp_file("ok", &bytes);
        assert_eq!(read_raw_eml_file(&path).unwrap(), bytes);
        let dir = path.parent().unwrap().to_path_buf();
        let _ = fs::remove_dir_all(&dir);

        let err = read_raw_eml_file(Path::new("-")).unwrap_err();
        assert!(err.to_string().contains("standard input"), "{err}");

        let missing = std::env::temp_dir().join("eas-cli-eml-import-missing-file.eml");
        let err = read_raw_eml_file(&missing).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");

        let dir_path =
            std::env::temp_dir().join(format!("eas-cli-eml-import-dir-{}", std::process::id()));
        fs::create_dir_all(&dir_path).unwrap();
        let err = read_raw_eml_file(&dir_path).unwrap_err();
        assert!(err.to_string().contains("regular file"), "{err}");
        let _ = fs::remove_dir_all(&dir_path);

        let empty_path = temp_file("empty", b"");
        let err = read_raw_eml_file(&empty_path).unwrap_err();
        assert!(err.to_string().contains("must not be empty"), "{err}");
        let _ = fs::remove_dir_all(empty_path.parent().unwrap());

        // 稀疏文件快速触发元数据长度上限检查。
        let oversize_path = temp_file("oversize", b"");
        {
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&oversize_path)
                .unwrap();
            file.set_len((MAX_RAW_EML_BYTES as u64) + 1).unwrap();
        }
        let err = read_raw_eml_file(&oversize_path).unwrap_err();
        assert!(err.to_string().contains("64 MiB"), "{err}");
        let _ = fs::remove_dir_all(oversize_path.parent().unwrap());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let target = temp_file("symlink-target", &bytes);
            let link = target.parent().unwrap().join("link.eml");
            symlink(&target, &link).unwrap();
            let err = read_raw_eml_file(&link).unwrap_err();
            assert!(err.to_string().contains("symlink"), "{err}");
            let _ = fs::remove_dir_all(target.parent().unwrap());
        }
    }

    #[test]
    fn inspect_raw_mime_enumerates_top_level_and_nested_attachments_and_extracts_body() {
        let mime = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Subject: nested\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"outer\"\r\n",
            "\r\n",
            "--outer\r\n",
            "Content-Type: multipart/alternative; boundary=\"alt\"\r\n",
            "\r\n",
            "--alt\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "\r\n",
            "hello=20plain\r\n",
            "--alt\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>hello html</p>\r\n",
            "--alt--\r\n",
            "--outer\r\n",
            "Content-Type: application/pdf; name=\"report.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "aGVsbG8=\r\n",
            "--outer\r\n",
            "Content-Type: multipart/related; boundary=\"rel\"\r\n",
            "\r\n",
            "--rel\r\n",
            "Content-Type: image/png\r\n",
            "Content-Disposition: inline; filename=\"logo.png\"\r\n",
            "Content-ID: <logo>\r\n",
            "\r\n",
            "png\r\n",
            "--rel\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Disposition: attachment; filename=\"=?UTF-8?B?5Lit5paHLnR4dA==?=\"\r\n",
            "\r\n",
            "data\r\n",
            "--rel--\r\n",
            "--outer\r\n",
            "Content-Type: text/plain; name=\"notes.txt\"\r\n",
            "Content-Disposition: attachment; filename*=UTF-8''%E7%AC%94%E8%AE%B0.txt\r\n",
            "\r\n",
            "notes\r\n",
            "--outer--\r\n"
        ));
        let metadata = inspect_raw_mime(&mime).unwrap();
        assert!(!metadata.attachments_unknown, "{metadata:?}");
        assert_eq!(
            metadata.attachments,
            vec![
                "report.pdf".to_string(),
                "logo.png".to_string(),
                "中文.txt".to_string(),
                "笔记.txt".to_string(),
            ]
        );
        assert_eq!(metadata.body_text.as_deref(), Some("hello plain"));
        assert!(!metadata.body_is_html);
        assert!(metadata.smime.is_none());
        assert!(
            metadata
                .body_candidates
                .iter()
                .any(|candidate| candidate == "hello plain"),
            "{:?}",
            metadata.body_candidates
        );
        assert!(
            metadata
                .body_candidates
                .iter()
                .any(|candidate| candidate == "<p>hello html</p>"),
            "{:?}",
            metadata.body_candidates
        );
        assert!(
            metadata
                .body_candidates
                .iter()
                .any(|candidate| candidate.contains("hello html")),
            "{:?}",
            metadata.body_candidates
        );
    }

    #[test]
    fn inspect_raw_mime_counts_non_body_anonymous_leaves_and_marks_ambiguous_unknown() {
        let related = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Content-Type: multipart/related; boundary=\"rel\"\r\n",
            "\r\n",
            "--rel\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>hello</p>\r\n",
            "--rel\r\n",
            "Content-Type: image/png\r\n",
            "Content-ID: <logo@example.com>\r\n",
            "\r\n",
            "png-bytes\r\n",
            "--rel\r\n",
            "Content-Type: application/octet-stream\r\n",
            "\r\n",
            "raw-bytes\r\n",
            "--rel--\r\n"
        ));
        let metadata = inspect_raw_mime(&related).unwrap();
        assert!(!metadata.attachments_unknown, "{metadata:?}");
        assert_eq!(
            metadata.attachments,
            vec![
                "(inline attachment)".to_string(),
                "(unnamed attachment)".to_string(),
            ]
        );
        assert!(metadata.body_is_html);
        assert!(metadata.body_text.expect("text").contains("hello"));

        // 未知 Content-Disposition 类型：仍计数但标记 unknown。
        let odd_disposition = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Content-Type: multipart/mixed; boundary=\"m\"\r\n",
            "\r\n",
            "--m\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "body\r\n",
            "--m\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: weird\r\n",
            "\r\n",
            "pdf\r\n",
            "--m--\r\n"
        ));
        let metadata = inspect_raw_mime(&odd_disposition).unwrap();
        assert!(metadata.attachments_unknown);
        assert_eq!(
            metadata.attachments,
            vec!["(unnamed attachment)".to_string()]
        );

        // 嵌套 part 缺少头体分隔：无法可靠判定 → unknown。
        let malformed_part = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Content-Type: multipart/mixed; boundary=\"m\"\r\n",
            "\r\n",
            "--m\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "body\r\n",
            "--m\r\n",
            "no-header-separator-here\r\n",
            "--m--\r\n"
        ));
        let metadata = inspect_raw_mime(&malformed_part).unwrap();
        assert!(metadata.attachments_unknown);

        // 嵌套 part 头名冒号前空白：按 RFC 5322 拒绝并标记 unknown。
        let bad_nested_name = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Content-Type: multipart/mixed; boundary=\"m\"\r\n",
            "\r\n",
            "--m\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "body\r\n",
            "--m\r\n",
            "Content-Type : application/pdf\r\n",
            "Content-Disposition: attachment; filename=\"x.pdf\"\r\n",
            "\r\n",
            "pdf\r\n",
            "--m--\r\n"
        ));
        let metadata = inspect_raw_mime(&bad_nested_name).unwrap();
        assert!(metadata.attachments_unknown);
        assert!(metadata.attachments.is_empty());

        // 嵌套 part 头块控制字符：标记 unknown。
        let bad_nested_control = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Content-Type: multipart/mixed; boundary=\"m\"\r\n",
            "\r\n",
            "--m\r\n",
            "Content-Type: application/pdf\u{07}\r\n",
            "Content-Disposition: attachment; filename=\"y.pdf\"\r\n",
            "\r\n",
            "pdf\r\n",
            "--m--\r\n"
        ));
        let metadata = inspect_raw_mime(&bad_nested_control).unwrap();
        assert!(metadata.attachments_unknown);
        assert!(metadata.attachments.is_empty());
    }

    #[test]
    fn rfc2231_continuation_decodes_utf8_after_joining_bytes() {
        let mime = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Content-Type: multipart/mixed; boundary=\"m\"\r\n",
            "\r\n",
            "--m\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "body\r\n",
            "--m\r\n",
            "Content-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename*0*=UTF-8''%E4%B8%AD%E6; filename*1*=%96%87.pdf\r\n",
            "\r\n",
            "pdf\r\n",
            "--m--\r\n"
        ));
        let metadata = inspect_raw_mime(&mime).unwrap();
        assert!(!metadata.attachments_unknown, "{metadata:?}");
        assert_eq!(metadata.attachments, vec!["中文.pdf".to_string()]);
        let (_, params) = parse_header_params(
            "application/pdf; filename*0*=UTF-8''%E4%B8%AD%E6; filename*1*=%96%87.pdf",
        );
        assert_eq!(param_value(&params, "filename"), Some("中文.pdf"));
    }

    #[test]
    fn rfc2047_adjacent_encoded_words_ignore_whitespace_and_bcc_terms_cover_variants() {
        assert_eq!(
            decode_rfc2047("=?UTF-8?Q?Hidden?= =?UTF-8?Q?Name?="),
            "HiddenName"
        );
        assert_eq!(
            decode_rfc2047_with_whitespace("=?UTF-8?Q?Hidden?= =?UTF-8?Q?Name?=", false),
            "Hidden Name"
        );
        assert_eq!(
            decode_rfc2047("pre =?UTF-8?Q?A?= =?UTF-8?Q?B?= post"),
            "pre AB post"
        );
        // 非法的第二个 encoded-word 不吞掉它与前一个之间的空白。
        assert_eq!(
            decode_rfc2047("=?UTF-8?Q?Hidden?= =?bad?="),
            "Hidden =?bad?="
        );

        let mime = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Bcc: =?UTF-8?Q?Hidden?= =?UTF-8?Q?Name?= <hidden-bcc@example.com>\r\n",
            "Bcc: =?UTF-8?Q?Multi?=    =?UTF-8?Q?Space?= <multi-bcc@example.com>\r\n",
            "Bcc: \"Folded   Display\" <folded-bcc@example.com>\r\n",
            "\r\n",
            "body\r\n"
        ));
        let terms = top_level_bcc_redaction_terms(&mime).unwrap();
        for expected in [
            "=?UTF-8?Q?Hidden?= =?UTF-8?Q?Name?=",
            "Hidden Name",
            "HiddenName",
            "=?UTF-8?Q?Multi?=    =?UTF-8?Q?Space?=",
            "Multi    Space",
            "Multi Space",
            "MultiSpace",
            "\"Folded   Display\"",
            "Folded   Display",
            "Folded Display",
            "hidden-bcc@example.com",
            "multi-bcc@example.com",
            "folded-bcc@example.com",
        ] {
            assert!(
                terms.contains(&expected.to_string()),
                "missing {expected:?} in {terms:?}"
            );
        }
    }

    #[test]
    fn top_level_bcc_redaction_terms_preserve_folded_raw_and_transport_cleaned_forms() {
        let mime = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Bcc: =?UTF-8?Q?Hidden?=\r\n =?UTF-8?Q?Name?= <folded-space@example.com>\r\n",
            "Bcc: =?UTF-8?Q?Tab?=\r\n\t=?UTF-8?Q?Name?= <folded-tab@example.com>\r\n",
            "Bcc: =?UTF-8?Q?Deep?=\r\n    =?UTF-8?Q?Indent?= <indented@example.com>\r\n",
            "\r\n",
            "body\r\n"
        ));
        let terms = top_level_bcc_redaction_terms(&mime).unwrap();
        for expected in [
            // CRLF+SP：保留物理折行，以及 CR/LF 各变空格后的三空格形式。
            "=?UTF-8?Q?Hidden?=\r\n =?UTF-8?Q?Name?= <folded-space@example.com>",
            "=?UTF-8?Q?Hidden?=   =?UTF-8?Q?Name?= <folded-space@example.com>",
            "=?UTF-8?Q?Hidden?=   =?UTF-8?Q?Name?=",
            "Hidden   Name",
            "Hidden Name",
            "HiddenName",
            // CRLF+TAB：保持 TAB 的 CR/LF→空格形式，以及 transport 将 TAB 也变空格的三空格形式。
            "=?UTF-8?Q?Tab?=\r\n\t=?UTF-8?Q?Name?= <folded-tab@example.com>",
            "=?UTF-8?Q?Tab?=  \t=?UTF-8?Q?Name?= <folded-tab@example.com>",
            "=?UTF-8?Q?Tab?=   =?UTF-8?Q?Name?= <folded-tab@example.com>",
            "Tab  \tName",
            "Tab   Name",
            "Tab Name",
            "TabName",
            // 多空格缩进：CRLF+4 空格 → 6 空格。
            "=?UTF-8?Q?Deep?=\r\n    =?UTF-8?Q?Indent?= <indented@example.com>",
            "=?UTF-8?Q?Deep?=      =?UTF-8?Q?Indent?= <indented@example.com>",
            "Deep\r\n    Indent",
            "Deep      Indent",
            "Deep Indent",
            "DeepIndent",
            "folded-space@example.com",
            "folded-tab@example.com",
            "indented@example.com",
        ] {
            assert!(
                terms.contains(&expected.to_string()),
                "missing {expected:?} in {terms:?}"
            );
        }
    }

    #[test]
    fn inspect_raw_mime_collects_all_non_attachment_text_leaves_as_redaction_candidates() {
        let mime = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Content-Type: multipart/mixed; boundary=\"m\"\r\n",
            "\r\n",
            "--m\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "first visible plain body\r\n",
            "--m\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "\r\n",
            "second=20secret=20plain=20body\r\n",
            "--m\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>third html secret body</p>\r\n",
            "--m\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Disposition: attachment; filename=\"notes.txt\"\r\n",
            "\r\n",
            "attachment secret body\r\n",
            "--m--\r\n"
        ));
        let metadata = inspect_raw_mime(&mime).unwrap();
        assert_eq!(metadata.attachments, vec!["notes.txt".to_string()]);
        assert!(!metadata.attachments_unknown, "{metadata:?}");
        assert_eq!(
            metadata.body_text.as_deref(),
            Some("first visible plain body")
        );
        assert!(!metadata.body_is_html);
        for expected in [
            "first visible plain body",
            "second secret plain body",
            "<p>third html secret body</p>",
        ] {
            assert!(
                metadata.body_candidates.iter().any(|c| c == expected),
                "missing {expected:?} in {:?}",
                metadata.body_candidates
            );
        }
        assert!(
            metadata
                .body_candidates
                .iter()
                .any(|c| c.contains("third html secret body")
                    && c != "<p>third html secret body</p>"),
            "{:?}",
            metadata.body_candidates
        );
        assert!(
            metadata
                .body_candidates
                .iter()
                .all(|c| !c.contains("attachment secret body")),
            "{:?}",
            metadata.body_candidates
        );
    }

    #[test]
    fn top_level_bcc_redaction_terms_keep_raw_display_and_invalid_items() {
        let mime = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Bcc: \"Hidden, Name\" <hidden-bcc@example.com>, broken-bcc-item\r\n",
            "Bcc: second-bcc@example.com\r\n",
            "\r\n",
            "body\r\n"
        ));
        let terms = top_level_bcc_redaction_terms(&mime).unwrap();
        assert!(
            terms.contains(
                &"\"Hidden, Name\" <hidden-bcc@example.com>, broken-bcc-item".to_string()
            ),
            "{terms:?}"
        );
        assert!(terms.contains(&"\"Hidden, Name\"".to_string()), "{terms:?}");
        assert!(terms.contains(&"Hidden, Name".to_string()), "{terms:?}");
        assert!(
            terms.contains(&"hidden-bcc@example.com".to_string()),
            "{terms:?}"
        );
        assert!(terms.contains(&"broken-bcc-item".to_string()), "{terms:?}");
        assert!(
            terms.contains(&"second-bcc@example.com".to_string()),
            "{terms:?}"
        );

        // 结构化收件人解析仍按原规则：合法显示名只输出裸地址。
        let valid = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Bcc: \"Hidden, Name\" <hidden-bcc@example.com>\r\n",
            "\r\n",
            "body\r\n"
        ));
        let recipients = parse_top_level_recipients(&valid).unwrap();
        assert_eq!(recipients.bcc, vec!["hidden-bcc@example.com".to_string()]);
    }

    #[test]
    fn inspect_raw_mime_prefers_rfc2231_over_legacy_and_sanitizes_control_names() {
        let precedence = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Content-Type: multipart/mixed; boundary=\"m\"\r\n",
            "\r\n",
            "--m\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "body\r\n",
            "--m\r\n",
            "Content-Type: application/pdf; name=\"legacy.pdf\"\r\n",
            "Content-Disposition: attachment; filename=\"legacy.pdf\"; filename*=UTF-8''report.pdf\r\n",
            "\r\n",
            "pdf\r\n",
            "--m\r\n",
            "Content-Type: application/pdf; name=\"legacy2.pdf\"\r\n",
            "Content-Disposition: attachment; filename=\"legacy2.pdf\"; filename*0*=UTF-8''%E4%B8%AD; filename*1*=%E6%96%87.pdf\r\n",
            "\r\n",
            "pdf2\r\n",
            "--m\r\n",
            "Content-Type: application/octet-stream\r\n",
            "Content-Disposition: attachment; filename*=UTF-8''evil%0D%0A%1B%5B31m.txt\r\n",
            "\r\n",
            "evil\r\n",
            "--m--\r\n"
        ));
        let metadata = inspect_raw_mime(&precedence).unwrap();
        assert!(!metadata.attachments_unknown, "{metadata:?}");
        assert_eq!(
            metadata.attachments,
            vec![
                "report.pdf".to_string(),
                "中文.pdf".to_string(),
                "evil [31m.txt".to_string(),
            ]
        );
        assert!(metadata
            .attachments
            .iter()
            .all(|name| !name.chars().any(|ch| ch.is_control())));
    }

    #[test]
    fn inspect_raw_mime_extracts_html_base64_and_marks_opaque_smime_unknown() {
        let html = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "PHA+SGVsbG8gPGI+d29ybGQ8L2I+PC9wPg==\r\n"
        ));
        let metadata = inspect_raw_mime(&html).unwrap();
        assert!(metadata.body_is_html);
        let text = metadata.body_text.expect("html text");
        assert!(text.contains("Hello") && text.contains("world"), "{text}");
        assert!(metadata.attachments.is_empty());
        assert!(!metadata.attachments_unknown);

        let encrypted = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "U1lOVEhFVElD\r\n"
        ));
        let metadata = inspect_raw_mime(&encrypted).unwrap();
        assert_eq!(metadata.smime.as_deref(), Some("encrypted"));
        assert!(metadata.attachments_unknown);
        assert!(metadata.attachments.is_empty());
        assert!(metadata.body_text.is_none());

        let signed = raw(concat!(
            "From: alice@example.com\r\n",
            "To: bob@example.com\r\n",
            "Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\"; boundary=\"sig\"\r\n",
            "\r\n",
            "--sig\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "signed body\r\n",
            "--sig\r\n",
            "Content-Type: application/pkcs7-signature; name=\"smime.p7s\"\r\n",
            "\r\n",
            "U1lOVEhFVElD\r\n",
            "--sig--\r\n"
        ));
        let metadata = inspect_raw_mime(&signed).unwrap();
        assert_eq!(metadata.smime.as_deref(), Some("signed"));
        assert!(!metadata.attachments_unknown);
        assert!(
            metadata.attachments.is_empty(),
            "{:?}",
            metadata.attachments
        );
        assert_eq!(metadata.body_text.as_deref(), Some("signed body"));
    }
}
