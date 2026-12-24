//! 共享原始 EML 导入预处理（DESIGN.md §7.2 P13）。
//!
//! 协议/IO 解耦：文件读取受控（仅普通文件、上限 64 MiB）；结构校验、顶层 From 校验、
//! `--fix-from` 重写与顶层收件人解析均为纯函数。错误信息不包含正文或 Bcc 地址。

use std::fs;
use std::io::Read;
use std::path::Path;

use crate::address::parse_address_list;
use crate::error::{Error, Result};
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

/// 宽松解析顶层 To/Cc（仅用于导入草稿的本地行元数据；非法项忽略）。
pub fn top_level_to_cc_addresses(mime: &[u8]) -> Result<(Vec<String>, Vec<String>)> {
    let structure = parse_structure(mime)?;
    let fields = collect_fields(&structure.lines);
    let collect = |name: &str| -> Vec<String> {
        fields
            .iter()
            .filter(|field| field.name == name)
            .flat_map(|field| parse_address_list(&field.value).addresses)
            .collect()
    };
    Ok((collect("to"), collect("cc")))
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
        let name = name.trim();
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| (0x21..=0x7e).contains(&byte) && byte != b':')
        {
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
                name: name.trim().to_ascii_lowercase(),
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
}
